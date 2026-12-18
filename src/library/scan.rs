//! Сканирование: обход папки, чтение новых и изменившихся файлов, запись в базу одной транзакцией.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::m3u::{self, PlaylistFile};
use super::navidrome::{NavTrack, Snapshot};
use super::tags::{self, TrackTags};
use super::{Library, album_key, artist_key, is_audio, own_id};
use crate::db::Db;

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanReport {
    /// Звуковых файлов на диске.
    pub files: usize,
    pub added: usize,
    pub updated: usize,
    pub gone: usize,
    pub revived: usize,
    /// Файлы, которые не прочитались.
    pub failed: usize,
    /// Новые файлы, отложенные до следующего прохода: база Navidrome не прочиталась.
    pub deferred: usize,
    /// Плейлисты из файлов m3u, созданные или перечитанные.
    pub playlists: usize,
    pub navidrome_error: Option<String>,
    pub millis: u128,
}

impl fmt::Display for ScanReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "файлов {}, новых {}, изменённых {}, пропало {}, вернулось {}, не прочитано {}, отложено {}, {} мс",
            self.files,
            self.added,
            self.updated,
            self.gone,
            self.revived,
            self.failed,
            self.deferred,
            self.millis
        )?;
        if self.playlists > 0 {
            write!(f, "; плейлистов из файлов обновлено {}", self.playlists)?;
        }
        if let Some(error) = &self.navidrome_error {
            write!(f, "; база Navidrome: {error}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct DiskFile {
    rel: String,
    abs: PathBuf,
    size: i64,
    mtime: i64,
}

#[derive(Debug, Clone)]
struct Existing {
    id: String,
    size: i64,
    mtime: i64,
    missing: bool,
    album_id: String,
}

/// Все звуковые файлы и файлы плейлистов папки музыки с размером и временем изменения.
fn walk(lib: &Library) -> Result<(Vec<DiskFile>, Vec<PlaylistFile>)> {
    let mut files = Vec::new();
    let mut playlists = Vec::new();
    for entry in walkdir::WalkDir::new(&lib.music_dir).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "часть папки музыки не читается");
                continue;
            }
        };
        let playlist = m3u::is_playlist(entry.path());
        if !entry.file_type().is_file() || !(playlist || is_audio(entry.path())) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&lib.music_dir) else {
            continue;
        };
        let Some(rel) = rel.to_str() else {
            tracing::warn!(path = %entry.path().display(), "имя файла не в UTF-8, пропущено");
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(error) => {
                tracing::warn!(%error, "нет сведений о файле");
                continue;
            }
        };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let rel = rel.replace('\\', "/");
        let abs = entry.path().to_path_buf();
        let size = metadata.len() as i64;
        if playlist {
            playlists.push(PlaylistFile {
                rel,
                abs,
                size,
                mtime,
            });
        } else {
            files.push(DiskFile {
                rel,
                abs,
                size,
                mtime,
            });
        }
    }
    Ok((files, playlists))
}

/// Удалить сжатые копии (`<id>-<кбит/с>.mp3`) этих треков.
fn forget_compressed(dir: &std::path::Path, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((id, rest)) = name.rsplit_once('-')
            && rest.ends_with(".mp3")
            && ids.contains(id)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Сколько файлов записывать в базу за одну запись.
const WRITE_BATCH: usize = 200;

/// Теги одного файла. Если библиотека чтения тегов падает на кривом файле, этот файл
/// считается непрочитанным, а сканирование идёт дальше.
fn read_guarded(path: &std::path::Path) -> Result<TrackTags> {
    guarded(|| tags::read(path))
}

fn guarded<T>(read: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        bail!("чтение тегов упало: {message}")
    })
}

fn read_all(files: Vec<DiskFile>) -> Vec<(DiskFile, Result<TrackTags>)> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);
    let mut chunks: Vec<Vec<DiskFile>> = vec![Vec::new(); threads];
    for (i, file) in files.into_iter().enumerate() {
        chunks[i % threads].push(file);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .into_iter()
                        .map(|file| {
                            let tags = read_guarded(&file.abs);
                            (file, tags)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        // Порядок путей, а не потоков: иначе написание имён (GUF или guf) зависело бы от числа ядер.
        let mut all: Vec<_> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("поток чтения тегов"))
            .collect();
        all.sort_by(|a, b| a.0.rel.cmp(&b.0.rel));
        all
    })
}

pub fn scan(db: &Db, lib: &Library) -> Result<ScanReport> {
    let _guard = lib.lock.lock().unwrap_or_else(|e| e.into_inner());
    let started = Instant::now();
    if !lib.music_dir.is_dir() {
        bail!(
            "папки музыки {} нет — сканирование пропущено",
            lib.music_dir.display()
        );
    }
    let (disk, playlist_files) = walk(lib)?;
    let mut report = ScanReport {
        files: disk.len(),
        ..ScanReport::default()
    };

    let existing: HashMap<String, Existing> = db.with(|c| {
        let mut statement =
            c.prepare("SELECT path, id, size, mtime, missing, album_id FROM tracks")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Existing {
                    id: row.get(1)?,
                    size: row.get(2)?,
                    mtime: row.get(3)?,
                    missing: row.get(4)?,
                    album_id: row.get(5)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;

    let live_before = existing.values().filter(|e| !e.missing).count();
    if disk.is_empty() && live_before > 0 {
        bail!(
            "в папке музыки {} нет ни одного файла, а в библиотеке {live_before} треков: \
             похоже, папка не подключена — ничего не помечаю пропавшим",
            lib.music_dir.display()
        );
    }

    let on_disk: HashSet<&str> = disk.iter().map(|f| f.rel.as_str()).collect();
    let mut to_read = Vec::new();
    let mut revived = Vec::new();
    for file in &disk {
        match existing.get(&file.rel) {
            None => to_read.push(file.clone()),
            Some(e) if e.size != file.size || e.mtime != file.mtime => to_read.push(file.clone()),
            Some(e) if e.missing => revived.push(e.clone()),
            Some(_) => {}
        }
    }
    let gone: Vec<Existing> = existing
        .iter()
        .filter(|(path, e)| !e.missing && !on_disk.contains(path.as_str()))
        .map(|(_, e)| e.clone())
        .collect();

    let mut read = Vec::new();
    for (file, tags) in read_all(to_read) {
        match tags {
            Ok(tags) => read.push((file, tags)),
            Err(error) => {
                report.failed += 1;
                tracing::warn!(path = %file.rel, error = %format!("{error:#}"), "файл не прочитан");
            }
        }
    }

    let has_new = read.iter().any(|(f, _)| !existing.contains_key(&f.rel));
    // Новому плейлисту из файла тоже нужен снимок Navidrome: его идентификатор.
    let new_playlists = db.with(|c| {
        let mut statement = c.prepare("SELECT 1 FROM playlists WHERE path = ?1")?;
        let mut count = 0;
        for file in &playlist_files {
            if !statement.exists([&file.rel])? {
                count += 1;
            }
        }
        Ok(count)
    })?;
    let snapshot = match (&lib.navidrome_db, read.is_empty() && new_playlists == 0) {
        (Some(path), false) => match Snapshot::load(path, &lib.work_dir) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                let message = format!("{error:#}");
                tracing::error!(error = %message, "база Navidrome не прочиталась");
                report.navidrome_error = Some(message);
                if has_new {
                    let before = read.len();
                    read.retain(|(f, _)| existing.contains_key(&f.rel));
                    report.deferred = before - read.len();
                }
                None
            }
        },
        _ => None,
    };

    // Пишем короткими порциями: запись держит базу, и одна долгая запись на всю библиотеку
    // заставила бы ждать (а дольше `busy_timeout` — получить ошибку) правку плейлиста
    // или звёздочку. Каждая порция сама обновляет свои альбомы, так что оборванное
    // сканирование не оставит их несведёнными.
    db.with(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut touched: HashSet<String> = HashSet::new();

        for e in &gone {
            tx.execute(
                &format!("UPDATE tracks SET missing = 1, updated_at = {NOW} WHERE id = ?1"),
                [&e.id],
            )?;
            touched.insert(e.album_id.clone());
        }
        report.gone = gone.len();
        for e in &revived {
            tx.execute(
                &format!("UPDATE tracks SET missing = 0, updated_at = {NOW} WHERE id = ?1"),
                [&e.id],
            )?;
            touched.insert(e.album_id.clone());
        }
        report.revived = revived.len();

        // Кандидаты в идентификаторы альбомов Navidrome — по всем трекам этого прохода.
        let mut nav_votes: HashMap<String, Vec<String>> = HashMap::new();
        let mut first_created: HashMap<String, String> = HashMap::new();
        for (file, tags) in &read {
            let key = album_key(
                tags.mbz_album_id.as_deref(),
                &tags.album_artist,
                &tags.album,
            );
            if let Some(nav) = snapshot.as_ref().and_then(|s| s.tracks.get(&file.rel)) {
                if !nav.album_id.is_empty() {
                    nav_votes
                        .entry(key.clone())
                        .or_default()
                        .push(nav.album_id.clone());
                }
                if let Some(created) = &nav.created_at {
                    let slot = first_created.entry(key).or_insert_with(|| created.clone());
                    if created < slot {
                        *slot = created.clone();
                    }
                }
            }
        }

        fill_artist_keys(&tx)?;
        for album_id in &touched {
            refresh_album(&tx, album_id, snapshot.as_ref())?;
        }
        tx.commit()?;

        // Какой альбом этот проход уже отдал какому ключу: идентификатор Navidrome достаётся одному.
        let mut claimed: HashMap<String, String> = HashMap::new();
        let mut changed_files: Vec<String> = Vec::new();
        for batch in read.chunks(WRITE_BATCH) {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut touched: HashSet<String> = HashSet::new();
            for (file, tags) in batch {
                let key = album_key(
                    tags.mbz_album_id.as_deref(),
                    &tags.album_artist,
                    &tags.album,
                );
                let album_artist_id = ensure_artist(&tx, &tags.album_artists[0], snapshot.as_ref())?;
                let album_id = ensure_album(
                    &tx,
                    &key,
                    tags,
                    &album_artist_id,
                    nav_votes.get(&key).map(Vec::as_slice).unwrap_or(&[]),
                    first_created.get(&key).map(String::as_str),
                    snapshot.as_ref(),
                    &mut claimed,
                )?;
                let artist_ids = tags
                    .artists
                    .iter()
                    .map(|name| ensure_artist(&tx, name, snapshot.as_ref()))
                    .collect::<Result<Vec<_>>>()?;
                let artist_ids = distinct(artist_ids);
                touched.insert(album_id.clone());

                let id = match existing.get(&file.rel) {
                    Some(e) => {
                        touched.insert(e.album_id.clone());
                        // Файл заменён: сжатая копия старого звука больше не годится, даже если
                        // у нового файла дата старше (по дате её свежесть и проверяется).
                        changed_files.push(e.id.clone());
                        // И текст из сети искался по старым тегам.
                        tx.execute("DELETE FROM online_lyrics WHERE track_id = ?1", [&e.id])?;
                        write_track(
                            &tx,
                            &e.id,
                            file,
                            tags,
                            &album_id,
                            &artist_ids[0],
                            None,
                            true,
                        )?;
                        report.updated += 1;
                        e.id.clone()
                    }
                    None => {
                        let nav = snapshot.as_ref().and_then(|s| s.tracks.get(&file.rel));
                        let id = track_id(&tx, &file.rel, nav)?;
                        let created = nav.and_then(|n| n.created_at.clone());
                        write_track(
                            &tx,
                            &id,
                            file,
                            tags,
                            &album_id,
                            &artist_ids[0],
                            created.as_deref(),
                            false,
                        )?;
                        report.added += 1;
                        id
                    }
                };
                tx.execute("DELETE FROM track_artists WHERE track_id = ?1", [&id])?;
                for (position, artist_id) in artist_ids.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO track_artists (track_id, position, artist_id) VALUES (?1, ?2, ?3)",
                        params![id, position as i64, artist_id],
                    )?;
                }
            }
            for album_id in &touched {
                refresh_album(&tx, album_id, snapshot.as_ref())?;
            }
            tx.commit()?;
            forget_compressed(&lib.transcode_dir, &changed_files);
            changed_files.clear();
        }

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Без снимка новый плейлист получил бы не тот идентификатор: ждёт следующего прохода.
        let wait_for_navidrome =
            lib.navidrome_db.is_some() && snapshot.is_none() && new_playlists > 0;
        let files: Vec<PlaylistFile> = if wait_for_navidrome {
            let mut statement = tx.prepare("SELECT 1 FROM playlists WHERE path = ?1")?;
            let mut known = Vec::new();
            for file in &playlist_files {
                if statement.exists([&file.rel])? {
                    known.push(file.clone());
                }
            }
            known
        } else {
            playlist_files.clone()
        };
        report.playlists = m3u::sync(
            &tx,
            &files,
            &lib.music_dir,
            snapshot.as_ref().map(|s| &s.playlists),
        )?;
        tx.execute_batch(
            "UPDATE artists SET missing =
                NOT EXISTS (SELECT 1 FROM album_artists aa JOIN albums al ON al.id = aa.album_id
                            WHERE aa.artist_id = artists.id AND al.missing = 0)
                AND NOT EXISTS (SELECT 1 FROM track_artists ta JOIN tracks t ON t.id = ta.track_id
                                WHERE ta.artist_id = artists.id AND t.missing = 0);",
        )?;
        tx.commit()?;
        Ok(())
    })
    .context("сканирование не записалось в базу")?;

    db.with(|c| {
        // Изменения этого прохода тоже меняют номер библиотеки, так что проверки номера хватает.
        if super::search::needs_rebuild(c)? {
            let started = Instant::now();
            super::search::rebuild(c)?;
            tracing::info!(
                ms = started.elapsed().as_millis() as u64,
                "поисковый указатель пересобран"
            );
        }
        Ok(())
    })
    .context("поисковый указатель не пересобрался")?;

    report.millis = started.elapsed().as_millis();
    Ok(report)
}

fn id_taken(tx: &Transaction, table: &str, id: &str) -> Result<bool> {
    Ok(tx
        .query_row(
            &format!("SELECT 1 FROM {table} WHERE id = ?1"),
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn track_id(tx: &Transaction, rel: &str, nav: Option<&NavTrack>) -> Result<String> {
    if let Some(nav) = nav
        && !id_taken(tx, "tracks", &nav.id)?
    {
        return Ok(nav.id.clone());
    }
    Ok(own_id("track", rel))
}

/// Ключи исполнителей, записанных до миграции 7: в SQL нижний регистр есть только у латиницы.
fn fill_artist_keys(tx: &Transaction) -> Result<()> {
    let rows: Vec<(String, String)> = tx
        .prepare("SELECT id, name FROM artists WHERE key IS NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, name) in rows {
        tx.execute(
            "UPDATE artists SET key = ?2 WHERE id = ?1",
            params![id, artist_key(&name)],
        )?;
    }
    Ok(())
}

/// Исполнитель по имени без учёта регистра. Идентификатор — от Navidrome, если он его знает,
/// и тогда имя пишется так же, как у Navidrome.
fn ensure_artist(tx: &Transaction, name: &str, snapshot: Option<&Snapshot>) -> Result<String> {
    let name = name.trim();
    let key = artist_key(name);
    let nav = snapshot.and_then(|s| s.artists.get(&key));
    if let Some(nav) = nav
        && id_taken(tx, "artists", nav)?
    {
        if let Some(shown) = snapshot.and_then(|s| s.artist_names.get(nav)) {
            tx.execute(
                "UPDATE OR IGNORE artists SET name = ?2, key = ?3 WHERE id = ?1 AND name <> ?2",
                params![nav, shown, key],
            )?;
        }
        return Ok(nav.clone());
    }
    if let Some(id) = tx
        .query_row(
            "SELECT id FROM artists WHERE key = ?1 ORDER BY missing, id LIMIT 1",
            [&key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    let (id, shown) = match nav {
        Some(nav) => (
            nav.clone(),
            snapshot
                .and_then(|s| s.artist_names.get(nav))
                .map(String::as_str)
                .unwrap_or(name),
        ),
        None => (own_id("artist", &key), name),
    };
    tx.execute(
        "INSERT INTO artists (id, name, key) VALUES (?1, ?2, ?3)",
        params![id, shown, key],
    )?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
fn ensure_album(
    tx: &Transaction,
    key: &str,
    tags: &TrackTags,
    artist_id: &str,
    nav_votes: &[String],
    first_created: Option<&str>,
    snapshot: Option<&Snapshot>,
    claimed: &mut HashMap<String, String>,
) -> Result<String> {
    if let Some(id) = tx
        .query_row("SELECT id FROM albums WHERE key = ?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        claimed.entry(id.clone()).or_insert_with(|| key.to_owned());
        return Ok(id);
    }
    // Большинство голосов; при равенстве — меньший идентификатор, чтобы выбор был устойчивым.
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for vote in nav_votes {
        *counts.entry(vote.as_str()).or_default() += 1;
    }
    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mut chosen = None;
    for (candidate, _) in ranked {
        if !id_taken(tx, "albums", candidate)? {
            chosen = Some(candidate.to_owned());
            break;
        }
        // Альбом уже есть под прежним ключом (теги стали читаться иначе) и в этом проходе его
        // никто не занял — остаётся тем же альбомом с новым ключом.
        if !claimed.contains_key(candidate) {
            tx.execute(
                "UPDATE albums SET key = ?2 WHERE id = ?1",
                params![candidate, key],
            )?;
            claimed.insert(candidate.to_owned(), key.to_owned());
            return Ok(candidate.to_owned());
        }
    }
    let created = chosen
        .as_ref()
        .and_then(|id| snapshot.and_then(|s| s.album_created.get(id).cloned().flatten()))
        .or_else(|| first_created.map(str::to_owned));
    let id = chosen.unwrap_or_else(|| own_id("album", key));
    tx.execute(
        &format!(
            "INSERT INTO albums (id, key, name, artist_id, artist_name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, {NOW}))"
        ),
        params![id, key, tags.album, artist_id, tags.album_artist, created],
    )?;
    claimed.insert(id.clone(), key.to_owned());
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
fn write_track(
    tx: &Transaction,
    id: &str,
    file: &DiskFile,
    tags: &TrackTags,
    album_id: &str,
    artist_id: &str,
    created: Option<&str>,
    update: bool,
) -> Result<()> {
    let suffix = file
        .abs
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let values = params![
        id,
        file.rel,
        file.size,
        file.mtime,
        tags.title,
        tags.artist,
        artist_id,
        tags.album,
        album_id,
        tags.album_artist,
        tags.track_no,
        tags.disc_no,
        tags.disc_subtitle,
        tags.year,
        tags.genre(),
        tags.mbz_album_id,
        tags.mbz_track_id,
        tags.duration,
        tags.bit_rate,
        tags.bit_depth,
        tags.sample_rate,
        tags.channels,
        suffix,
        tags.has_cover,
        json(&tags.artists),
        json(&tags.album_artists),
        json(&tags.genres),
        tags.original_year,
        serde_json::to_string(&tags.search).expect("поля поиска"),
        (!tags.replay_gain.is_empty())
            .then(|| serde_json::to_string(&tags.replay_gain).expect("громкость")),
        created,
    ];
    if update {
        tx.execute(
            &format!(
                "UPDATE tracks SET path = ?2, size = ?3, mtime = ?4, title = ?5, artist = ?6, artist_id = ?7,
                    album = ?8, album_id = ?9, album_artist = ?10, track_no = ?11, disc_no = ?12,
                    disc_subtitle = ?13, year = ?14, genre = ?15, mbz_album_id = ?16, mbz_track_id = ?17,
                    duration = ?18, bit_rate = ?19, bit_depth = ?20, sample_rate = ?21, channels = ?22,
                    suffix = ?23, has_cover = ?24, artists = ?25, album_artists = ?26, genres = ?27,
                    original_year = ?28, search_tags = ?29, replay_gain = ?30, missing = 0,
                    updated_at = {NOW}
                 WHERE id = ?1"
            ),
            // Дату добавления не трогаем: она осталась от первого появления файла.
            &values[..30],
        )?;
    } else {
        tx.execute(
            &format!(
                "INSERT INTO tracks (id, path, size, mtime, title, artist, artist_id, album, album_id,
                    album_artist, track_no, disc_no, disc_subtitle, year, genre, mbz_album_id, mbz_track_id,
                    duration, bit_rate, bit_depth, sample_rate, channels, suffix, has_cover, artists,
                    album_artists, genres, original_year, search_tags, replay_gain, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                    ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
                    COALESCE(?31, {NOW}))"
            ),
            values,
        )?;
    }
    Ok(())
}

fn json(values: &[String]) -> String {
    serde_json::to_string(values).expect("список строк")
}

fn list(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

/// Без повторов, порядок сохраняется: разные написания одного имени дают один идентификатор.
fn distinct(ids: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(ids.len());
    union(&mut out, ids);
    out
}

/// Добавляет значения без повторов, сохраняя порядок.
fn union(into: &mut Vec<String>, values: Vec<String>) {
    for value in values {
        if !into.contains(&value) {
            into.push(value);
        }
    }
}

/// Пересчитывает альбом по его живым трекам: название, исполнители, год, жанры, обложка.
/// Год — как у Navidrome: самый поздний исходный год, без него — самый поздний год треков.
/// Жанр альбома — самый частый у его треков.
fn refresh_album(tx: &Transaction, album_id: &str, snapshot: Option<&Snapshot>) -> Result<()> {
    struct Row {
        id: String,
        album: String,
        album_artist: String,
        album_artists: String,
        year: Option<i64>,
        original_year: Option<i64>,
        genres: String,
        mbz: Option<String>,
        has_cover: bool,
    }
    let mut statement = tx.prepare(
        "SELECT id, album, album_artist, album_artists, year, original_year, genres, mbz_album_id,
                has_cover
         FROM tracks
         WHERE album_id = ?1 AND missing = 0
         ORDER BY COALESCE(disc_no, 1), COALESCE(track_no, 0), path",
    )?;
    let rows: Vec<Row> = statement
        .query_map([album_id], |r| {
            Ok(Row {
                id: r.get(0)?,
                album: r.get(1)?,
                album_artist: r.get(2)?,
                album_artists: r.get(3)?,
                year: r.get(4)?,
                original_year: r.get(5)?,
                genres: r.get(6)?,
                mbz: r.get(7)?,
                has_cover: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let Some(first) = rows.first() else {
        tx.execute(
            &format!("UPDATE albums SET missing = 1, updated_at = {NOW} WHERE id = ?1"),
            [album_id],
        )?;
        return Ok(());
    };
    let mut names = Vec::new();
    let mut genres = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for row in &rows {
        union(&mut names, list(&row.album_artists));
        let track_genres = list(&row.genres);
        for genre in &track_genres {
            *counts.entry(genre.clone()).or_default() += 1;
        }
        union(&mut genres, track_genres);
    }
    // Жанры альбома — от самого частого у его треков; при равенстве — по порядку треков.
    genres.sort_by_key(|g| std::cmp::Reverse(counts[g]));
    if names.is_empty() {
        names.push(first.album_artist.clone());
    }
    let artist_ids = names
        .iter()
        .map(|name| ensure_artist(tx, name, snapshot))
        .collect::<Result<Vec<_>>>()?;
    let artist_ids = distinct(artist_ids);
    tx.execute("DELETE FROM album_artists WHERE album_id = ?1", [album_id])?;
    for (position, artist_id) in artist_ids.iter().enumerate() {
        tx.execute(
            "INSERT INTO album_artists (album_id, position, artist_id) VALUES (?1, ?2, ?3)",
            params![album_id, position as i64, artist_id],
        )?;
    }
    let year = rows
        .iter()
        .filter_map(|r| r.original_year)
        .max()
        .or_else(|| rows.iter().filter_map(|r| r.year).max());
    let mbz = rows.iter().find_map(|r| r.mbz.clone());
    let cover = rows.iter().find(|r| r.has_cover).map(|r| r.id.clone());
    tx.execute(
        &format!(
            "UPDATE albums SET name = ?2, artist_id = ?3, artist_name = ?4, year = ?5, genre = ?6,
                mbz_album_id = ?7, cover_track_id = ?8, genres = ?9, missing = 0, updated_at = {NOW}
             WHERE id = ?1"
        ),
        params![
            album_id,
            first.album,
            artist_ids[0],
            first.album_artist,
            year,
            genres.first(),
            mbz,
            cover,
            json(&genres)
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn panic_while_reading_is_an_error_not_a_crash() {
        let error = super::guarded::<()>(|| panic!("кривой файл")).unwrap_err();
        assert!(format!("{error}").contains("кривой файл"), "{error}");
    }
}
