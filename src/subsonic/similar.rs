//! Похожие: `getArtistInfo2`, `getSimilarSongs`, `getSimilarSongs2`, `getSonicSimilarTracks`.
//! Похожих исполнителей даёт AudioMuse (если настроен), иначе Deezer; похожие треки — их треки
//! из библиотеки. «По звучанию» — только AudioMuse.

use std::collections::{HashMap, HashSet};

use axum::response::Response;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Map, Value, json};

use super::catalog::{self, Answer};
use super::{Failure, Params, annotations, failed, not_implemented, ok};
use crate::app::App;
use crate::artists::same_name;
use crate::users::User;

const SONIC: &str = "sonicSimilarity";
/// Своё расширение: поиск по описанию словами (`getSonicTextSearch`), только с AudioMuse.
const SONIC_TEXT: &str = "sonicTextSearch";
const MAX: usize = 500;

/// `getOpenSubsonicExtensions`: тексты по треку и параметры в теле POST всегда,
/// `sonicSimilarity` — если настроен AudioMuse.
pub fn extensions(app: &App) -> Response {
    let mut list = vec![
        json!({ "name": "songLyrics", "versions": [1] }),
        json!({ "name": "formPost", "versions": [1] }),
        json!({ "name": "indexBasedQueue", "versions": [1] }),
    ];
    if app.audiomuse.is_some() {
        list.push(json!({ "name": SONIC, "versions": [1] }));
        list.push(json!({ "name": SONIC_TEXT, "versions": [1] }));
    }
    let list = Value::Array(list);
    let mut body = Map::new();
    body.insert("openSubsonicExtensions".into(), list);
    ok(body)
}

fn count(params: &Params, default: usize) -> usize {
    params
        .get("count")
        .and_then(|c| c.trim().parse::<usize>().ok())
        .filter(|c| *c > 0)
        .unwrap_or(default)
        .min(MAX)
}

pub async fn handle(app: &App, user: Option<&User>, name: &str, params: Params) -> Response {
    if matches!(name, "getSonicSimilarTracks" | "getSonicTextSearch") && app.audiomuse.is_none() {
        return not_implemented();
    }
    let app2 = app.clone();
    let user = user.map(|u| u.id);
    let method = name.to_owned();
    let answer = tokio::task::spawn_blocking(move || -> Answer {
        match method.as_str() {
            "getArtistInfo2" => artist_info(&app2, &params, user),
            "getSimilarSongs" => similar_songs(&app2, &params, user),
            "getSimilarSongs2" => similar_songs2(&app2, &params, user),
            "getSonicTextSearch" => text_search(&app2, &params, user),
            _ => sonic(&app2, &params, user),
        }
    })
    .await;
    match answer {
        Ok(Ok(Ok(body))) => ok(body),
        Ok(Ok(Err(failure))) => failed(&failure),
        Ok(Err(error)) => {
            tracing::error!(method = name, error = %format!("{error:#}"), "метод не выполнился");
            failed(&Failure::internal())
        }
        Err(error) => {
            tracing::error!(method = name, %error, "метод упал");
            failed(&Failure::internal())
        }
    }
}

/// Имя живого исполнителя.
fn artist_name(conn: &Connection, id: &str) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT name FROM artists WHERE id = ?1 AND NOT missing",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Похожие исполнители из библиотеки (идентификаторы по порядку похожести), не больше `limit`.
fn similar_artists(app: &App, artist_id: &str, limit: usize) -> anyhow::Result<Vec<String>> {
    let Some(name) = app.db.with(|c| artist_name(c, artist_id))? else {
        return Ok(Vec::new());
    };
    let library: Vec<(String, String)> = app.db.with(|c| {
        let mut statement = c.prepare(
            "SELECT ar.id, ar.name FROM artists ar
             WHERE NOT ar.missing AND EXISTS (SELECT 1 FROM tracks t WHERE t.artist_id = ar.id AND NOT t.missing)",
        )?;
        let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;
    let by_name: HashMap<String, String> = library
        .into_iter()
        .map(|(id, name)| (name.trim().to_lowercase(), id))
        .collect();
    let pick = |names: Vec<String>| -> Vec<String> {
        let mut seen = HashSet::new();
        names
            .iter()
            .filter(|n| !same_name(n, &name))
            .filter_map(|n| by_name.get(&n.trim().to_lowercase()).cloned())
            .filter(|id| id != artist_id && seen.insert(id.clone()))
            .take(limit)
            .collect()
    };

    if let Some(audiomuse) = &app.audiomuse {
        match audiomuse.similar_artists(&name, limit.max(20) * 3) {
            Ok(names) => {
                let found = pick(names);
                if !found.is_empty() {
                    return Ok(found);
                }
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "AudioMuse: похожие исполнители")
            }
        }
    }
    let info = app.artists.info(artist_id)?;
    let direct = info.map(|i| pick(i.similar)).unwrap_or_default();
    if !direct.is_empty() {
        return Ok(direct);
    }
    // У Deezer бывают пустые списки (так у «Касты»): тогда те, у кого этот исполнитель в похожих,
    // ближние — выше.
    let known: HashSet<&String> = by_name.values().collect();
    let lists: Vec<(String, String)> = app.db.with(|c| {
        let mut statement = c.prepare("SELECT artist_id, similar FROM artist_info WHERE found")?;
        let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;
    let mut reverse: Vec<(usize, String)> = lists
        .into_iter()
        .filter(|(id, _)| id != artist_id && known.contains(id))
        .filter_map(|(id, similar)| {
            let names: Vec<String> = serde_json::from_str(&similar).ok()?;
            let place = names.iter().position(|n| same_name(n, &name))?;
            Some((place, id))
        })
        .collect();
    reverse.sort();
    Ok(reverse.into_iter().map(|(_, id)| id).take(limit).collect())
}

/// `getArtistInfo2`: похожие исполнители из библиотеки.
fn artist_info(app: &App, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    if app.db.with(|c| artist_name(c, id))?.is_none() {
        return Ok(Err(Failure::not_found("Исполнитель не найден")));
    }
    let ids = similar_artists(app, id, count(params, 20))?;
    let mut info = Map::new();
    if !ids.is_empty() {
        let values = app.db.with(|c| {
            let notes = annotations::notes(c, user, "artist")?;
            let marks = vec!["?"; ids.len()].join(",");
            let rows = catalog::artists_where(
                c,
                "LEFT JOIN",
                &format!("AND ar.id IN ({marks})"),
                params_from_iter(ids.iter()),
            )?;
            let mut by_id: HashMap<String, Value> = rows
                .iter()
                .map(|a| (a.id.clone(), catalog::artist_value(a, &notes)))
                .collect();
            Ok(ids
                .iter()
                .filter_map(|i| by_id.remove(i))
                .collect::<Vec<_>>())
        })?;
        info.insert("similarArtist".into(), values.into());
    }
    let mut body = Map::new();
    body.insert("artistInfo2".into(), Value::Object(info));
    Ok(Ok(body))
}

/// Живые треки по списку идентификаторов, в том же порядке, с личными полями.
fn tracks_by_ids(
    conn: &Connection,
    ids: &[String],
    user: Option<i64>,
) -> anyhow::Result<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; ids.len()].join(",");
    let found = catalog::tracks_where(
        conn,
        &format!("WHERE t.id IN ({marks}) AND NOT t.missing"),
        params_from_iter(ids.iter()),
    )?;
    let found = catalog::noted_tracks(conn, user, found)?;
    let mut by_id: HashMap<String, Value> = found
        .into_iter()
        .filter_map(|t| Some((t["id"].as_str()?.to_owned(), t)))
        .collect();
    Ok(ids.iter().filter_map(|i| by_id.remove(i)).collect())
}

/// Случайные треки похожих исполнителей и до пятой части — самого исполнителя, без `skip`.
fn by_artists(
    app: &App,
    artist_id: &str,
    skip: Option<&str>,
    count: usize,
    user: Option<i64>,
) -> anyhow::Result<Vec<Value>> {
    let similar = similar_artists(app, artist_id, 50)?;
    if similar.is_empty() {
        return Ok(Vec::new());
    }
    app.db.with(|c| {
        let skip = skip.unwrap_or("");
        let own_limit = (count / 5) as i64;
        let mut own: Vec<String> = {
            let mut statement = c.prepare(
                "SELECT id FROM tracks WHERE artist_id = ?1 AND id != ?2 AND NOT missing
                 ORDER BY random() LIMIT ?3",
            )?;
            let rows =
                statement.query_map(rusqlite::params![artist_id, skip, own_limit], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let marks = vec!["?"; similar.len()].join(",");
        let mut args: Vec<String> = similar.clone();
        args.push(skip.to_owned());
        args.push((count - own.len()).to_string());
        let mut statement = c.prepare(&format!(
            "SELECT id FROM tracks WHERE artist_id IN ({marks}) AND id != ? AND NOT missing
             ORDER BY random() LIMIT CAST(? AS INTEGER)"
        ))?;
        let others: Vec<String> = statement
            .query_map(params_from_iter(args.iter()), |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        // Свои треки вперемешку с чужими: по одному после каждых четырёх.
        let mut ids = Vec::with_capacity(others.len() + own.len());
        for (i, id) in others.into_iter().enumerate() {
            if i % 4 == 3
                && let Some(mine) = own.pop()
            {
                ids.push(mine);
            }
            ids.push(id);
        }
        ids.append(&mut own);
        tracks_by_ids(c, &ids, user)
    })
}

fn songs(key: &str, list: Vec<Value>) -> Answer {
    let mut body = Map::new();
    body.insert(key.into(), json!({ "song": list }));
    Ok(Ok(body))
}

/// Трек: его исполнитель; `None` — нет такого живого трека.
fn track_artist(conn: &Connection, id: &str) -> anyhow::Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT artist_id FROM tracks WHERE id = ?1 AND NOT missing",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// `getSimilarSongs`: AudioMuse по звучанию, если настроен; иначе по похожим исполнителям.
fn similar_songs(app: &App, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    match like_track(app, id, count(params, 50), user)? {
        Some(tracks) => songs("similarSongs", tracks),
        None => Ok(Err(Failure::not_found("Трек не найден"))),
    }
}

/// Похожие на трек; `None` — такого трека нет.
fn like_track(
    app: &App,
    id: &str,
    count: usize,
    user: Option<i64>,
) -> anyhow::Result<Option<Vec<Value>>> {
    let Some(artist) = app.db.with(|c| track_artist(c, id))? else {
        return Ok(None);
    };
    if let Some(audiomuse) = &app.audiomuse {
        match audiomuse.similar_tracks(id, count) {
            Ok(found) => {
                let ids: Vec<String> = found
                    .into_iter()
                    .map(|(i, _)| i)
                    .filter(|i| i != id)
                    .collect();
                let tracks = app.db.with(|c| tracks_by_ids(c, &ids, user))?;
                if !tracks.is_empty() {
                    return Ok(Some(tracks));
                }
            }
            Err(error) => tracing::warn!(error = %format!("{error:#}"), "AudioMuse: похожие треки"),
        }
    }
    Ok(Some(by_artists(app, &artist, Some(id), count, user)?))
}

/// `getSimilarSongs2`: треки похожих на исполнителя. Как и Navidrome, понимает и трек:
/// так спрашивает Amperfy.
fn similar_songs2(app: &App, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let count = count(params, 50);
    if app.db.with(|c| artist_name(c, id))?.is_some() {
        return songs("similarSongs2", by_artists(app, id, None, count, user)?);
    }
    match like_track(app, id, count, user)? {
        Some(tracks) => songs("similarSongs2", tracks),
        None => Ok(Err(Failure::not_found("Исполнитель или трек не найден"))),
    }
}

/// `getSonicTextSearch`: треки по описанию словами («sad acoustic guitar»), только AudioMuse.
/// Ответ — как у `getSonicSimilarTracks`. Модель понимает английский.
fn text_search(app: &App, params: &Params, user: Option<i64>) -> Answer {
    let Some(query) = params.get("query").map(str::trim).filter(|q| !q.is_empty()) else {
        return Ok(Err(Failure::missing("Нет параметра query")));
    };
    let Some(audiomuse) = &app.audiomuse else {
        return Ok(Err(Failure::internal()));
    };
    let found = match audiomuse.text_search(query, count(params, 50)) {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "AudioMuse: поиск по описанию");
            return Ok(Err(Failure {
                code: super::code::GENERIC,
                message: "AudioMuse не ответил",
            }));
        }
    };
    Ok(Ok(sonic_matches(app, found, None, user)?))
}

/// Ответ `sonicMatch`: треки библиотеки в порядке AudioMuse, без `skip` и неизвестных.
fn sonic_matches(
    app: &App,
    found: Vec<(String, f64)>,
    skip: Option<&str>,
    user: Option<i64>,
) -> anyhow::Result<Map<String, Value>> {
    let similarity: HashMap<String, f64> = found.iter().cloned().collect();
    let ids: Vec<String> = found
        .into_iter()
        .map(|(i, _)| i)
        .filter(|i| Some(i.as_str()) != skip)
        .collect();
    let tracks = app.db.with(|c| tracks_by_ids(c, &ids, user))?;
    let matches: Vec<Value> = tracks
        .into_iter()
        .map(|t| {
            let s = t["id"]
                .as_str()
                .and_then(|i| similarity.get(i))
                .copied()
                .unwrap_or(0.0);
            json!({ "entry": t, "similarity": s })
        })
        .collect();
    let mut body = Map::new();
    body.insert("sonicMatch".into(), matches.into());
    Ok(body)
}

/// `getSonicSimilarTracks`: только AudioMuse; его сбой — ошибка, чтобы сайт считал сбои.
fn sonic(app: &App, params: &Params, user: Option<i64>) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let Some(audiomuse) = &app.audiomuse else {
        return Ok(Err(Failure::internal()));
    };
    if app.db.with(|c| track_artist(c, id))?.is_none() {
        return Ok(Err(Failure::not_found("Трек не найден")));
    }
    let found = match audiomuse.similar_tracks(id, count(params, 50)) {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "AudioMuse: по звучанию");
            return Ok(Err(Failure {
                code: super::code::GENERIC,
                message: "AudioMuse не ответил",
            }));
        }
    };
    Ok(Ok(sonic_matches(app, found, Some(id), user)?))
}
