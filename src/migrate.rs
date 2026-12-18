//! Перенос накопленного из Navidrome: отметки, оценки, прослушивания, обычные плейлисты
//! (плейлист из файла m3u переносится вместе с путём файла и дальше синхронизируется сканером),
//! ссылки «Поделиться» с теми же адресами.
//! База Navidrome не открывается — только её копия (см. `library::navidrome::with_copy`).
//! Повтор даёт тот же результат: значения Navidrome заменяют перенесённое раньше.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;
use crate::library::navidrome::{file_playlists, with_copy};
use crate::library::{artist_key, normalize_navidrome_time};

struct NavNote {
    user: String,
    item: String,
    kind: String,
    plays: i64,
    played: Option<String>,
    rating: i64,
    starred: Option<String>,
}

struct NavPlaylist {
    id: String,
    owner: String,
    name: String,
    comment: Option<String>,
    public: bool,
    created: Option<String>,
    changed: Option<String>,
    smart: bool,
    /// Файл m3u, из которого Navidrome завёл плейлист: путь относительно папки музыки.
    path: Option<String>,
    tracks: Vec<String>,
}

struct NavShare {
    id: String,
    owner: String,
    description: String,
    created: Option<String>,
    expires: Option<String>,
    visited: Option<String>,
    visits: i64,
    kind: String,
    items: Vec<String>,
}

#[derive(Default)]
struct Source {
    notes: Vec<NavNote>,
    playlists: Vec<NavPlaylist>,
    shares: Vec<NavShare>,
    /// Плейлист Navidrome → его треки (для ссылок на плейлисты).
    playlist_tracks: HashMap<String, Vec<String>>,
    /// Альбом Navidrome → его треки (для альбомов, которых нет у сервера под тем же id).
    album_tracks: HashMap<String, Vec<String>>,
    /// Исполнитель Navidrome → имя.
    artist_names: HashMap<String, String>,
}

fn read_source(conn: &Connection) -> Result<Source> {
    let mut source = Source::default();
    let mut statement = conn.prepare(
        "SELECT u.user_name, a.item_id, a.item_type, COALESCE(a.play_count, 0), a.play_date,
                COALESCE(a.rating, 0), COALESCE(a.starred, 0), a.starred_at
         FROM annotation a JOIN user u ON u.id = a.user_id",
    )?;
    let rows = statement.query_map([], |r| {
        let starred: bool = r.get(6)?;
        let starred_at: Option<String> = r.get(7)?;
        Ok(NavNote {
            user: r.get(0)?,
            item: r.get(1)?,
            kind: r.get(2)?,
            plays: r.get(3)?,
            played: r
                .get::<_, Option<String>>(4)?
                .as_deref()
                .and_then(normalize_navidrome_time),
            rating: r.get(5)?,
            starred: starred.then(|| {
                starred_at
                    .as_deref()
                    .and_then(normalize_navidrome_time)
                    .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
            }),
        })
    })?;
    source.notes = rows.collect::<Result<_, _>>()?;

    let mut statement = conn.prepare("SELECT id, album_id FROM media_file ORDER BY path")?;
    for row in statement.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })? {
        let (track, album) = row?;
        if let Some(album) = album {
            source.album_tracks.entry(album).or_default().push(track);
        }
    }
    let mut statement = conn.prepare("SELECT id, name FROM artist")?;
    for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, name) = row?;
        source.artist_names.insert(id, name);
    }

    let mut statement = conn.prepare(
        "SELECT p.id, u.user_name, p.name, p.comment, COALESCE(p.public, 0), p.created_at, p.updated_at,
                COALESCE(p.rules, '')
         FROM playlist p JOIN user u ON u.id = p.owner_id ORDER BY p.created_at",
    )?;
    let playlists: Vec<NavPlaylist> = statement
        .query_map([], |r| {
            let rules: String = r.get(7)?;
            Ok(NavPlaylist {
                id: r.get(0)?,
                owner: r.get(1)?,
                name: r.get(2)?,
                comment: r.get::<_, Option<String>>(3)?.filter(|c| !c.is_empty()),
                public: r.get(4)?,
                created: r
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .and_then(normalize_navidrome_time),
                changed: r
                    .get::<_, Option<String>>(6)?
                    .as_deref()
                    .and_then(normalize_navidrome_time),
                smart: !rules.trim().is_empty() && rules.trim() != "null",
                path: None,
                tracks: Vec::new(),
            })
        })?
        .collect::<Result<_, _>>()?;
    let mut tracks = conn
        .prepare("SELECT media_file_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY id")?;
    let from_files: HashMap<String, String> = file_playlists(conn)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, id)| (id, path))
        .collect();
    for mut playlist in playlists {
        playlist.tracks = tracks
            .query_map([&playlist.id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        playlist.path = from_files.get(&playlist.id).cloned();
        source
            .playlist_tracks
            .insert(playlist.id.clone(), playlist.tracks.clone());
        source.playlists.push(playlist);
    }

    let mut statement = conn.prepare(
        "SELECT s.id, u.user_name, COALESCE(s.description, ''), s.created_at, s.expires_at,
                s.last_visited_at, COALESCE(s.visit_count, 0), COALESCE(s.resource_type, ''),
                COALESCE(s.resource_ids, '')
         FROM share s JOIN user u ON u.id = s.user_id ORDER BY s.created_at",
    )?;
    let time = |value: Option<String>| value.as_deref().and_then(normalize_navidrome_time);
    source.shares = statement
        .query_map([], |r| {
            Ok(NavShare {
                id: r.get(0)?,
                owner: r.get(1)?,
                description: r.get(2)?,
                created: time(r.get(3)?),
                expires: time(r.get(4)?),
                visited: time(r.get(5)?),
                visits: r.get(6)?,
                kind: r.get(7)?,
                items: r
                    .get::<_, String>(8)?
                    .split(',')
                    .map(str::trim)
                    .filter(|i| !i.is_empty())
                    .map(str::to_owned)
                    .collect(),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(source)
}

/// Сложенные отметки одной нашей записи.
#[derive(Default)]
struct Merged {
    plays: i64,
    played: Option<String>,
    rating: i64,
    starred: Option<String>,
}

#[derive(Default)]
struct UserReport {
    local: Option<String>,
    tracks: usize,
    albums: usize,
    artists: usize,
    skipped: usize,
    playlists: Vec<String>,
    shares: Vec<String>,
}

fn exists(conn: &Connection, table: &str, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = ?1)"),
        [id],
        |r| r.get(0),
    )?)
}

/// Наша запись для записи Navidrome: (вид, идентификатор).
fn resolve(
    conn: &Connection,
    source: &Source,
    note: &NavNote,
) -> Result<Option<(&'static str, String)>> {
    Ok(match note.kind.as_str() {
        "media_file" => exists(conn, "tracks", &note.item)?.then(|| ("track", note.item.clone())),
        "album" => {
            if exists(conn, "albums", &note.item)? {
                Some(("album", note.item.clone()))
            } else {
                let mut found = None;
                for track in source.album_tracks.get(&note.item).into_iter().flatten() {
                    found = conn
                        .query_row("SELECT album_id FROM tracks WHERE id = ?1", [track], |r| {
                            r.get::<_, String>(0)
                        })
                        .optional()?;
                    if found.is_some() {
                        break;
                    }
                }
                found.map(|id| ("album", id))
            }
        }
        "artist" => {
            if exists(conn, "artists", &note.item)? {
                Some(("artist", note.item.clone()))
            } else {
                match source.artist_names.get(&note.item) {
                    Some(name) => conn
                        .query_row(
                            "SELECT id FROM artists WHERE key = ?1 ORDER BY missing, id LIMIT 1",
                            [artist_key(name)],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?
                        .map(|id| ("artist", id)),
                    None => None,
                }
            }
        }
        _ => None,
    })
}

/// Что показывает ссылка Navidrome на этом сервере: альбомы и треки по порядку.
fn share_items(
    conn: &Connection,
    source: &Source,
    share: &NavShare,
) -> Result<Vec<(&'static str, String)>> {
    let mut items = Vec::new();
    let add_track =
        |conn: &Connection, id: &str, items: &mut Vec<(&'static str, String)>| -> Result<()> {
            if exists(conn, "tracks", id)? {
                items.push(("track", id.to_owned()));
            }
            Ok(())
        };
    for id in &share.items {
        match share.kind.as_str() {
            "album" => {
                let note = NavNote {
                    user: String::new(),
                    item: id.clone(),
                    kind: "album".to_owned(),
                    plays: 0,
                    played: None,
                    rating: 0,
                    starred: None,
                };
                if let Some((_, album)) = resolve(conn, source, &note)? {
                    items.push(("album", album));
                }
            }
            "media_file" | "song" | "track" => add_track(conn, id, &mut items)?,
            "playlist" => {
                for track in source.playlist_tracks.get(id).into_iter().flatten() {
                    add_track(conn, track, &mut items)?;
                }
            }
            "artist" => {
                let mut statement = conn.prepare(
                    "SELECT a.id FROM albums a JOIN album_artists aa ON aa.album_id = a.id
                     WHERE aa.artist_id = ?1 AND NOT a.missing ORDER BY a.year, a.name",
                )?;
                for album in statement.query_map([id], |r| r.get::<_, String>(0))? {
                    items.push(("album", album?));
                }
            }
            _ => {}
        }
    }
    Ok(items)
}

/// Перенести; с `dry_run` — только посчитать. С `only` переносится только этот пользователь
/// Navidrome (без учёта регистра), остальных перенос не касается: их накопленное на сервере
/// не перезаписывается. Возвращает отчёт для человека.
pub fn import(
    db: &Db,
    navidrome_db: &Path,
    work_dir: &Path,
    dry_run: bool,
    only: Option<&str>,
) -> Result<String> {
    let mut source = with_copy(navidrome_db, work_dir, read_source)?;
    if let Some(only) = only {
        let only = only.to_lowercase();
        let keep = |name: &str| name.to_lowercase() == only;
        source.notes.retain(|n| keep(&n.user));
        source.playlists.retain(|p| keep(&p.owner));
        source.shares.retain(|s| keep(&s.owner));
    }
    db.with(|conn| {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut reports: BTreeMap<String, UserReport> = BTreeMap::new();
        let mut local_users: HashMap<String, Option<(i64, String)>> = HashMap::new();
        let mut local = |tx: &Connection, name: &str| -> Result<Option<(i64, String)>> {
            if let Some(found) = local_users.get(name) {
                return Ok(found.clone());
            }
            let found = tx
                .query_row("SELECT id, name FROM users WHERE name = ?1", [name], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            local_users.insert(name.to_owned(), found.clone());
            Ok(found)
        };

        let mut merged: HashMap<(i64, &'static str, String), Merged> = HashMap::new();
        for note in &source.notes {
            // Соответствие считается и для пользователей, которых на сервере ещё нет:
            // пробный перенос заранее показывает, что найдётся в библиотеке.
            let report = reports.entry(note.user.clone()).or_default();
            let Some((kind, id)) = resolve(&tx, &source, note)? else {
                report.skipped += 1;
                continue;
            };
            match kind {
                "track" => report.tracks += 1,
                "album" => report.albums += 1,
                _ => report.artists += 1,
            }
            let Some((user, local_name)) = local(&tx, &note.user)? else {
                continue;
            };
            report.local = Some(local_name);
            let m = merged.entry((user, kind, id)).or_default();
            m.plays += note.plays;
            if note.played > m.played {
                m.played = note.played.clone();
            }
            m.rating = m.rating.max(note.rating);
            if let Some(starred) = &note.starred
                && m.starred.as_ref().is_none_or(|old| starred < old)
            {
                m.starred = Some(starred.clone());
            }
        }
        for ((user, kind, id), m) in &merged {
            tx.execute(
                "INSERT INTO annotations (user_id, kind, item_id, starred_at, rating, play_count, played_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (user_id, kind, item_id) DO UPDATE SET
                     starred_at = excluded.starred_at, rating = excluded.rating,
                     play_count = excluded.play_count, played_at = excluded.played_at",
                params![user, kind, id, m.starred, m.rating, m.plays, m.played],
            )?;
        }

        for playlist in &source.playlists {
            let report = reports.entry(playlist.owner.clone()).or_default();
            if playlist.smart {
                report.playlists.push(format!("«{}» — умный, пропущен", playlist.name));
                continue;
            }
            let mut known = Vec::with_capacity(playlist.tracks.len());
            for track in &playlist.tracks {
                if exists(&tx, "tracks", track)? {
                    known.push(track.clone());
                }
            }
            let Some((user, local_name)) = local(&tx, &playlist.owner)? else {
                report.playlists.push(format!(
                    "«{}» — пропущен (в библиотеке треков {} из {})",
                    playlist.name,
                    known.len(),
                    playlist.tracks.len()
                ));
                continue;
            };
            report.local = Some(local_name);
            tx.execute("DELETE FROM playlists WHERE id = ?1", [&playlist.id])?;
            if let Some(path) = &playlist.path {
                // Сканер мог уже завести этот файл под своим идентификатором: остаётся один.
                tx.execute("DELETE FROM playlists WHERE path = ?1", [path])?;
            }
            // Размера и времени файла нет — сканер перечитает файл при следующем проходе.
            tx.execute(
                "INSERT INTO playlists (id, owner_id, name, comment, public, created_at, changed_at, path)
                 VALUES (?1, ?2, ?3, ?4, ?5,
                         COALESCE(?6, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                         COALESCE(?7, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')), ?8)",
                params![
                    playlist.id,
                    user,
                    playlist.name,
                    playlist.comment,
                    playlist.public,
                    playlist.created,
                    playlist.changed,
                    playlist.path
                ],
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (?1, ?2, ?3)",
            )?;
            for (position, track) in known.iter().enumerate() {
                insert.execute(params![playlist.id, position as i64, track])?;
            }
            report.playlists.push(format!(
                "«{}» — треков {} из {}",
                playlist.name,
                known.len(),
                playlist.tracks.len()
            ));
        }

        for share in &source.shares {
            let report = reports.entry(share.owner.clone()).or_default();
            let items = share_items(&tx, &source, share)?;
            if items.is_empty() {
                report
                    .shares
                    .push(format!("{} — нечего показать в библиотеке, пропущена", share.id));
                continue;
            }
            let Some((user, local_name)) = local(&tx, &share.owner)? else {
                report.shares.push(format!("{} — пропущена", share.id));
                continue;
            };
            report.local = Some(local_name);
            tx.execute("DELETE FROM shares WHERE id = ?1", [&share.id])?;
            // Без срока у Navidrome ссылка вечная.
            tx.execute(
                "INSERT INTO shares (id, owner_id, description, created_at, expires_ms, last_visited_at, visit_count)
                 VALUES (?1, ?2, ?3, COALESCE(?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                         COALESCE(CAST(ROUND((julianday(?5) - 2440587.5) * 86400000) AS INTEGER), 253402300799000),
                         ?6, ?7)",
                params![
                    share.id,
                    user,
                    share.description,
                    share.created,
                    share.expires,
                    share.visited,
                    share.visits
                ],
            )?;
            for (position, (kind, item)) in items.iter().enumerate() {
                tx.execute(
                    "INSERT INTO share_items (share_id, position, kind, item_id) VALUES (?1, ?2, ?3, ?4)",
                    params![share.id, position as i64, kind, item],
                )?;
            }
            report.shares.push(format!(
                "{} — {}",
                share.id,
                if share.description.is_empty() {
                    format!("элементов {}", items.len())
                } else {
                    share.description.clone()
                }
            ));
        }

        let mut out = String::new();
        writeln!(
            out,
            "{}",
            if dry_run {
                "Пробный перенос из Navidrome (ничего не записано):"
            } else {
                "Перенос из Navidrome:"
            }
        )?;
        if let Some(only) = only
            && reports.is_empty()
        {
            writeln!(out, "  {only}: в Navidrome у такого пользователя ничего нет")?;
        }
        for (name, r) in &reports {
            match &r.local {
                Some(local) => {
                    writeln!(
                        out,
                        "  {name} → {local}: отметок треков {}, альбомов {}, исполнителей {}; не нашлось в библиотеке {}",
                        r.tracks, r.albums, r.artists, r.skipped
                    )?;
                }
                None => {
                    writeln!(
                        out,
                        "  {name}: такого пользователя на сервере нет, ничего не перенесено \
                         (нашлось бы отметок треков {}, альбомов {}, исполнителей {}; нет в библиотеке {})",
                        r.tracks, r.albums, r.artists, r.skipped
                    )?;
                }
            }
            for playlist in &r.playlists {
                writeln!(out, "    плейлист {playlist}")?;
            }
            for share in &r.shares {
                writeln!(out, "    ссылка «Поделиться» {share}")?;
            }
        }
        if dry_run {
            tx.rollback()?;
        } else {
            tx.commit()?;
        }
        Ok(out)
    })
    .context("перенос из Navidrome не удался")
}
