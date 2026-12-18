//! Плейлисты пользователей. Состав хранится по позициям; пропавшие треки остаются в составе,
//! но в `entry` не показываются, и номера `songIndexToRemove` считаются по показанному списку.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use super::catalog::{Answer, noted_tracks, tracks_where};
use super::{Failure, Params};
use crate::covers;
use crate::library::random_id;

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

struct Playlist {
    id: String,
    owner_id: i64,
    owner: String,
    name: String,
    comment: Option<String>,
    public: bool,
    created: String,
    changed: String,
    /// Плейлист из файла m3u: состав ведёт файл, поэтому для приложений он «только чтение».
    from_file: bool,
}

fn load(conn: &Connection, id: &str) -> anyhow::Result<Option<Playlist>> {
    Ok(conn
        .query_row(
            "SELECT p.id, p.owner_id, u.name, p.name, p.comment, p.public, p.created_at, p.changed_at,
                    p.path IS NOT NULL
             FROM playlists p JOIN users u ON u.id = p.owner_id WHERE p.id = ?1",
            [id],
            |r| {
                Ok(Playlist {
                    id: r.get(0)?,
                    owner_id: r.get(1)?,
                    owner: r.get(2)?,
                    name: r.get(3)?,
                    comment: r.get(4)?,
                    public: r.get(5)?,
                    created: r.get(6)?,
                    changed: r.get(7)?,
                    from_file: r.get(8)?,
                })
            },
        )
        .optional()?)
}

fn summary(
    conn: &Connection,
    p: &Playlist,
    user: Option<i64>,
) -> anyhow::Result<Map<String, Value>> {
    let (count, duration): (i64, f64) = conn.query_row(
        "SELECT COUNT(t.id), TOTAL(t.duration) FROM playlist_tracks pt
         JOIN tracks t ON t.id = pt.track_id AND NOT t.missing WHERE pt.playlist_id = ?1",
        [&p.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // Обложка — мозаика из альбомов плейлиста (covers::playlist_tiles); хвост меняется вместе
    // с плейлистом, чтобы браузер не держал старую картинку.
    let has_cover: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM playlist_tracks pt
             JOIN tracks t ON t.id = pt.track_id AND NOT t.missing
             JOIN albums a ON a.id = t.album_id AND a.cover_track_id IS NOT NULL
             WHERE pt.playlist_id = ?1)",
        [&p.id],
        |r| r.get(0),
    )?;
    let cover = has_cover.then(|| format!("pl-{}_{:x}", p.id, covers::version(&p.changed)));
    let mut m = Map::new();
    m.insert("id".into(), p.id.clone().into());
    m.insert("name".into(), p.name.clone().into());
    if let Some(comment) = &p.comment {
        m.insert("comment".into(), comment.clone().into());
    }
    m.insert("owner".into(), p.owner.clone().into());
    m.insert("public".into(), p.public.into());
    m.insert("songCount".into(), count.into());
    m.insert("duration".into(), (duration.trunc() as i64).into());
    m.insert("created".into(), p.created.clone().into());
    m.insert("changed".into(), p.changed.clone().into());
    m.insert(
        "readonly".into(),
        (p.from_file || user != Some(p.owner_id)).into(),
    );
    if let Some(cover) = cover {
        m.insert("coverArt".into(), cover.into());
    }
    Ok(m)
}

fn full(conn: &Connection, p: &Playlist, user: Option<i64>) -> anyhow::Result<Value> {
    let mut m = summary(conn, p, user)?;
    let entry = tracks_where(
        conn,
        "JOIN playlist_tracks pt ON pt.track_id = t.id
         WHERE pt.playlist_id = ?1 AND NOT t.missing ORDER BY pt.position",
        [&p.id],
    )?;
    m.insert("entry".into(), noted_tracks(conn, user, entry)?.into());
    Ok(Value::Object(m))
}

fn need_user(user: Option<i64>) -> Result<i64, Failure> {
    user.ok_or_else(|| Failure::missing("Нужен пользователь (у команды call — --user)"))
}

/// Известные серверу треки из списка, по порядку, с повторами.
fn known_tracks<'a>(
    conn: &Connection,
    ids: impl Iterator<Item = &'a str>,
) -> anyhow::Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT EXISTS (SELECT 1 FROM tracks WHERE id = ?1)")?;
    let mut out = Vec::new();
    for id in ids {
        if statement.query_row([id], |r| r.get::<_, bool>(0))? {
            out.push(id.to_owned());
        }
    }
    Ok(out)
}

/// Записать состав заново: позиции 0..n подряд.
fn write_tracks(tx: &Transaction, playlist: &str, tracks: &[String]) -> anyhow::Result<()> {
    tx.execute(
        "DELETE FROM playlist_tracks WHERE playlist_id = ?1",
        [playlist],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (?1, ?2, ?3)",
    )?;
    for (position, track) in tracks.iter().enumerate() {
        insert.execute(params![playlist, position as i64, track])?;
    }
    Ok(())
}

/// Весь состав: (трек, показывается ли он в `entry`).
fn stored_tracks(conn: &Connection, playlist: &str) -> anyhow::Result<Vec<(String, bool)>> {
    let mut statement = conn.prepare(
        "SELECT pt.track_id, COALESCE(NOT t.missing, 0) FROM playlist_tracks pt
         LEFT JOIN tracks t ON t.id = pt.track_id
         WHERE pt.playlist_id = ?1 ORDER BY pt.position",
    )?;
    let rows = statement.query_map([playlist], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn touch(tx: &Transaction, playlist: &str) -> anyhow::Result<()> {
    tx.execute(
        &format!("UPDATE playlists SET changed_at = {NOW} WHERE id = ?1"),
        [playlist],
    )?;
    Ok(())
}

pub fn get_playlists(conn: &Connection, _params: &Params, user: Option<i64>) -> Answer {
    let mut statement = conn.prepare(
        "SELECT id FROM playlists WHERE public OR owner_id = ?1 ORDER BY changed_at DESC, id",
    )?;
    let ids: Vec<String> = statement
        .query_map([user.unwrap_or(-1)], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut playlist = Vec::new();
    for id in ids {
        if let Some(p) = load(conn, &id)? {
            playlist.push(Value::Object(summary(conn, &p, user)?));
        }
    }
    let mut map = Map::new();
    map.insert("playlists".into(), json!({ "playlist": playlist }));
    Ok(Ok(map))
}

pub fn get_playlist(conn: &Connection, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    match load(conn, id)? {
        Some(p) if p.public || Some(p.owner_id) == user => {
            let mut map = Map::new();
            map.insert("playlist".into(), full(conn, &p, user)?);
            Ok(Ok(map))
        }
        _ => Ok(Err(Failure::not_found("Плейлист не найден"))),
    }
}

/// Свой плейлист для изменения: нет — 70, чужой — 50.
fn own(conn: &Connection, id: &str, user: i64) -> anyhow::Result<Result<Playlist, Failure>> {
    Ok(match load(conn, id)? {
        None => Err(Failure::not_found("Плейлист не найден")),
        Some(p) if p.owner_id != user => Err(Failure::not_authorized()),
        Some(p) => Ok(p),
    })
}

pub fn create_playlist(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let songs = known_tracks(conn, params.all("songId"))?;
    let id = match params.get("playlistId") {
        Some(id) => {
            let p = match own(conn, id, user)? {
                Ok(p) => p,
                Err(failure) => return Ok(Err(failure)),
            };
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            // Пустой список состав не меняет — так ведёт себя и Navidrome.
            if !songs.is_empty() {
                write_tracks(&tx, &p.id, &songs)?;
            }
            if let Some(name) = params.get("name") {
                tx.execute(
                    "UPDATE playlists SET name = ?1 WHERE id = ?2",
                    params![name, p.id],
                )?;
            }
            touch(&tx, &p.id)?;
            tx.commit()?;
            p.id
        }
        None => {
            let Some(name) = params.get("name") else {
                return Ok(Err(Failure::missing("Нет параметра name")));
            };
            let id = random_id();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO playlists (id, owner_id, name) VALUES (?1, ?2, ?3)",
                params![id, user, name],
            )?;
            write_tracks(&tx, &id, &songs)?;
            tx.commit()?;
            id
        }
    };
    let p = load(conn, &id)?.expect("только что записан");
    let mut map = Map::new();
    map.insert("playlist".into(), full(conn, &p, Some(user))?);
    Ok(Ok(map))
}

pub fn update_playlist(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(id) = params.get("playlistId") else {
        return Ok(Err(Failure::missing("Нет параметра playlistId")));
    };
    let p = match own(conn, id, user)? {
        Ok(p) => p,
        Err(failure) => return Ok(Err(failure)),
    };
    let add = known_tracks(conn, params.all("songIdToAdd"))?;
    let remove: Vec<usize> = params
        .all("songIndexToRemove")
        .filter_map(|i| i.trim().parse().ok())
        .collect();

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(name) = params.get("name") {
        tx.execute(
            "UPDATE playlists SET name = ?1 WHERE id = ?2",
            params![name, p.id],
        )?;
    }
    if let Some(comment) = params.get("comment") {
        tx.execute(
            "UPDATE playlists SET comment = ?1 WHERE id = ?2",
            params![comment, p.id],
        )?;
    }
    if let Some(public) = params.get("public") {
        let public = public.eq_ignore_ascii_case("true");
        tx.execute(
            "UPDATE playlists SET public = ?1 WHERE id = ?2",
            params![public, p.id],
        )?;
    }
    if !remove.is_empty() || !add.is_empty() {
        let stored = stored_tracks(&tx, &p.id)?;
        let mut visible = 0usize;
        let mut kept = Vec::with_capacity(stored.len() + add.len());
        for (track, shown) in stored {
            let index = shown.then(|| {
                visible += 1;
                visible - 1
            });
            if index.is_none_or(|i| !remove.contains(&i)) {
                kept.push(track);
            }
        }
        kept.extend(add);
        write_tracks(&tx, &p.id, &kept)?;
    }
    touch(&tx, &p.id)?;
    tx.commit()?;
    Ok(Ok(Map::new()))
}

pub fn delete_playlist(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let p = match own(conn, id, user)? {
        Ok(p) => p,
        Err(failure) => return Ok(Err(failure)),
    };
    conn.execute("DELETE FROM playlists WHERE id = ?1", [&p.id])?;
    Ok(Ok(Map::new()))
}
