//! Методы чтения каталога: списки альбомов, альбом, исполнители, трек, поиск, жанры,
//! случайные треки. Поля — те, что читает сайт (`music-web/src/api/client.ts`);
//! чего сервер не знает, того в ответе нет.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};

use super::annotations::{self, Notes, note_into};
use super::{Failure, Params};
use crate::library::search;

/// Ответ метода: тело или ошибка Subsonic; внешняя ошибка — сбой базы.
pub type Answer = anyhow::Result<Result<Map<String, Value>, Failure>>;

const MAX_PAGE: usize = 500;

fn body(key: &str, value: Value) -> Answer {
    let mut map = Map::new();
    map.insert(key.to_owned(), value);
    Ok(Ok(map))
}

/// Число из параметра: нет — `default`; не число — ошибка с кодом 10.
fn number(params: &Params, name: &str, default: i64) -> Result<i64, Failure> {
    match params.get(name) {
        None | Some("") => Ok(default),
        Some(value) => value
            .trim()
            .parse()
            .map_err(|_| Failure::missing("Параметр должен быть числом")),
    }
}

fn page(
    params: &Params,
    size: &str,
    offset: &str,
    default: i64,
) -> Result<(usize, usize), Failure> {
    let size = number(params, size, default)?.clamp(0, MAX_PAGE as i64) as usize;
    let offset = number(params, offset, 0)?.max(0) as usize;
    Ok((size, offset))
}

fn put<T: Into<Value>>(map: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value.into());
    }
}

/// Случайные числа без отдельной зависимости: xorshift от зерна из системного генератора.
struct Random(u64);

impl Random {
    fn new() -> Self {
        let mut seed = [0u8; 8];
        let _ = getrandom::fill(&mut seed);
        Self(u64::from_le_bytes(seed) | 1)
    }
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

// ---------- альбомы ----------

pub(crate) struct AlbumRow {
    id: String,
    name: String,
    artist: String,
    artist_id: String,
    year: Option<i64>,
    genre: Option<String>,
    genres: Vec<String>,
    has_cover: bool,
    created: String,
    song_count: i64,
    duration: f64,
}

/// Альбомы с живыми треками; `filter` — условие на `a` (альбом).
/// Обложка есть, если она в файлах или найдена на Deezer (`album_art`).
const ALBUM_SELECT: &str = "SELECT a.id, a.name, a.artist_name, a.artist_id, a.year, a.genre,
        a.cover_track_id IS NOT NULL OR a.id IN (SELECT album_id FROM album_art WHERE found),
        a.created_at, COUNT(t.id), TOTAL(t.duration), a.genres
    FROM albums a JOIN tracks t ON t.album_id = a.id AND NOT t.missing
    WHERE NOT a.missing";

fn album_row(r: &Row) -> rusqlite::Result<AlbumRow> {
    Ok(AlbumRow {
        id: r.get(0)?,
        name: r.get(1)?,
        artist: r.get(2)?,
        artist_id: r.get(3)?,
        year: r.get(4)?,
        genre: r.get(5)?,
        has_cover: r.get(6)?,
        created: r.get(7)?,
        song_count: r.get(8)?,
        duration: r.get(9)?,
        genres: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
    })
}

pub(crate) fn albums_where(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> anyhow::Result<Vec<AlbumRow>> {
    let sql = format!("{ALBUM_SELECT} {filter} GROUP BY a.id");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(args, album_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn album_json(a: &AlbumRow) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), a.id.clone().into());
    m.insert("name".into(), a.name.clone().into());
    m.insert("artist".into(), a.artist.clone().into());
    m.insert("artistId".into(), a.artist_id.clone().into());
    put(
        &mut m,
        "coverArt",
        a.has_cover.then(|| format!("al-{}", a.id)),
    );
    m.insert("songCount".into(), a.song_count.into());
    m.insert("duration".into(), (a.duration.trunc() as i64).into());
    m.insert("created".into(), a.created.clone().into());
    put(&mut m, "year", a.year.filter(|y| *y > 0));
    put(&mut m, "genre", a.genre.clone());
    m
}

/// Альбом с личными полями пользователя.
pub(crate) fn album_value(a: &AlbumRow, notes: &Notes) -> Value {
    let mut m = album_json(a);
    note_into(&mut m, notes.get(&a.id));
    Value::Object(m)
}

/// Треки с личными полями пользователя.
pub(crate) fn noted_tracks(
    conn: &Connection,
    user: Option<i64>,
    mut tracks: Vec<Value>,
) -> anyhow::Result<Vec<Value>> {
    if user.is_some() && !tracks.is_empty() {
        annotations::decorate(&mut tracks, &annotations::notes(conn, user, "track")?);
    }
    Ok(tracks)
}

fn by_name(a: &AlbumRow) -> (String, String, String) {
    (a.name.to_lowercase(), a.artist.to_lowercase(), a.id.clone())
}

pub fn album_list(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(kind) = params.get("type") else {
        return Ok(Err(Failure::missing("Нет параметра type")));
    };
    let (size, offset) = match page(params, "size", "offset", 10) {
        Ok(page) => page,
        Err(failure) => return Ok(Err(failure)),
    };
    let mut albums = match kind {
        "frequent" | "recent" | "starred" | "highest" => {
            let notes = annotations::notes(conn, user, "album")?;
            let mut all: Vec<(AlbumRow, &annotations::Note)> = albums_where(conn, "", [])?
                .into_iter()
                .filter_map(|a| notes.get(&a.id).map(|n| (a, n)))
                .filter(|(_, n)| match kind {
                    "frequent" => n.plays > 0,
                    "recent" => n.played.is_some(),
                    "starred" => n.starred.is_some(),
                    _ => n.rating > 0,
                })
                .collect();
            match kind {
                "frequent" => all.sort_by(|a, b| {
                    b.1.plays
                        .cmp(&a.1.plays)
                        .then_with(|| b.1.played.cmp(&a.1.played))
                }),
                "recent" => all.sort_by(|a, b| b.1.played.cmp(&a.1.played)),
                "starred" => all.sort_by(|a, b| b.1.starred.cmp(&a.1.starred)),
                _ => all.sort_by(|a, b| {
                    b.1.rating
                        .cmp(&a.1.rating)
                        .then_with(|| by_name(&a.0).cmp(&by_name(&b.0)))
                }),
            }
            all.into_iter().map(|(a, _)| a).collect()
        }
        "newest" => {
            let mut all = albums_where(conn, "", [])?;
            all.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
            all
        }
        "alphabeticalByName" => {
            let mut all = albums_where(conn, "", [])?;
            all.sort_by_cached_key(by_name);
            all
        }
        "alphabeticalByArtist" => {
            let mut all = albums_where(conn, "", [])?;
            all.sort_by_cached_key(|a| {
                (a.artist.to_lowercase(), a.name.to_lowercase(), a.id.clone())
            });
            all
        }
        "random" => {
            let mut all = albums_where(conn, "", [])?;
            Random::new().shuffle(&mut all);
            all
        }
        "byYear" => {
            let (Some(_), Some(_)) = (params.get("fromYear"), params.get("toYear")) else {
                return Ok(Err(Failure::missing("Нет параметров fromYear и toYear")));
            };
            let (from, to) = match (number(params, "fromYear", 0), number(params, "toYear", 0)) {
                (Ok(from), Ok(to)) => (from, to),
                (Err(failure), _) | (_, Err(failure)) => return Ok(Err(failure)),
            };
            let (low, high) = (from.min(to), from.max(to));
            let mut all = albums_where(conn, "AND a.year BETWEEN ?1 AND ?2", params![low, high])?;
            all.sort_by_cached_key(|a| (a.year.unwrap_or(0), a.name.to_lowercase(), a.id.clone()));
            if from > to {
                all.reverse();
            }
            all
        }
        "byGenre" => {
            let Some(genre) = params.get("genre") else {
                return Ok(Err(Failure::missing("Нет параметра genre")));
            };
            let genre = genre.to_lowercase();
            let mut all: Vec<AlbumRow> = albums_where(conn, "", [])?
                .into_iter()
                .filter(|a| a.genres.iter().any(|g| g.to_lowercase() == genre))
                .collect();
            all.sort_by_cached_key(by_name);
            all
        }
        _ => {
            return Ok(Err(Failure {
                code: super::code::GENERIC,
                message: "Такого порядка списка альбомов сервер не знает",
            }));
        }
    };
    let notes = annotations::notes(conn, user, "album")?;
    let albums: Vec<Value> = albums
        .drain(..)
        .skip(offset)
        .take(size)
        .map(|a| album_value(&a, &notes))
        .collect();
    body("albumList2", json!({ "album": albums }))
}

// ---------- треки ----------

pub(crate) const TRACK_SELECT: &str =
    "SELECT t.id, t.title, t.artist, t.artist_id, t.album, t.album_id,
        t.track_no, t.disc_no, t.year, t.genre, t.duration, t.bit_rate, t.bit_depth,
        t.sample_rate, t.channels, t.suffix, t.size, t.created_at, t.has_cover,
        a.cover_track_id IS NOT NULL OR a.id IN (SELECT album_id FROM album_art WHERE found),
        t.mbz_track_id, t.replay_gain
    FROM tracks t JOIN albums a ON a.id = t.album_id";

pub(crate) fn content_type(suffix: &str) -> &'static str {
    match suffix.to_ascii_lowercase().as_str() {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn track_json(r: &Row) -> rusqlite::Result<Value> {
    let id: String = r.get(0)?;
    let album_id: String = r.get(5)?;
    let suffix: String = r.get::<_, String>(15)?.to_ascii_lowercase();
    let duration: f64 = r.get(10)?;
    let has_cover: bool = r.get(18)?;
    let album_cover: bool = r.get(19)?;
    let positive = |i: usize| -> rusqlite::Result<Option<i64>> {
        Ok(r.get::<_, Option<i64>>(i)?.filter(|v| *v > 0))
    };

    let mut m = Map::new();
    m.insert("id".into(), id.clone().into());
    m.insert("parent".into(), album_id.clone().into());
    m.insert("isDir".into(), false.into());
    m.insert("title".into(), r.get::<_, String>(1)?.into());
    m.insert("album".into(), r.get::<_, String>(4)?.into());
    m.insert("artist".into(), r.get::<_, String>(2)?.into());
    put(&mut m, "track", positive(6)?);
    put(&mut m, "year", positive(8)?);
    put(&mut m, "genre", r.get::<_, Option<String>>(9)?);
    let cover = if has_cover {
        Some(format!("mf-{id}"))
    } else {
        album_cover.then(|| format!("al-{album_id}"))
    };
    put(&mut m, "coverArt", cover);
    m.insert("size".into(), r.get::<_, i64>(16)?.into());
    m.insert("contentType".into(), content_type(&suffix).into());
    m.insert("suffix".into(), suffix.into());
    m.insert("duration".into(), (duration.trunc() as i64).into());
    put(&mut m, "bitRate", positive(11)?);
    // Глубину Navidrome отдаёт всегда, неизвестную — нулём.
    m.insert("bitDepth".into(), positive(12)?.unwrap_or(0).into());
    put(&mut m, "samplingRate", positive(13)?);
    put(&mut m, "channelCount", positive(14)?);
    put(&mut m, "discNumber", positive(7)?);
    m.insert("created".into(), r.get::<_, String>(17)?.into());
    m.insert("albumId".into(), album_id.into());
    m.insert("artistId".into(), r.get::<_, String>(3)?.into());
    m.insert("type".into(), "music".into());
    m.insert("isVideo".into(), false.into());
    m.insert("mediaType".into(), "song".into());
    put(&mut m, "musicBrainzId", r.get::<_, Option<String>>(20)?);
    // Выравнивание громкости: сайт его не читает, читают приложения вроде Amperfy.
    if let Some(gain) = r
        .get::<_, Option<String>>(21)?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    {
        m.insert("replayGain".into(), gain);
    }
    Ok(Value::Object(m))
}

pub(crate) fn tracks_where(
    conn: &Connection,
    rest: &str,
    args: impl rusqlite::Params,
) -> anyhow::Result<Vec<Value>> {
    let sql = format!("{TRACK_SELECT} {rest}");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(args, track_json)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn song(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let found = tracks_where(conn, "WHERE t.id = ?1 AND NOT t.missing", [id])?;
    let found = noted_tracks(conn, user, found)?;
    match found.into_iter().next() {
        Some(track) => body("song", track),
        None => Ok(Err(Failure::not_found("Трек не найден"))),
    }
}

pub fn album(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let Some(album) = albums_where(conn, "AND a.id = ?1", [id])?
        .into_iter()
        .next()
    else {
        return Ok(Err(Failure::not_found("Альбом не найден")));
    };
    let songs = tracks_where(
        conn,
        "WHERE t.album_id = ?1 AND NOT t.missing
         ORDER BY COALESCE(t.disc_no, 0), COALESCE(t.track_no, 0), lower(t.title), t.path",
        [id],
    )?;
    let songs = noted_tracks(conn, user, songs)?;
    let mut discs = conn.prepare(
        "SELECT COALESCE(disc_no, 1), MIN(disc_subtitle) FROM tracks
         WHERE album_id = ?1 AND NOT missing AND disc_subtitle IS NOT NULL
         GROUP BY COALESCE(disc_no, 1) ORDER BY 1",
    )?;
    let disc_titles: Vec<Value> = discs
        .query_map([id], |r| {
            Ok(json!({ "disc": r.get::<_, i64>(0)?, "title": r.get::<_, String>(1)? }))
        })?
        .collect::<Result<_, _>>()?;

    let mut m = album_json(&album);
    note_into(
        &mut m,
        annotations::notes(conn, user, "album")?.get(&album.id),
    );
    m.insert("song".into(), songs.into());
    if !disc_titles.is_empty() {
        m.insert("discTitles".into(), disc_titles.into());
    }
    body("album", Value::Object(m))
}

// ---------- исполнители ----------

pub(crate) struct ArtistRow {
    pub(crate) id: String,
    pub(crate) name: String,
    album_count: i64,
    has_cover: bool,
}

/// Исполнители; `join` — `JOIN` (только исполнители альбомов, как в списке Navidrome) или `LEFT JOIN`.
/// Число альбомов — те, где исполнитель среди исполнителей альбома.
pub(crate) fn artists_where(
    conn: &Connection,
    join: &str,
    filter: &str,
    args: impl rusqlite::Params,
) -> anyhow::Result<Vec<ArtistRow>> {
    let sql = format!(
        "SELECT ar.id, ar.name, COUNT(DISTINCT al.id), COALESCE(MAX(al.cover_track_id IS NOT NULL), 0)
             OR EXISTS (SELECT 1 FROM artist_info i WHERE i.artist_id = ar.id AND i.image IS NOT NULL)
         FROM artists ar {join} album_artists aa ON aa.artist_id = ar.id
             {join} albums al ON al.id = aa.album_id AND NOT al.missing
         WHERE NOT ar.missing {filter} GROUP BY ar.id"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(args, |r| {
        Ok(ArtistRow {
            id: r.get(0)?,
            name: r.get(1)?,
            album_count: r.get(2)?,
            has_cover: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn artist_json(a: &ArtistRow) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), a.id.clone().into());
    m.insert("name".into(), a.name.clone().into());
    put(
        &mut m,
        "coverArt",
        a.has_cover.then(|| format!("ar-{}", a.id)),
    );
    m.insert("albumCount".into(), a.album_count.into());
    m
}

/// Буква группы: первая буква имени в верхнем регистре, не буква — `#`.
pub(crate) fn artist_value(a: &ArtistRow, notes: &Notes) -> Value {
    let mut m = artist_json(a);
    note_into(&mut m, notes.get(&a.id));
    Value::Object(m)
}

fn index_letter(name: &str) -> String {
    match name.chars().next() {
        Some(c) if c.is_alphabetic() => c.to_uppercase().collect(),
        _ => "#".to_owned(),
    }
}

pub fn artists(conn: &Connection, _params: &Params, user: Option<i64>) -> Answer {
    let mut all = artists_where(conn, "JOIN", "", [])?;
    all.sort_by_cached_key(|a| (index_letter(&a.name), a.name.to_lowercase(), a.id.clone()));
    let notes = annotations::notes(conn, user, "artist")?;
    let mut index: Vec<Value> = Vec::new();
    let mut current: Option<(String, Vec<Value>)> = None;
    for artist in &all {
        let letter = index_letter(&artist.name);
        match &mut current {
            Some((name, list)) if *name == letter => list.push(artist_value(artist, &notes)),
            _ => {
                if let Some((name, list)) = current.take() {
                    index.push(json!({ "name": name, "artist": list }));
                }
                current = Some((letter, vec![artist_value(artist, &notes)]));
            }
        }
    }
    if let Some((name, list)) = current {
        index.push(json!({ "name": name, "artist": list }));
    }
    body("artists", json!({ "ignoredArticles": "", "index": index }))
}

pub fn artist(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let Some(artist) = artists_where(conn, "LEFT JOIN", "AND ar.id = ?1", [id])?
        .into_iter()
        .next()
    else {
        return Ok(Err(Failure::not_found("Исполнитель не найден")));
    };
    let mut albums = albums_where(
        conn,
        "AND a.id IN (SELECT album_id FROM album_artists WHERE artist_id = ?1)",
        [id],
    )?;
    albums.sort_by_cached_key(|a| {
        (
            std::cmp::Reverse(a.year.unwrap_or(0)),
            a.name.to_lowercase(),
        )
    });
    let mut m = artist_json(&artist);
    note_into(
        &mut m,
        annotations::notes(conn, user, "artist")?.get(&artist.id),
    );
    let album_notes = annotations::notes(conn, user, "album")?;
    m.insert(
        "album".into(),
        albums
            .iter()
            .map(|a| album_value(a, &album_notes))
            .collect::<Vec<_>>()
            .into(),
    );
    body("artist", Value::Object(m))
}

// ---------- поиск, жанры, случайные ----------

pub fn search(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(query) = params.get("query") else {
        return Ok(Err(Failure::missing("Нет параметра query")));
    };
    let pages = (
        page(params, "songCount", "songOffset", 20),
        page(params, "albumCount", "albumOffset", 20),
        page(params, "artistCount", "artistOffset", 20),
    );
    let ((songs, song_skip), (albums, album_skip), (artists, artist_skip)) = match pages {
        (Ok(s), Ok(al), Ok(ar)) => (s, al, ar),
        (Err(f), _, _) | (_, Err(f), _) | (_, _, Err(f)) => return Ok(Err(f)),
    };
    let fts = search::fts_query(query);
    // Пустой запрос (или `""`) — всё подряд, как у Navidrome; непустой, но без слов для поиска
    // (одна буква, одни знаки) — ничего.
    if fts.is_none() && !query.trim().trim_matches('"').is_empty() {
        return body(
            "searchResult3",
            json!({ "artist": [], "album": [], "song": [] }),
        );
    }

    let song: Vec<Value> = if songs == 0 {
        Vec::new()
    } else {
        match &fts {
            None => tracks_where(
                conn,
                "WHERE NOT t.missing ORDER BY t.path LIMIT ?1 OFFSET ?2",
                params![songs as i64, song_skip as i64],
            )?,
            Some(q) => tracks_where(
                conn,
                &format!(
                    "JOIN tracks_fts ON tracks_fts.id = t.id
                     WHERE tracks_fts MATCH ?1 AND NOT t.missing
                     ORDER BY {}, tracks_fts.title, t.path LIMIT ?2 OFFSET ?3",
                    search::TRACK_RANK
                ),
                params![q, songs as i64, song_skip as i64],
            )?,
        }
    };

    let song = noted_tracks(conn, user, song)?;
    let album_notes = annotations::notes(conn, user, "album")?;
    let artist_notes = annotations::notes(conn, user, "artist")?;
    let mut album_rows = match &fts {
        None => albums_where(conn, "", [])?,
        Some(q) => albums_where(
            conn,
            "AND a.id IN (SELECT id FROM albums_fts WHERE albums_fts MATCH ?1)",
            [q],
        )?,
    };
    album_rows.sort_by_cached_key(by_name);
    let album: Vec<Value> = album_rows
        .iter()
        .skip(album_skip)
        .take(albums)
        .map(|a| album_value(a, &album_notes))
        .collect();

    let mut artist_rows = match &fts {
        None => artists_where(conn, "JOIN", "", [])?,
        Some(q) => artists_where(
            conn,
            "LEFT JOIN",
            "AND ar.id IN (SELECT id FROM artists_fts WHERE artists_fts MATCH ?1)",
            [q],
        )?,
    };
    artist_rows.sort_by_cached_key(|a| (a.name.to_lowercase(), a.id.clone()));
    let artist: Vec<Value> = artist_rows
        .iter()
        .skip(artist_skip)
        .take(artists)
        .map(|a| artist_value(a, &artist_notes))
        .collect();

    body(
        "searchResult3",
        json!({ "artist": artist, "album": album, "song": song }),
    )
}

/// Жанры: каждый жанр трека считается отдельно, разные регистры — один жанр. Написание — как у
/// трека, добавленного раньше всех (так выходит у Navidrome).
/// Готовый список жанров: (база, версия библиотеки, ответ). Жанры меняются только со сканированием,
/// а собрать их — прочитать всю таблицу треков (~9 мс против ~0,3 мс из памяти).
static GENRES: std::sync::Mutex<Option<(String, i64, Value)>> = std::sync::Mutex::new(None);

pub fn genres(conn: &Connection, _params: &Params, _user: Option<i64>) -> Answer {
    let path = conn.path().unwrap_or_default().to_owned();
    let version = crate::db::library_version(conn)?;
    if let Some((p, v, genre)) = GENRES.lock().unwrap().as_ref()
        && *p == path
        && *v == version
    {
        return body("genres", json!({ "genre": genre }));
    }
    let genre = Value::Array(collect_genres(conn)?);
    *GENRES.lock().unwrap() = Some((path, version, genre.clone()));
    body("genres", json!({ "genre": genre }))
}

fn collect_genres(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    struct Genre {
        name: String,
        songs: i64,
        albums: std::collections::HashSet<String>,
    }
    let mut statement = conn.prepare(
        "SELECT genres, album_id FROM tracks WHERE NOT missing AND genres <> '[]'
         ORDER BY created_at, path",
    )?;
    let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut by_key: std::collections::HashMap<String, Genre> = std::collections::HashMap::new();
    for row in rows {
        let (genres, album) = row?;
        let mut seen = std::collections::HashSet::new();
        for name in serde_json::from_str::<Vec<String>>(&genres).unwrap_or_default() {
            let key = name.to_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let genre = by_key.entry(key).or_insert_with(|| Genre {
                name,
                songs: 0,
                albums: Default::default(),
            });
            genre.songs += 1;
            genre.albums.insert(album.clone());
        }
    }
    let mut all: Vec<Genre> = by_key.into_values().collect();
    // Сначала самые частые по песням, затем по альбомам, затем по имени (порядок Navidrome).
    all.sort_by(|a, b| {
        b.songs
            .cmp(&a.songs)
            .then_with(|| b.albums.len().cmp(&a.albums.len()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(all
        .iter()
        .map(|g| json!({ "value": g.name, "songCount": g.songs, "albumCount": g.albums.len() }))
        .collect())
}

pub fn random_songs(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let size = match number(params, "size", 10) {
        Ok(size) => size.clamp(0, MAX_PAGE as i64) as usize,
        Err(failure) => return Ok(Err(failure)),
    };
    let (from, to) = match (
        number(params, "fromYear", i64::MIN),
        number(params, "toYear", i64::MAX),
    ) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(failure), _) | (_, Err(failure)) => return Ok(Err(failure)),
    };
    let genre = params
        .get("genre")
        .filter(|g| !g.is_empty())
        .map(str::to_lowercase);
    let years = from != i64::MIN || to != i64::MAX;

    // Жанр сравнивается в Rust: lower() и NOCASE в SQLite понимают только латиницу.
    let mut statement = conn.prepare("SELECT id, genres, year FROM tracks WHERE NOT missing")?;
    let mut ids: Vec<String> = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .filter_map(|row| row.ok())
        .filter(|(_, g, y)| {
            genre.as_ref().is_none_or(|want| {
                serde_json::from_str::<Vec<String>>(g)
                    .unwrap_or_default()
                    .iter()
                    .any(|g| g.to_lowercase() == *want)
            }) && (!years || y.is_some_and(|y| y >= from && y <= to))
        })
        .map(|(id, _, _)| id)
        .collect();
    Random::new().shuffle(&mut ids);
    ids.truncate(size);

    let mut song = Vec::with_capacity(ids.len());
    let sql = format!("{TRACK_SELECT} WHERE t.id = ?1");
    let mut statement = conn.prepare(&sql)?;
    for id in &ids {
        if let Some(track) = statement.query_row([id], track_json).optional()? {
            song.push(track);
        }
    }
    let song = noted_tracks(conn, user, song)?;
    body("randomSongs", json!({ "song": song }))
}

pub fn music_folders(_conn: &Connection, _params: &Params, _user: Option<i64>) -> Answer {
    body(
        "musicFolders",
        json!({ "musicFolder": [{ "id": 1, "name": "Music Library" }] }),
    )
}

/// Отмеченное пользователем: живые треки, альбомы, исполнители.
pub fn starred2(conn: &Connection, _params: &Params, user: Option<i64>) -> Answer {
    let Some(uid) = user else {
        return body("starred2", json!({ "artist": [], "album": [], "song": [] }));
    };
    let marked = |kind: &str| {
        format!(
            "SELECT item_id FROM annotations WHERE user_id = ?1 AND kind = '{kind}' AND starred_at IS NOT NULL"
        )
    };
    let song = tracks_where(
        conn,
        &format!(
            // Как у Navidrome: от последней отметки к первой.
            "WHERE t.id IN ({}) AND NOT t.missing
             ORDER BY (SELECT starred_at FROM annotations
                       WHERE user_id = ?1 AND kind = 'track' AND item_id = t.id) DESC, t.path",
            marked("track")
        ),
        [uid],
    )?;
    let song = noted_tracks(conn, user, song)?;
    let album_notes = annotations::notes(conn, user, "album")?;
    let mut albums = albums_where(conn, &format!("AND a.id IN ({})", marked("album")), [uid])?;
    albums.sort_by_cached_key(by_name);
    let starred_at = |notes: &annotations::Notes, id: &str| {
        notes
            .get(id)
            .and_then(|n| n.starred.clone())
            .unwrap_or_default()
    };
    albums.sort_by_cached_key(|a| std::cmp::Reverse(starred_at(&album_notes, &a.id)));
    let album: Vec<Value> = albums
        .iter()
        .map(|a| album_value(a, &album_notes))
        .collect();
    let artist_notes = annotations::notes(conn, user, "artist")?;
    let mut artists = artists_where(
        conn,
        "LEFT JOIN",
        &format!("AND ar.id IN ({})", marked("artist")),
        [uid],
    )?;
    artists.sort_by_cached_key(|a| std::cmp::Reverse(starred_at(&artist_notes, &a.id)));
    let artist: Vec<Value> = artists
        .iter()
        .map(|a| artist_value(a, &artist_notes))
        .collect();
    body(
        "starred2",
        json!({ "artist": artist, "album": album, "song": song }),
    )
}

// ---------- обзор по папкам (старые методы Subsonic, для приложений вроде Amperfy) ----------

/// `getIndexes`: те же исполнители, что у `getArtists`, в старом конверте.
/// Время изменения — версия библиотеки: приложение по нему понимает, что пора перечитать.
pub fn indexes(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let mut found = match artists(conn, params, user)? {
        Ok(found) => found,
        Err(failure) => return Ok(Err(failure)),
    };
    let mut value = found.remove("artists").unwrap_or_else(|| json!({}));
    if let Value::Object(m) = &mut value {
        m.insert(
            "lastModified".into(),
            crate::db::library_version(conn)?.into(),
        );
    }
    body("indexes", value)
}

/// `getMusicDirectory`: папка исполнителя — его альбомы, папка альбома — его треки.
/// Так же раскладывает библиотеку Navidrome.
pub fn music_directory(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    if let Some(album) = albums_where(conn, "AND a.id = ?1", [id])?
        .into_iter()
        .next()
    {
        let songs = tracks_where(
            conn,
            "WHERE t.album_id = ?1 AND NOT t.missing
             ORDER BY COALESCE(t.disc_no, 0), COALESCE(t.track_no, 0), lower(t.title), t.path",
            [id],
        )?;
        let songs = noted_tracks(conn, user, songs)?;
        let mut m = Map::new();
        m.insert("id".into(), album.id.clone().into());
        m.insert("parent".into(), album.artist_id.clone().into());
        m.insert("name".into(), album.name.clone().into());
        note_into(
            &mut m,
            annotations::notes(conn, user, "album")?.get(&album.id),
        );
        m.insert("child".into(), songs.into());
        return body("directory", Value::Object(m));
    }
    let Some(artist) = artists_where(conn, "LEFT JOIN", "AND ar.id = ?1", [id])?
        .into_iter()
        .next()
    else {
        return Ok(Err(Failure::not_found("Папка не найдена")));
    };
    let mut albums = albums_where(
        conn,
        "AND a.id IN (SELECT album_id FROM album_artists WHERE artist_id = ?1)",
        [id],
    )?;
    albums.sort_by_cached_key(|a| (a.year.unwrap_or(0), a.name.to_lowercase(), a.id.clone()));
    let notes = annotations::notes(conn, user, "album")?;
    let child: Vec<Value> = albums
        .iter()
        .map(|a| {
            let mut m = album_json(a);
            note_into(&mut m, notes.get(&a.id));
            m.insert("parent".into(), artist.id.clone().into());
            m.insert("isDir".into(), true.into());
            m.insert("title".into(), a.name.clone().into());
            m.insert("album".into(), a.name.clone().into());
            Value::Object(m)
        })
        .collect();
    let mut m = Map::new();
    m.insert("id".into(), artist.id.clone().into());
    m.insert("name".into(), artist.name.clone().into());
    note_into(
        &mut m,
        annotations::notes(conn, user, "artist")?.get(&artist.id),
    );
    m.insert("child".into(), child.into());
    body("directory", Value::Object(m))
}

/// Радио и подкастов у сервера нет: честные пустые списки, чтобы приложения не спотыкались.
pub fn radio_stations(_conn: &Connection, _params: &Params, _user: Option<i64>) -> Answer {
    body(
        "internetRadioStations",
        json!({ "internetRadioStation": [] }),
    )
}

pub fn podcasts(_conn: &Connection, _params: &Params, _user: Option<i64>) -> Answer {
    body("podcasts", json!({ "channel": [] }))
}

pub fn newest_podcasts(_conn: &Connection, _params: &Params, _user: Option<i64>) -> Answer {
    body("newestPodcasts", json!({ "episode": [] }))
}
