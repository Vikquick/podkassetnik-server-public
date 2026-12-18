//! Тексты песен: файлы рядом, поля FLAC, кадры MP3, оба метода.

mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use lofty::TextEncoding;
use lofty::config::WriteOptions;
use lofty::id3::v2::{
    BinaryFrame, Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame,
    TimestampFormat, UnsynchronizedTextFrame,
};
use lofty::tag::TagExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::{Value, json};
use support::{flac, put, write_mp3};
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "пароль";

struct Server {
    _dir: tempfile::TempDir,
    app: App,
    /// Сколько раз спросили поддельный LRCLIB.
    lrclib_calls: Arc<AtomicUsize>,
}

/// Поддельный LRCLIB: знает текст одного трека, про остальные отвечает 404.
async fn fake_lrclib(
    State(calls): State<Arc<AtomicUsize>>,
    Query(q): Query<HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    calls.fetch_add(1, Ordering::SeqCst);
    let known = q.get("track_name").map(String::as_str) == Some("Из сети")
        && q.get("artist_name").map(String::as_str) == Some("Каста")
        && q.get("album_name").map(String::as_str) == Some("Тексты")
        && q.get("duration").map(String::as_str) == Some("3");
    if known {
        axum::Json(json!({
            "instrumental": false,
            "plainLyrics": "Строка из сети",
            "syncedLyrics": "[00:01.00]Строка из сети
        [00:02.50]Вторая из сети"
        }))
        .into_response()
    } else {
        (StatusCode::NOT_FOUND, "{}").into_response()
    }
}

fn tags<'a>(title: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut all = vec![("TITLE", title), ("ARTIST", "Каста"), ("ALBUM", "Тексты")];
    all.extend_from_slice(extra);
    all
}

/// MP3 с кадрами USLT (английский) и SYLT (русский, миллисекунды).
fn mp3_with_frames(path: &std::path::Path) {
    write_mp3(path, &[(lofty::tag::ItemKey::TrackTitle, "Эмпэтри")], 40);
    let mut tag = Id3v2Tag::new();
    tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"eng",
        String::new(),
        "Plain words\nSecond line".to_owned(),
    )));
    let sylt = SynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"rus",
        TimestampFormat::MS,
        SyncTextContentType::Lyrics,
        None,
        vec![(1500, "Раз".to_owned()), (3000, "Два".to_owned())],
    );
    let data = sylt.as_bytes(WriteOptions::default()).unwrap();
    tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("SYLT".into()),
        data,
    )));
    tag.insert(Frame::Text(lofty::id3::v2::TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        "Эмпэтри".to_owned(),
    )));
    tag.insert(Frame::Text(lofty::id3::v2::TextInformationFrame::new(
        FrameId::Valid("TPE1".into()),
        TextEncoding::UTF8,
        "Каста".to_owned(),
    )));
    tag.save_to_path(path, WriteOptions::default()).unwrap();
}

impl Server {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        let lrc_tag = "[ar:Каста]\n[00:05.00]Из тега\n[00:09.00]Со временем";
        let files: Vec<(&str, Vec<(&str, &str)>)> = vec![
            (
                "A/01.flac",
                tags("Простой", &[("LYRICS", "Первая строка\nВторая")]),
            ),
            ("A/02.flac", tags("Автор", &[("LYRICIST", "Не текст")])),
            ("A/03.flac", tags("Рядом", &[])),
            (
                "A/04.flac",
                tags("Синхронный", &[("UNSYNCED LYRICS", lrc_tag)]),
            ),
            (
                "A/05.flac",
                tags("Два", &[("LYRICS", "Слова"), ("UNSYNCEDLYRICS", "Слова")]),
            ),
            ("A/07.flac", tags("Из сети", &[])),
        ];
        for (rel, tags) in &files {
            put(&music, rel, &flac(tags, None, 3));
        }
        // Файл рядом в Windows-1251, со сдвигом и двумя метками у припева.
        let lrc = "[offset:+200]\r\n[00:12.50]Первая\r\n[00:30.00][01:10.00]Припев\r\n";
        let cp1251: Vec<u8> = lrc
            .chars()
            .map(|c| match c {
                'А'..='я' => (c as u32 - 0x410 + 0xC0) as u8,
                _ => c as u8,
            })
            .collect();
        put(&music, "A/03.LRC", &cp1251);
        mp3_with_frames(&music.join("A/06.mp3"));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let lrclib_url = format!("http://{}", listener.local_addr().unwrap());
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let lrclib_calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/api/get", get(fake_lrclib))
            .with_state(lrclib_calls.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            lrclib_url,
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, USER, PASSWORD).map(|_| ()))
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self {
            _dir: dir,
            app,
            lrclib_calls,
        }
    }

    async fn call(&self, method: &str, query: &str) -> Value {
        let salt = "a1b2c3d4e5f60708";
        let uri = format!(
            "/rest/{method}.view?u={USER}&t={}&s={salt}&v=1.16.1&c=test&f=json&{query}",
            token(PASSWORD, salt)
        );
        let response = self
            .app
            .clone()
            .router()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&body).unwrap()["subsonic-response"].clone()
    }

    async fn lyrics(&self, rel: &str) -> Vec<Value> {
        let answer = self
            .call("getLyricsBySongId", &format!("id={}", own_id("track", rel)))
            .await;
        assert_eq!(answer["status"], "ok", "{answer}");
        // Текстов нет — поля нет совсем (как у Navidrome).
        answer["lyricsList"]["structuredLyrics"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

fn lines(lyrics: &Value) -> Vec<(Option<u64>, String)> {
    lyrics["line"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["start"].as_u64(), l["value"].as_str().unwrap().to_owned()))
        .collect()
}

#[tokio::test]
async fn lyrics_from_tags_sidecar_and_mp3_frames() {
    let server = Server::new();

    let plain = server.lyrics("A/01.flac").await;
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0]["synced"], false);
    assert_eq!(plain[0]["lang"], "xxx");
    assert_eq!(plain[0]["displayArtist"], "Каста");
    assert_eq!(plain[0]["displayTitle"], "Простой");
    assert!(plain[0].get("offset").is_none());
    assert_eq!(
        lines(&plain[0]),
        [(None, "Первая строка".into()), (None, "Вторая".into())]
    );

    assert_eq!(
        server.lyrics("A/02.flac").await,
        Vec::<Value>::new(),
        "автор слов — не текст"
    );

    let sidecar = server.lyrics("A/03.flac").await;
    assert_eq!(sidecar.len(), 1);
    assert_eq!(sidecar[0]["synced"], true);
    assert_eq!(sidecar[0]["offset"], 200);
    assert_eq!(
        lines(&sidecar[0]),
        [
            (Some(12_500), "Первая".into()),
            (Some(30_000), "Припев".into()),
            (Some(70_000), "Припев".into()),
        ]
    );

    let synced = server.lyrics("A/04.flac").await;
    assert_eq!(synced[0]["synced"], true);
    assert_eq!(
        lines(&synced[0]),
        [
            (Some(5_000), "Из тега".into()),
            (Some(9_000), "Со временем".into())
        ]
    );

    assert_eq!(
        server.lyrics("A/05.flac").await.len(),
        1,
        "одинаковые не повторяются"
    );

    let mp3 = server.lyrics("A/06.mp3").await;
    assert_eq!(mp3.len(), 2, "{mp3:?}");
    let sylt = mp3.iter().find(|l| l["synced"] == true).unwrap();
    assert_eq!(sylt["lang"], "rus");
    assert_eq!(
        lines(sylt),
        [(Some(1500), "Раз".into()), (Some(3000), "Два".into())]
    );
    let uslt = mp3.iter().find(|l| l["synced"] == false).unwrap();
    assert_eq!(uslt["lang"], "eng");
    assert_eq!(lines(uslt)[1], (None, "Second line".into()));

    let unknown = server.call("getLyricsBySongId", "id=nope").await;
    assert_eq!(unknown["error"]["code"], 70);
}

#[tokio::test]
async fn lyrics_by_artist_and_title() {
    let server = Server::new();
    let found = server
        .call("getLyrics", "artist=%D0%BA%D0%B0%D1%81%D1%82%D0%B0&title=%D0%BF%D1%80%D0%BE%D1%81%D1%82%D0%BE%D0%B9")
        .await;
    assert_eq!(
        found["lyrics"],
        json!({ "artist": "Каста", "title": "Простой", "value": "Первая строка\nВторая" })
    );
    let missing = server.call("getLyrics", "artist=x&title=y").await;
    assert_eq!(missing["lyrics"], json!({ "artist": "x", "title": "y" }));

    let extensions = server.call("getOpenSubsonicExtensions", "").await;
    assert_eq!(
        extensions["openSubsonicExtensions"],
        json!([
            { "name": "songLyrics", "versions": [1] },
            { "name": "formPost", "versions": [1] },
            { "name": "indexBasedQueue", "versions": [1] },
        ])
    );
}

#[tokio::test]
async fn lyrics_from_lrclib_when_the_file_has_none() {
    let server = Server::new();
    let online = server.lyrics("A/07.flac").await;
    assert_eq!(online.len(), 1, "{online:?}");
    assert_eq!(online[0]["synced"], true);
    assert_eq!(
        lines(&online[0]),
        [
            (Some(1_000), "Строка из сети".into()),
            (Some(2_500), "Вторая из сети".into())
        ]
    );
    assert_eq!(server.lrclib_calls.load(Ordering::SeqCst), 1);
    // Ответ запомнен: второй раз в сеть не ходим, «нет текста» тоже запоминается.
    server.lyrics("A/07.flac").await;
    assert!(server.lyrics("A/02.flac").await.is_empty());
    server.lyrics("A/02.flac").await;
    assert_eq!(server.lrclib_calls.load(Ordering::SeqCst), 2);
    // Свой текст главнее: за ним в сеть не ходим.
    server.lyrics("A/01.flac").await;
    assert_eq!(server.lrclib_calls.load(Ordering::SeqCst), 2);

    let by_name = server
        .call(
            "getLyrics",
            "artist=%D0%9A%D0%B0%D1%81%D1%82%D0%B0&title=%D0%98%D0%B7%20%D1%81%D0%B5%D1%82%D0%B8",
        )
        .await;
    assert_eq!(
        by_name["lyrics"]["value"],
        "Строка из сети
Вторая из сети"
    );
}
