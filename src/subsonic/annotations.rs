//! Личное: «нравится», оценки, прослушивания — отдельно у каждого пользователя.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use super::catalog::Answer;
use super::{Failure, Params};

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

/// Отметки пользователя об одной записи.
#[derive(Debug, Default)]
pub struct Note {
    pub starred: Option<String>,
    pub rating: i64,
    pub plays: i64,
    pub played: Option<String>,
}

pub type Notes = HashMap<String, Note>;

/// Все отметки пользователя одного вида (`track`, `album`, `artist`); без пользователя — пусто.
pub fn notes(conn: &Connection, user: Option<i64>, kind: &str) -> anyhow::Result<Notes> {
    let Some(user) = user else {
        return Ok(Notes::new());
    };
    let mut statement = conn.prepare(
        "SELECT item_id, starred_at, rating, play_count, played_at FROM annotations
         WHERE user_id = ?1 AND kind = ?2",
    )?;
    let rows = statement.query_map(params![user, kind], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Note {
                starred: r.get(1)?,
                rating: r.get(2)?,
                plays: r.get(3)?,
                played: r.get(4)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Дописать личные поля в запись; пустые не пишутся.
pub fn note_into(map: &mut Map<String, Value>, note: Option<&Note>) {
    let Some(note) = note else {
        return;
    };
    if let Some(starred) = &note.starred {
        map.insert("starred".into(), starred.clone().into());
    }
    if note.rating > 0 {
        map.insert("userRating".into(), note.rating.into());
    }
    if note.plays > 0 {
        map.insert("playCount".into(), note.plays.into());
    }
    if let Some(played) = &note.played {
        map.insert("played".into(), played.clone().into());
    }
}

/// Дописать личные поля в готовые записи по их `id`.
pub fn decorate(values: &mut [Value], notes: &Notes) {
    for value in values {
        let note = value["id"].as_str().and_then(|id| notes.get(id));
        if let (Some(map), Some(note)) = (value.as_object_mut(), note) {
            note_into(map, Some(note));
        }
    }
}

fn need_user(user: Option<i64>) -> Result<i64, Failure> {
    user.ok_or_else(|| Failure::missing("Нужен пользователь (у команды call — --user)"))
}

fn exists(conn: &Connection, table: &str, id: &str) -> anyhow::Result<bool> {
    Ok(conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = ?1)"),
        [id],
        |r| r.get(0),
    )?)
}

/// Что за запись под `id`: трек, иначе альбом, иначе исполнитель.
fn kind_of(conn: &Connection, id: &str) -> anyhow::Result<Option<&'static str>> {
    for (table, kind) in [
        ("tracks", "track"),
        ("albums", "album"),
        ("artists", "artist"),
    ] {
        if exists(conn, table, id)? {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

fn mark(conn: &mut Connection, params: &Params, user: Option<i64>, star: bool) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    // Сначала все идентификаторы проверяются: неизвестный — ничего не меняется.
    let mut items: Vec<(&str, &str)> = Vec::new();
    for id in params.all("id") {
        match kind_of(conn, id)? {
            Some(kind) => items.push((kind, id)),
            None => return Ok(Err(Failure::not_found("Не найдено"))),
        }
    }
    for (name, table, kind) in [
        ("albumId", "albums", "album"),
        ("artistId", "artists", "artist"),
    ] {
        for id in params.all(name) {
            if !exists(conn, table, id)? {
                return Ok(Err(Failure::not_found("Не найдено")));
            }
            items.push((kind, id));
        }
    }
    if items.is_empty() {
        return Ok(Err(Failure::missing("Нет параметра id")));
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (kind, id) in items {
        if star {
            tx.execute(
                &format!(
                    "INSERT INTO annotations (user_id, kind, item_id, starred_at) VALUES (?1, ?2, ?3, {NOW})
                     ON CONFLICT (user_id, kind, item_id) DO UPDATE SET starred_at = excluded.starred_at"
                ),
                params![user, kind, id],
            )?;
        } else {
            tx.execute(
                "UPDATE annotations SET starred_at = NULL WHERE user_id = ?1 AND kind = ?2 AND item_id = ?3",
                params![user, kind, id],
            )?;
        }
    }
    tx.commit()?;
    Ok(Ok(Map::new()))
}

pub fn star(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    mark(conn, params, user, true)
}

pub fn unstar(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    mark(conn, params, user, false)
}

pub fn set_rating(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let rating = match params.get("rating").map(|r| r.trim().parse::<i64>()) {
        Some(Ok(rating)) if (0..=5).contains(&rating) => rating,
        _ => return Ok(Err(Failure::missing("Оценка — число от 0 до 5"))),
    };
    let Some(kind) = kind_of(conn, id)? else {
        return Ok(Err(Failure::not_found("Не найдено")));
    };
    conn.execute(
        "INSERT INTO annotations (user_id, kind, item_id, rating) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (user_id, kind, item_id) DO UPDATE SET rating = excluded.rating",
        params![user, kind, id, rating],
    )?;
    Ok(Ok(Map::new()))
}

pub fn scrobble(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let ids: Vec<&str> = params.all("id").collect();
    if ids.is_empty() {
        return Ok(Err(Failure::missing("Нет параметра id")));
    }
    let mut tracks = Vec::new();
    for id in &ids {
        let found: Option<(String, String)> = conn
            .query_row(
                "SELECT album_id, artist_id FROM tracks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match found {
            Some((album, artist)) => tracks.push((id.to_string(), album, artist)),
            None => return Ok(Err(Failure::not_found("Трек не найден"))),
        }
    }
    // submission=false — «сейчас играет»: ничего не копится.
    if params
        .get("submission")
        .is_some_and(|s| s.eq_ignore_ascii_case("false"))
    {
        return Ok(Ok(Map::new()));
    }
    let times: Vec<&str> = params.all("time").collect();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (i, (track, album, artist)) in tracks.iter().enumerate() {
        let when: String = match times.get(i).and_then(|t| t.trim().parse::<i64>().ok()) {
            Some(ms) => tx.query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch')",
                [ms],
                |r| r.get(0),
            )?,
            None => tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?,
        };
        for (kind, id) in [("track", track), ("album", album), ("artist", artist)] {
            tx.execute(
                "INSERT INTO annotations (user_id, kind, item_id, play_count, played_at)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT (user_id, kind, item_id) DO UPDATE SET
                     play_count = play_count + 1,
                     played_at = CASE WHEN played_at IS NULL OR excluded.played_at > played_at
                                      THEN excluded.played_at ELSE played_at END",
                params![user, kind, id, when],
            )?;
        }
    }
    tx.commit()?;
    Ok(Ok(Map::new()))
}
