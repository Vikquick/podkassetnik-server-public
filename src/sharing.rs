//! Ссылки «Поделиться»: ключи звука, состав ссылки и открытые без входа адреса `/share/…`.
//! Формат страницы повторяет Navidrome: по нему сайт строит гостевой вид, а его nginx — разметку для yt-dlp.
//! Когда сервер сам отдаёт сайт, переход в гостевой вид и разметку он добавляет сам.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;

use crate::app::App;
use crate::covers::Source;
use crate::subsonic::{catalog, stream};

/// Условие «ссылка жива» на таблицу `shares` под именем `s`.
pub const ALIVE: &str = "s.expires_ms > CAST(strftime('%s', 'now') AS INTEGER) * 1000 + CAST(substr(strftime('%f', 'now'), 4) AS INTEGER)";

// ---------- ключи ----------

fn b64url(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

/// Ключ звука и обложки: `заголовок.данные.0`, в данных — ссылка, трек и срок (секунды).
/// Подписи нет: сервер каждый раз сверяет ссылку и трек с базой (design, решение 2).
pub fn token(share: &str, track: &str, expires_ms: i64) -> String {
    let head = b64url(br#"{"alg":"none","typ":"share"}"#);
    let body = json!({ "s": share, "t": track, "exp": expires_ms / 1000 }).to_string();
    format!("{head}.{}.0", b64url(body.as_bytes()))
}

/// (ссылка, трек) из ключа; `None` — не ключ.
pub fn parse_token(token: &str) -> Option<(String, String)> {
    let mut parts = token.split('.');
    let (_, body) = (parts.next()?, parts.next()?);
    let value: serde_json::Value = serde_json::from_slice(&b64url_decode(body)?).ok()?;
    Some((
        value["s"].as_str()?.to_owned(),
        value["t"].as_str()?.to_owned(),
    ))
}

// ---------- база ----------

pub struct Shared {
    pub id: String,
    pub description: String,
    pub expires_ms: i64,
}

pub struct SharedTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    pub suffix: String,
}

/// Живая ссылка.
pub fn alive(conn: &Connection, id: &str) -> anyhow::Result<Option<Shared>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT s.id, s.description, s.expires_ms FROM shares s WHERE s.id = ?1 AND {ALIVE}"
            ),
            [id],
            |r| {
                Ok(Shared {
                    id: r.get(0)?,
                    description: r.get(1)?,
                    expires_ms: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Треки ссылки по порядку: у альбома — по дискам и номерам; пропавшие не показываются.
pub fn tracks(conn: &Connection, share: &str) -> anyhow::Result<Vec<SharedTrack>> {
    let mut statement = conn.prepare(
        "SELECT t.id, t.title, t.artist, t.album, t.duration, t.suffix
         FROM share_items i
         JOIN tracks t ON (i.kind = 'track' AND t.id = i.item_id)
                       OR (i.kind = 'album' AND t.album_id = i.item_id)
         WHERE i.share_id = ?1 AND NOT t.missing
         ORDER BY i.position, COALESCE(t.disc_no, 1), t.track_no IS NULL, t.track_no, t.path",
    )?;
    let rows = statement.query_map([share], |r| {
        Ok(SharedTrack {
            id: r.get(0)?,
            title: r.get(1)?,
            artist: r.get(2)?,
            album: r.get(3)?,
            duration: r.get(4)?,
            suffix: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Путь и формат трека, если ссылка жива и трек в неё входит.
pub fn track_of(
    conn: &Connection,
    share: &str,
    track: &str,
) -> anyhow::Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT t.path, t.suffix FROM shares s
                 JOIN share_items i ON i.share_id = s.id
                 JOIN tracks t ON (i.kind = 'track' AND t.id = i.item_id)
                               OR (i.kind = 'album' AND t.album_id = i.item_id)
                 WHERE s.id = ?1 AND t.id = ?2 AND NOT t.missing AND {ALIVE}
                 LIMIT 1"
            ),
            [share, track],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

// ---------- адреса без входа ----------

/// Откуда пришёл запрос: так строятся адреса в ответе (nginx сайта ставит `X-Forwarded-*`).
pub fn origin(headers: &HeaderMap) -> String {
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    // Заголовки присылает кто угодно: в адрес пускаем только то, что бывает в имени хоста,
    // иначе чужой `Host` вставил бы разметку в страницу и ленту.
    let proto = match first("x-forwarded-proto").as_deref() {
        Some("https") => "https",
        _ => "http",
    };
    let host = first("x-forwarded-host")
        .or_else(|| first("host"))
        .filter(|h| {
            h.len() <= 255
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        })
        .unwrap_or_else(|| "localhost".into());
    format!("{proto}://{host}")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Ключ сессии, в котором сайт ищет страницу ссылки (`music-web/src/app/guest.ts`).
const HANDED: &str = "podkassetnik.shared";

/// Браузер (не бот мессенджера) уносит страницу в сайт и уходит в гостевой вид.
fn redirect_script() -> String {
    format!(
        "<script>if(!/bot|facebookexternalhit/i.test(navigator.userAgent)){{try{{sessionStorage.setItem(\"{HANDED}\",document.documentElement.outerHTML)}}catch(e){{}}location.replace(\"/#/shared/\"+location.pathname.split(\"/\").pop())}}</script>"
    )
}

/// Адрес звука для программ: имя в конце — короткий номер записи вместо ключа на сто знаков.
fn sound(origin: &str, share: &Shared, track: &SharedTrack, name: &str) -> String {
    format!(
        "{origin}/share/s/{}/{name}",
        token(&share.id, &track.id, share.expires_ms)
    )
}

/// Название ссылки для разметки и ленты.
fn heading(share: &Shared, tracks: &[SharedTrack]) -> String {
    let first = &tracks[0];
    [&share.description, &first.album, &first.title]
        .into_iter()
        .find(|t| !t.is_empty())
        .cloned()
        .unwrap_or_default()
}

/// JSON-LD для программ, которые качают звук (yt-dlp): как `music-web/deploy/share.js`.
pub fn markup(share: &Shared, tracks: &[SharedTrack], origin: &str) -> String {
    let mut data = json!({ "@context": "https://schema.org", "@type": "AudioObject" });
    if let [only] = tracks {
        data["name"] = json!(only.title);
        data["contentUrl"] = json!(sound(origin, share, only, &share.id));
        if !only.artist.is_empty() {
            let group = json!({ "@type": "MusicGroup", "name": only.artist });
            data["author"] = group.clone();
            data["byArtist"] = group;
        }
        if only.duration > 0.0 {
            data["duration"] = json!(format!("PT{}S", only.duration.round() as i64));
        }
    } else {
        data["name"] = json!(heading(share, tracks));
        data["contentUrl"] = json!(format!("{origin}/share/{}/feed", share.id));
    }
    data["thumbnailUrl"] = json!(format!(
        "{origin}/share/img/{}?size=600",
        token(&share.id, &tracks[0].id, share.expires_ms)
    ));
    format!(
        "<script type=\"application/ld+json\">{}</script>",
        data.to_string().replace('<', "\\u003c")
    )
}

/// Текст для XML: без управляющих знаков, которых в XML быть не может.
fn xml(text: &str) -> String {
    let clean: String = text
        .chars()
        .filter(|&c| !matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}'))
        .collect();
    escape(&clean)
}

/// Треки ссылки лентой RSS: как `music-web/deploy/share.js`.
pub fn feed(share: &Shared, tracks: &[SharedTrack], origin: &str) -> String {
    let title = xml(&heading(share, tracks));
    let items: String = tracks
        .iter()
        .enumerate()
        .map(|(place, track)| {
            let name = format!("{}-{}", share.id, place + 1);
            let label = if track.artist.is_empty() {
                track.title.clone()
            } else {
                format!("{} — {}", track.artist, track.title)
            };
            format!(
                "<item><title>{}</title><guid isPermaLink=\"false\">{name}</guid>\
                 <enclosure url=\"{}\" type=\"{}\" length=\"0\"/>\
                 <itunes:duration>{}</itunes:duration></item>",
                xml(&label),
                xml(&sound(origin, share, track, &name)),
                catalog::content_type(&track.suffix),
                track.duration.round() as i64,
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <rss version=\"2.0\" xmlns:itunes=\"http://www.itunes.com/dtds/podcast-1.0.dtd\"><channel>\
         <title>{title}</title><link>{origin}/share/{id}</link><description>{title}</description>\
         {items}</channel></rss>\n",
        id = share.id,
    )
}

/// Страница ссылки: Open Graph для мессенджеров и `__SHARE_INFO__` для сайта.
/// `site` — сервер сам отдаёт сайт: тогда в странице ещё разметка и переход в гостевой вид.
pub fn page(share: &Shared, tracks: &[SharedTrack], origin: &str, site: bool) -> String {
    let info = json!({
        "id": share.id,
        "description": share.description,
        "downloadable": false,
        "tracks": tracks.iter().map(|t| json!({
            "id": token(&share.id, &t.id, share.expires_ms),
            "title": t.title,
            "artist": t.artist,
            "album": t.album,
            "duration": t.duration.round() as i64,
        })).collect::<Vec<_>>(),
    });
    // Строка JSON внутри строки JSON, как у Navidrome; «<» — чтобы название не закрыло скрипт.
    let quoted = serde_json::to_string(&info.to_string())
        .expect("строка")
        .replace('<', "\\u003c");
    let first = &tracks[0];
    let title = if share.description.is_empty() {
        format!("{} — {}", first.artist, first.title)
    } else {
        share.description.clone()
    };
    let summary = if tracks.len() == 1 {
        format!("{} — {}", first.artist, first.title)
    } else {
        format!("{}, треков: {}", first.album, tracks.len())
    };
    let image = format!(
        "{origin}/share/img/{}?size=300",
        token(&share.id, &first.id, share.expires_ms)
    );
    let list: String = tracks
        .iter()
        .map(|t| format!("<li>{} — {}</li>", escape(&t.artist), escape(&t.title)))
        .collect();
    format!(
        "<!doctype html>\n<html lang=\"ru\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Подкассетник</title>\
         <meta property=\"og:site_name\" content=\"Подкассетник\">\
         <meta property=\"og:type\" content=\"music.song\">\
         <meta property=\"og:title\" content=\"{t}\">\
         <meta property=\"og:description\" content=\"{d}\">\
         <meta property=\"og:image\" content=\"{i}\">\
         <meta name=\"twitter:card\" content=\"summary\">\
         <script>window.__SHARE_INFO__ = {quoted}</script>{extra}\
         </head><body><h1>{t}</h1><ol>{list}</ol></body></html>\n",
        extra = if site {
            format!("{}{}", markup(share, tracks, origin), redirect_script())
        } else {
            String::new()
        },
        t = escape(&title),
        d = escape(&summary),
        i = escape(&image),
    )
}

/// `GET /share/<id>`: страница; каждое открытие считается.
pub async fn share_page(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let shown_id = id.clone();
    let found = app
        .db
        .run(move |c| {
            let Some((share, tracks)) = with_tracks(c, &id)? else {
                return Ok(None);
            };
            c.execute(
                "UPDATE shares SET visit_count = visit_count + 1,
                     last_visited_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                [&share.id],
            )?;
            Ok(Some((share, tracks)))
        })
        .await;
    match found {
        Ok(Some((share, tracks))) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            page(&share, &tracks, &origin(&headers), app.site.is_some()),
        )
            .into_response(),
        Ok(None) => gone(&app, &shown_id),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "ссылка: страница");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Живая ссылка с её треками; ссылка без треков — как закрытая.
fn with_tracks(c: &Connection, id: &str) -> anyhow::Result<Option<(Shared, Vec<SharedTrack>)>> {
    let Some(share) = alive(c, id)? else {
        return Ok(None);
    };
    let tracks = tracks(c, &share.id)?;
    Ok((!tracks.is_empty()).then_some((share, tracks)))
}

/// Ссылки нет: с сайтом — в гостевой вид, там скажут, что её закрыли; без сайта — 404.
fn gone(app: &App, id: &str) -> Response {
    let plain = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric());
    if app.site.is_none() || !plain {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("/#/shared/{id}")),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response()
}

/// `GET /share/<id>/feed`: треки ссылки лентой RSS; посещением не считается.
pub async fn share_feed(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match app.db.run(move |c| with_tracks(c, &id)).await {
        Ok(Some((share, tracks))) => (
            [
                (header::CONTENT_TYPE, "application/rss+xml; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            feed(&share, &tracks, &origin(&headers)),
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "ссылка: лента");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /share/s/<ключ>[/<имя>]`: звук трека, как `stream`.
pub async fn share_stream(
    State(app): State<App>,
    Path(params): Path<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Response {
    let Some((share, track)) = params.first().and_then(|(_, t)| parse_token(t)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let found = app.db.run(move |c| track_of(c, &share, &track)).await;
    match found {
        Ok(Some((rel, suffix))) => {
            let path = app.library.music_dir.join(rel);
            if !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
                return StatusCode::NOT_FOUND.into_response();
            }
            let mut response =
                stream::serve_file(&path, catalog::content_type(&suffix), &headers).await;
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "ссылка: звук");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
pub struct ImageQuery {
    size: Option<String>,
}

/// `GET /share/img/<ключ>?size=N`: обложка трека (или его альбома).
pub async fn share_image(
    State(app): State<App>,
    Path(token): Path<String>,
    Query(query): Query<ImageQuery>,
) -> Response {
    let Some((share, track)) = parse_token(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let check = track.clone();
    match app.db.run(move |c| track_of(c, &share, &check)).await {
        Ok(Some(_)) => {}
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "ссылка: обложка");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let size = query
        .size
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|s| *s > 0);
    crate::subsonic::picture(&app, Source::Track(track), size, "public, max-age=300").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_lets_only_host_names_through() {
        let headers = |pairs: &[(&str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.parse().unwrap(),
                );
            }
            h
        };
        assert_eq!(
            origin(&headers(&[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "music.example.test")
            ])),
            "https://music.example.test"
        );
        assert_eq!(
            origin(&headers(&[("host", "192.0.2.5:4534")])),
            "http://192.0.2.5:4534"
        );
        assert_eq!(
            origin(&headers(&[("host", "x\"><script>")])),
            "http://localhost"
        );
        assert_eq!(
            origin(&headers(&[
                ("x-forwarded-proto", "javascript"),
                ("host", "a.b")
            ])),
            "http://a.b"
        );
    }

    #[test]
    fn base64url_round_trip() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", "кассета".as_bytes()] {
            assert_eq!(b64url_decode(&b64url(data)).unwrap(), data);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert!(b64url_decode("a").is_none());
        assert!(b64url_decode("a*b").is_none());
    }

    #[test]
    fn token_names_share_track_and_expiry() {
        let t = token("Share1", "Track1", 1_800_000_000_123);
        assert_eq!(t.split('.').count(), 3);
        assert!(
            t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "{t}"
        );
        assert_eq!(parse_token(&t), Some(("Share1".into(), "Track1".into())));
        let body: serde_json::Value =
            serde_json::from_slice(&b64url_decode(t.split('.').nth(1).unwrap()).unwrap()).unwrap();
        assert_eq!(body["exp"], 1_800_000_000);
        assert_eq!(parse_token("ping"), None);
        assert_eq!(parse_token("a.b.c"), None);
    }
}
