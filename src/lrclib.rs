//! Тексты песен из открытой базы LRCLIB (lrclib.net, без ключа) для треков, у которых
//! своего текста нет. Спрашиваем по исполнителю, названию, альбому и длине; ответ
//! запоминается в базе (`online_lyrics`): найденное — навсегда, ненайденное — на месяц.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::db::Db;
use crate::lyrics::{self, Lyrics};

/// Ненайденное спрашивается снова через столько, секунд.
const MISSING_FOR: i64 = 30 * 24 * 3600;
/// Сайт ждёт ответа, пока человек смотрит на экран: дольше не ждём.
const TIMEOUT: Duration = Duration::from_secs(4);
/// После сетевой ошибки LRCLIB (или трек, на котором он не успел) не спрашивается столько.
const PAUSE: Duration = Duration::from_secs(600);
/// Текст длиннее этого — не текст.
const TEXT_LIMIT: u64 = 1024 * 1024;

/// Что нужно, чтобы спросить про трек.
#[derive(Debug, Clone)]
pub struct Query {
    pub track_id: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    /// Длина в секундах: LRCLIB сверяет её с точностью до двух секунд.
    pub duration: f64,
}

pub struct Lrclib {
    url: Option<String>,
    agent: ureq::Agent,
    /// LRCLIB недоступен целиком (нет связи, перегружен): не спрашиваем до этого времени.
    paused_until: Mutex<Option<Instant>>,
    /// Треки, на которых LRCLIB не успел ответить: их не спрашиваем до этого времени.
    slow: Mutex<HashMap<String, Instant>>,
}

/// Чем кончился запрос.
enum Answer {
    /// Текст и размечен ли он по времени.
    Found(String, bool),
    /// У LRCLIB такого текста нет.
    Missing,
    /// Не успел ответить на этот трек.
    Slow,
    /// Недоступен целиком.
    Down(String),
}

/// Больше медленных треков не помним.
const MOST_SLOW: usize = 1000;

impl Lrclib {
    /// `url` — адрес LRCLIB; `None` — тексты из сети выключены.
    pub fn new(url: Option<&str>) -> Self {
        Self {
            url: url.map(|u| u.trim_end_matches('/').to_owned()),
            agent: crate::artists::agent(TIMEOUT),
            paused_until: Mutex::new(None),
            slow: Mutex::new(HashMap::new()),
        }
    }

    /// Текст трека из сети: из запомненного или новым запросом. Ошибки сети — `None`.
    pub fn lyrics(&self, db: &Db, query: &Query) -> Result<Option<Lyrics>> {
        let Some(url) = &self.url else {
            return Ok(None);
        };
        // Без исполнителя или названия LRCLIB ответил бы «не тот запрос».
        if query.artist.trim().is_empty() || query.title.trim().is_empty() {
            return Ok(None);
        }
        if let Some(known) = db.with(|c| remembered(c, &query.track_id))? {
            return Ok(known);
        }
        let now = Instant::now();
        if self
            .paused_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|until| now < until)
        {
            return Ok(None);
        }
        {
            let mut slow = self.slow.lock().unwrap_or_else(|e| e.into_inner());
            match slow.get(&query.track_id) {
                Some(until) if now < *until => return Ok(None),
                Some(_) => {
                    slow.remove(&query.track_id);
                }
                None => {}
            }
        }
        let answer = self.fetch(url, query);
        let ms = now.elapsed().as_millis() as u64;
        match answer {
            Answer::Found(text, synced) => {
                tracing::debug!(track = %query.track_id, ms, "LRCLIB нашёл текст");
                db.with(|c| remember(c, &query.track_id, Some((&text, synced))))?;
                Ok(lyrics::parse(&text, lyrics::UNKNOWN_LANG))
            }
            Answer::Missing => {
                tracing::debug!(track = %query.track_id, ms, "у LRCLIB текста нет");
                db.with(|c| remember(c, &query.track_id, None))?;
                Ok(None)
            }
            Answer::Slow => {
                tracing::info!(track = %query.track_id, "LRCLIB не успел ответить — трек отложен на 10 минут");
                let mut slow = self.slow.lock().unwrap_or_else(|e| e.into_inner());
                if slow.len() >= MOST_SLOW {
                    slow.retain(|_, until| now < *until);
                    if slow.len() >= MOST_SLOW {
                        slow.clear();
                    }
                }
                slow.insert(query.track_id.clone(), now + PAUSE);
                Ok(None)
            }
            Answer::Down(error) => {
                tracing::warn!(error, "LRCLIB недоступен — пауза 10 минут");
                *self.paused_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(now + PAUSE);
                Ok(None)
            }
        }
    }

    fn fetch(&self, url: &str, query: &Query) -> Answer {
        let mut request = self
            .agent
            .get(format!("{url}/api/get"))
            .query("artist_name", query.artist.trim())
            .query("track_name", query.title.trim());
        if !query.album.trim().is_empty() {
            request = request.query("album_name", query.album.trim());
        }
        if query.duration >= 1.0 {
            request = request.query("duration", format!("{}", query.duration.round() as i64));
        }
        let mut response = match request.call() {
            Ok(response) => response,
            Err(ureq::Error::Timeout(_)) => return Answer::Slow,
            Err(error) => return Answer::Down(error.to_string()),
        };
        match response.status().as_u16() {
            200 => {}
            // 400 — LRCLIB не понял запрос (например, странные теги): спрашивать снова незачем.
            400 | 404 => return Answer::Missing,
            status @ (429 | 500..) => return Answer::Down(format!("ответ {status}")),
            status => {
                tracing::info!(status, "LRCLIB ответил непонятно — считаем, что текста нет");
                return Answer::Missing;
            }
        }
        let body = match response
            .body_mut()
            .with_config()
            .limit(TEXT_LIMIT)
            .read_to_string()
        {
            Ok(body) => body,
            Err(ureq::Error::Timeout(_)) => return Answer::Slow,
            Err(error) => return Answer::Down(error.to_string()),
        };
        let Ok(value) = serde_json::from_str::<Value>(&body) else {
            return Answer::Down("ответ не JSON".into());
        };
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        match text("syncedLyrics") {
            Some(t) => Answer::Found(t, true),
            None => match text("plainLyrics") {
                Some(t) => Answer::Found(t, false),
                None => Answer::Missing,
            },
        }
    }
}

/// Запомненный ответ: `Some(Some(текст))`, `Some(None)` — знаем, что текста нет, `None` — не спрашивали
/// или пора спросить снова.
fn remembered(conn: &Connection, track_id: &str) -> Result<Option<Option<Lyrics>>> {
    let row: Option<(Option<String>, i64)> = conn
        .query_row(
            "SELECT text, fetched_at FROM online_lyrics WHERE track_id = ?1",
            [track_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((Some(text), _)) => Some(lyrics::parse(&text, lyrics::UNKNOWN_LANG)),
        Some((None, at)) if now() - at < MISSING_FOR => Some(None),
        _ => None,
    })
}

fn remember(conn: &Connection, track_id: &str, text: Option<(&str, bool)>) -> Result<()> {
    conn.execute(
        "INSERT INTO online_lyrics (track_id, text, synced, fetched_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (track_id) DO UPDATE SET text = ?2, synced = ?3, fetched_at = ?4",
        params![
            track_id,
            text.map(|(t, _)| t),
            text.is_some_and(|(_, s)| s),
            now()
        ],
    )?;
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
