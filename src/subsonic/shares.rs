//! Методы ссылок «Поделиться»: `createShare`, `getShares`, `updateShare`, `deleteShare`.
//! Адреса без входа (`/share/…`) — в `sharing.rs`.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use axum::response::Response;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::annotations;
use super::catalog::{self, Answer};
use super::{Failure, Params, failed, ok};
use crate::app::App;
use crate::library::random_id;
use crate::sharing;
use crate::users::User;

const YEAR_MS: i64 = 365 * 24 * 3600 * 1000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Срок из параметра `expires`: миллисекунды больше нуля, иначе `None`.
fn expires(params: &Params) -> Option<i64> {
    params
        .get("expires")
        .and_then(|e| e.trim().parse::<i64>().ok())
        .filter(|e| *e > 0)
}

pub async fn handle(
    app: &App,
    user: Option<&User>,
    name: &str,
    params: Params,
    headers: &HeaderMap,
) -> Response {
    let origin = sharing::origin(headers);
    let user = user.map(|u| u.id);
    let method: fn(&mut Connection, &Params, Option<i64>, &str) -> Answer = match name {
        "createShare" => create,
        "getShares" => list,
        "updateShare" => update,
        _ => delete,
    };
    let answer = app.db.run(move |c| method(c, &params, user, &origin)).await;
    match answer {
        Ok(Ok(body)) => ok(body),
        Ok(Err(failure)) => failed(&failure),
        Err(error) => {
            tracing::error!(method = name, error = %format!("{error:#}"), "метод не выполнился");
            failed(&Failure::internal())
        }
    }
}

fn need_user(user: Option<i64>) -> Result<i64, Failure> {
    user.ok_or_else(|| Failure::missing("Нужен пользователь (у команды call — --user)"))
}

fn shares_body(list: Vec<Value>) -> Answer {
    let mut body = Map::new();
    body.insert("shares".into(), json!({ "share": list }));
    Ok(Ok(body))
}

/// Ссылка в виде Subsonic: поля и записи (альбом с `isDir` или треки).
fn share_value(
    conn: &Connection,
    id: &str,
    user: Option<i64>,
    origin: &str,
) -> anyhow::Result<Value> {
    let mut share = conn.query_row(
        "SELECT s.id, s.description, u.name, s.created_at,
                strftime('%Y-%m-%dT%H:%M:%fZ', s.expires_ms / 1000.0, 'unixepoch'),
                s.last_visited_at, s.visit_count
         FROM shares s JOIN users u ON u.id = s.owner_id WHERE s.id = ?1",
        [id],
        |r| {
            let mut m = Map::new();
            m.insert("id".into(), r.get::<_, String>(0)?.into());
            m.insert(
                "url".into(),
                format!("{origin}/share/{}", r.get::<_, String>(0)?).into(),
            );
            m.insert("description".into(), r.get::<_, String>(1)?.into());
            m.insert("username".into(), r.get::<_, String>(2)?.into());
            m.insert("created".into(), r.get::<_, String>(3)?.into());
            m.insert("expires".into(), r.get::<_, String>(4)?.into());
            if let Some(visited) = r.get::<_, Option<String>>(5)? {
                m.insert("lastVisited".into(), visited.into());
            }
            m.insert("visitCount".into(), r.get::<_, i64>(6)?.into());
            Ok(m)
        },
    )?;

    let mut items = conn
        .prepare("SELECT kind, item_id FROM share_items WHERE share_id = ?1 ORDER BY position")?;
    let items: Vec<(String, String)> = items
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut entries = Vec::new();
    for (kind, item) in items {
        if kind == "album" {
            let notes = annotations::notes(conn, user, "album")?;
            for album in catalog::albums_where(conn, "AND a.id = ?1", [&item])? {
                let mut value = catalog::album_value(&album, &notes);
                let name = value["name"].clone();
                value["isDir"] = true.into();
                value["title"] = name.clone();
                value["album"] = name;
                entries.push(value);
            }
        } else {
            let found = catalog::tracks_where(conn, "WHERE t.id = ?1 AND NOT t.missing", [&item])?;
            entries.extend(catalog::noted_tracks(conn, user, found)?);
        }
    }
    share.insert("entry".into(), entries.into());
    Ok(Value::Object(share))
}

/// `createShare`: `id` альбома — ссылка на альбом, иначе `id` треков (повторяется).
fn create(conn: &mut Connection, params: &Params, user: Option<i64>, origin: &str) -> Answer {
    let owner = match need_user(user) {
        Ok(owner) => owner,
        Err(failure) => return Ok(Err(failure)),
    };
    let ids: Vec<&str> = params.all("id").filter(|id| !id.is_empty()).collect();
    if ids.is_empty() {
        return Ok(Err(Failure::missing("Нет параметра id")));
    }
    let album = if ids.len() == 1 {
        conn.query_row(
            "SELECT id FROM albums WHERE id = ?1 AND NOT missing",
            [ids[0]],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    } else {
        None
    };
    let items: Vec<(&str, String)> = match album {
        Some(album) => vec![("album", album)],
        None => {
            let mut tracks = Vec::new();
            for id in &ids {
                let known: Option<String> = conn
                    .query_row(
                        "SELECT id FROM tracks WHERE id = ?1 AND NOT missing",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?;
                match known {
                    Some(id) => tracks.push(("track", id)),
                    None => return Ok(Err(Failure::not_found("Трек или альбом не найден"))),
                }
            }
            tracks
        }
    };

    let id = random_id();
    let expires_ms = expires(params).unwrap_or_else(|| now_ms() + YEAR_MS);
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO shares (id, owner_id, description, expires_ms) VALUES (?1, ?2, ?3, ?4)",
        params![
            id,
            owner,
            params.get("description").unwrap_or(""),
            expires_ms
        ],
    )?;
    for (position, (kind, item)) in items.iter().enumerate() {
        tx.execute(
            "INSERT INTO share_items (share_id, position, kind, item_id) VALUES (?1, ?2, ?3, ?4)",
            params![id, position as i64, kind, item],
        )?;
    }
    tx.commit()?;
    shares_body(vec![share_value(conn, &id, user, origin)?])
}

/// `getShares`: свои ссылки, новые сверху, вместе с истёкшими.
fn list(conn: &mut Connection, _: &Params, user: Option<i64>, origin: &str) -> Answer {
    let owner = match need_user(user) {
        Ok(owner) => owner,
        Err(failure) => return Ok(Err(failure)),
    };
    let mut statement = conn.prepare(
        "SELECT id FROM shares WHERE owner_id = ?1 ORDER BY created_at DESC, rowid DESC",
    )?;
    let ids: Vec<String> = statement
        .query_map([owner], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let list = ids
        .iter()
        .map(|id| share_value(conn, id, user, origin))
        .collect::<anyhow::Result<Vec<_>>>()?;
    shares_body(list)
}

/// Своя ссылка по `id`: код 10 без `id`, 70 — нет такой, 50 — чужая.
fn own(
    conn: &Connection,
    params: &Params,
    user: Option<i64>,
) -> anyhow::Result<Result<String, Failure>> {
    let owner = match need_user(user) {
        Ok(owner) => owner,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(id) = params.get("id").filter(|id| !id.is_empty()) else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let found: Option<i64> = conn
        .query_row("SELECT owner_id FROM shares WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(match found {
        None => Err(Failure::not_found("Ссылка не найдена")),
        Some(o) if o != owner => Err(Failure::not_authorized()),
        Some(_) => Ok(id.to_owned()),
    })
}

/// `updateShare`: описание и срок; что не передано — не меняется.
fn update(conn: &mut Connection, params: &Params, user: Option<i64>, _: &str) -> Answer {
    let id = match own(conn, params, user)? {
        Ok(id) => id,
        Err(failure) => return Ok(Err(failure)),
    };
    if let Some(description) = params.get("description") {
        conn.execute(
            "UPDATE shares SET description = ?2 WHERE id = ?1",
            params![id, description],
        )?;
    }
    if let Some(expires_ms) = expires(params) {
        conn.execute(
            "UPDATE shares SET expires_ms = ?2 WHERE id = ?1",
            params![id, expires_ms],
        )?;
    }
    Ok(Ok(Map::new()))
}

/// `deleteShare`: ссылка закрывается сразу — страница, звук и обложка дают 404.
fn delete(conn: &mut Connection, params: &Params, user: Option<i64>, _: &str) -> Answer {
    let id = match own(conn, params, user)? {
        Ok(id) => id,
        Err(failure) => return Ok(Err(failure)),
    };
    conn.execute("DELETE FROM shares WHERE id = ?1", [id])?;
    Ok(Ok(Map::new()))
}
