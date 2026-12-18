//! Очередь воспроизведения между устройствами: `savePlayQueue` / `getPlayQueue` (Subsonic 1.12)
//! и их вариант с номером позиции (`savePlayQueueByIndex` / `getPlayQueueByIndex`, расширение
//! OpenSubsonic `indexBasedQueue`) — с ним не путается трек, стоящий в очереди дважды.
//!
//! Одна очередь на пользователя: треки по порядку, номер текущего, позиция в нём (мс), когда и
//! каким приложением сохранена. Пропавшие из библиотеки треки при чтении пропускаются.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::catalog::{self, Answer};
use super::{Failure, Params};

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";
/// Больше в очереди не держим: этого хватает на всю библиотеку владельца с запасом.
const MAX_ITEMS: usize = 20_000;

fn need_user(user: Option<i64>) -> Result<i64, Failure> {
    user.ok_or(Failure {
        code: super::code::NOT_AUTHORIZED,
        message: "Очередь есть только у пользователя",
    })
}

fn position(params: &Params) -> Result<i64, Failure> {
    match params.get("position").map(str::trim) {
        None | Some("") => Ok(0),
        Some(p) => p
            .parse::<i64>()
            .map(|p| p.max(0))
            .map_err(|_| Failure::missing("Параметр position должен быть числом")),
    }
}

/// Сохранить очередь; пустой список треков очищает её.
fn store(
    conn: &Connection,
    user: i64,
    params: &Params,
    ids: Vec<String>,
    current: Option<usize>,
) -> Answer {
    let position = match position(params) {
        Ok(p) => p,
        Err(failure) => return Ok(Err(failure)),
    };
    if ids.is_empty() {
        conn.execute("DELETE FROM play_queues WHERE user_id = ?1", [user])?;
        return Ok(Ok(Map::new()));
    }
    if ids.len() > MAX_ITEMS {
        return Ok(Err(Failure {
            code: super::code::GENERIC,
            message: "Очередь слишком длинная",
        }));
    }
    let current = current.unwrap_or(0).min(ids.len() - 1);
    let client = params
        .get("c")
        .unwrap_or("")
        .chars()
        .take(64)
        .collect::<String>();
    conn.execute(
        &format!(
            "INSERT INTO play_queues (user_id, items, current, position, changed_at, changed_by)
             VALUES (?1, ?2, ?3, ?4, {NOW}, ?5)
             ON CONFLICT (user_id) DO UPDATE SET items = excluded.items, current = excluded.current,
                 position = excluded.position, changed_at = excluded.changed_at,
                 changed_by = excluded.changed_by"
        ),
        params![
            user,
            serde_json::to_string(&ids)?,
            current as i64,
            position,
            client
        ],
    )?;
    Ok(Ok(Map::new()))
}

/// `savePlayQueue`: треки `id`, текущий — `current` (первое его вхождение), позиция в мс.
pub fn save(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let ids: Vec<String> = params.all("id").map(str::to_owned).collect();
    let current = params
        .get("current")
        .and_then(|c| ids.iter().position(|i| i == c));
    store(conn, user, params, ids, current)
}

/// `savePlayQueueByIndex`: треки `id`, текущий — по номеру `currentIndex`.
pub fn save_by_index(conn: &mut Connection, params: &Params, user: Option<i64>) -> Answer {
    let user = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let ids: Vec<String> = params.all("id").map(str::to_owned).collect();
    let current = match params.get("currentIndex").map(str::trim) {
        None | Some("") => None,
        Some(i) => match i.parse::<usize>() {
            Ok(i) if i < ids.len() => Some(i),
            _ => {
                return Ok(Err(Failure::missing(
                    "currentIndex должен быть номером трека в очереди",
                )));
            }
        },
    };
    store(conn, user, params, ids, current)
}

struct Saved {
    items: Vec<String>,
    current: usize,
    position: i64,
    changed: String,
    changed_by: String,
    username: String,
}

fn load(conn: &Connection, user: i64) -> anyhow::Result<Option<Saved>> {
    Ok(conn
        .query_row(
            "SELECT q.items, q.current, q.position, q.changed_at, q.changed_by, u.name
             FROM play_queues q JOIN users u ON u.id = q.user_id WHERE q.user_id = ?1",
            [user],
            |r| {
                Ok(Saved {
                    items: serde_json::from_str(&r.get::<_, String>(0)?).unwrap_or_default(),
                    current: r.get::<_, i64>(1)?.max(0) as usize,
                    position: r.get(2)?,
                    changed: r.get(3)?,
                    changed_by: r.get(4)?,
                    username: r.get(5)?,
                })
            },
        )
        .optional()?)
}

/// Трек после `track` в сохранённой очереди пользователя: после текущего, если играет он,
/// иначе после первого такого же. `None` — очереди нет, трека в ней нет или он последний.
pub fn next_after(conn: &Connection, user: i64, track: &str) -> anyhow::Result<Option<String>> {
    let Some(saved) = load(conn, user)? else {
        return Ok(None);
    };
    let at = if saved.items.get(saved.current).is_some_and(|t| t == track) {
        Some(saved.current)
    } else {
        saved.items.iter().position(|t| t == track)
    };
    Ok(at.and_then(|i| saved.items.get(i + 1)).cloned())
}

/// Треки очереди с повторами; пропавшие пропускаются, номер текущего пересчитывается.
fn entries(
    conn: &Connection,
    saved: &Saved,
    user: Option<i64>,
) -> anyhow::Result<(Vec<Value>, Option<usize>)> {
    let found = catalog::tracks_where(
        conn,
        "WHERE t.id IN (SELECT value FROM json_each(?1)) AND NOT t.missing",
        [serde_json::to_string(&saved.items)?],
    )?;
    let found = catalog::noted_tracks(conn, user, found)?;
    let by_id: HashMap<String, Value> = found
        .into_iter()
        .filter_map(|t| Some((t["id"].as_str()?.to_owned(), t)))
        .collect();
    let mut out = Vec::with_capacity(saved.items.len());
    let mut current = None;
    for (index, id) in saved.items.iter().enumerate() {
        if let Some(track) = by_id.get(id) {
            if index == saved.current {
                current = Some(out.len());
            }
            out.push(track.clone());
        }
    }
    Ok((out, current))
}

fn common(saved: &Saved, entries: Vec<Value>, current: Option<usize>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("username".into(), saved.username.clone().into());
    m.insert("changed".into(), saved.changed.clone().into());
    m.insert("changedBy".into(), saved.changed_by.clone().into());
    // Позиция относится к текущему треку: пропал он — играть с начала того, что встало на место.
    let position = if current.is_some() { saved.position } else { 0 };
    m.insert("position".into(), position.into());
    m.insert("entry".into(), entries.into());
    m
}

/// `getPlayQueue`: очереди нет — пустой ответ без `playQueue`.
pub fn get(conn: &Connection, _params: &Params, user: Option<i64>) -> Answer {
    let uid = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(saved) = load(conn, uid)? else {
        return Ok(Ok(Map::new()));
    };
    let (entries, current) = entries(conn, &saved, user)?;
    let current_id = current
        .or((!entries.is_empty()).then_some(0))
        .and_then(|i| entries[i]["id"].as_str().map(str::to_owned));
    let mut m = common(&saved, entries, current);
    if let Some(id) = current_id {
        m.insert("current".into(), id.into());
    }
    let mut body = Map::new();
    body.insert("playQueue".into(), Value::Object(m));
    Ok(Ok(body))
}

/// `getPlayQueueByIndex`: то же, текущий — номером `currentIndex`.
pub fn get_by_index(conn: &Connection, _params: &Params, user: Option<i64>) -> Answer {
    let uid = match need_user(user) {
        Ok(user) => user,
        Err(failure) => return Ok(Err(failure)),
    };
    let Some(saved) = load(conn, uid)? else {
        return Ok(Ok(Map::new()));
    };
    let (entries, current) = entries(conn, &saved, user)?;
    let index = current.or((!entries.is_empty()).then_some(0));
    let mut m = common(&saved, entries, current);
    if let Some(index) = index {
        m.insert("currentIndex".into(), json!(index));
    }
    let mut body = Map::new();
    body.insert("playQueueByIndex".into(), Value::Object(m));
    Ok(Ok(body))
}
