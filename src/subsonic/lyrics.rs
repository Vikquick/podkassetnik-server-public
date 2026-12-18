//! Тексты песен: `getLyricsBySongId` (OpenSubsonic) и `getLyrics` (Subsonic).

use axum::response::Response;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use super::{Failure, Params, failed, ok};
use crate::app::App;
use crate::artists::same_name;
use crate::lrclib::Query;
use crate::lyrics::{self, Lyrics};

pub async fn handle(app: &App, name: &str, params: Params) -> Response {
    let app2 = app.clone();
    let by_id = name == "getLyricsBySongId";
    let answer = tokio::task::spawn_blocking(move || {
        if by_id {
            by_song(&app2, &params)
        } else {
            by_name(&app2, &params)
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

type Answer = super::catalog::Answer;

/// Живой трек: путь и что нужно, чтобы спросить его текст в сети.
struct Track {
    rel: String,
    query: Query,
}

const TRACK_COLUMNS: &str = "id, path, artist, title, album, duration";

fn track_row(r: &rusqlite::Row) -> rusqlite::Result<Track> {
    Ok(Track {
        rel: r.get(1)?,
        query: Query {
            track_id: r.get(0)?,
            artist: r.get(2)?,
            title: r.get(3)?,
            album: r.get(4)?,
            duration: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
        },
    })
}

fn track(conn: &Connection, id: &str) -> anyhow::Result<Option<Track>> {
    Ok(conn
        .query_row(
            &format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE id = ?1 AND NOT missing"),
            [id],
            track_row,
        )
        .optional()?)
}

/// Свои тексты трека, а без них — текст из LRCLIB.
fn texts(app: &App, track: &Track) -> anyhow::Result<Vec<Lyrics>> {
    let own = lyrics::read(&app.library.music_dir.join(&track.rel))?;
    if !own.is_empty() {
        return Ok(own);
    }
    Ok(app
        .lrclib
        .lyrics(&app.db, &track.query)?
        .into_iter()
        .collect())
}

fn structured(lyrics: &Lyrics, artist: &str, title: &str) -> Value {
    let lines: Vec<Value> = lyrics
        .lines
        .iter()
        .map(|l| match l.start {
            Some(start) => json!({ "start": start, "value": l.value }),
            None => json!({ "value": l.value }),
        })
        .collect();
    let mut m = Map::new();
    m.insert(
        "displayArtist".into(),
        lyrics.artist.as_deref().unwrap_or(artist).into(),
    );
    m.insert(
        "displayTitle".into(),
        lyrics.title.as_deref().unwrap_or(title).into(),
    );
    m.insert("lang".into(), lyrics.lang.clone().into());
    m.insert("synced".into(), lyrics.synced.into());
    if lyrics.offset != 0 {
        m.insert("offset".into(), lyrics.offset.into());
    }
    m.insert("line".into(), lines.into());
    Value::Object(m)
}

/// `getLyricsBySongId`: все тексты трека.
fn by_song(app: &App, params: &Params) -> Answer {
    let Some(id) = params.get("id") else {
        return Ok(Err(Failure::missing("Нет параметра id")));
    };
    let Some(track) = app.db.with(|c| track(c, id))? else {
        return Ok(Err(Failure::not_found("Трек не найден")));
    };
    let found = texts(app, &track)?;
    let list: Vec<Value> = found
        .iter()
        .map(|l| structured(l, &track.query.artist, &track.query.title))
        .collect();
    let mut body = Map::new();
    // Текстов нет — пустой `lyricsList`, без пустого списка (так отвечает Navidrome).
    let lyrics_list = if list.is_empty() {
        json!({})
    } else {
        json!({ "structuredLyrics": list })
    };
    body.insert("lyricsList".into(), lyrics_list);
    Ok(Ok(body))
}

/// `getLyrics`: простой текст первого подходящего трека с текстом.
fn by_name(app: &App, params: &Params) -> Answer {
    let artist = params.get("artist").unwrap_or("").trim().to_owned();
    let title = params.get("title").unwrap_or("").trim().to_owned();
    let mut lyrics = Map::new();
    if !title.is_empty() {
        // Регистр кириллицы SQLite не сравнивает: кандидаты отбираются здесь.
        let candidates: Vec<Track> = app.db.with(|c| {
            let mut statement = c.prepare(&format!(
                "SELECT {TRACK_COLUMNS} FROM tracks WHERE NOT missing ORDER BY path"
            ))?;
            let rows = statement.query_map([], track_row)?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        let matching: Vec<Track> = candidates
            .into_iter()
            .filter(|t| {
                same_name(&t.query.title, &title)
                    && (artist.is_empty() || same_name(&t.query.artist, &artist))
            })
            .collect();
        // Сначала свои тексты всех подходящих треков, затем LRCLIB по первому из них.
        let mut found = None;
        for track in &matching {
            if let Some(first) = lyrics::read(&app.library.music_dir.join(&track.rel))?
                .into_iter()
                .next()
            {
                found = Some((track, first));
                break;
            }
        }
        if found.is_none()
            && let Some(track) = matching.first()
            && let Some(online) = app.lrclib.lyrics(&app.db, &track.query)?
        {
            found = Some((track, online));
        }
        if let Some((track, first)) = found {
            lyrics.insert("artist".into(), track.query.artist.clone().into());
            lyrics.insert("title".into(), track.query.title.clone().into());
            lyrics.insert("value".into(), first.plain().into());
        }
    }
    if lyrics.is_empty() {
        lyrics.insert("artist".into(), artist.into());
        lyrics.insert("title".into(), title.into());
    }
    let mut body = Map::new();
    body.insert("lyrics".into(), Value::Object(lyrics));
    Ok(Ok(body))
}
