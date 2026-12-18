//! `stream` и `download`: весь файл, диапазоны, ошибки.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::Value;
use support::{flac, put};
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "пароль";

struct Server {
    dir: tempfile::TempDir,
    app: App,
    /// Байты FLAC больше 512 КБ.
    big: Vec<u8>,
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Server {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        let mut big = flac(
            &[("TITLE", "Большой"), ("ARTIST", "A"), ("ALBUM", "B")],
            None,
            60,
        );
        // Хвост из «звука» — разные байты, чтобы сдвиг на один байт был заметен.
        big.extend((0..900_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8));
        put(&music, "A/big.flac", &big);
        put(
            &music,
            "A/small.flac",
            &flac(
                &[("TITLE", "Маленький"), ("ARTIST", "A"), ("ALBUM", "B")],
                None,
                1,
            ),
        );
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, USER, PASSWORD).map(|_| ()))
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self { dir, app, big }
    }

    async fn get(&self, method: &str, query: &str, range: Option<&str>) -> Reply {
        let salt = "8899aabbccddeeff";
        // Как у сайта: у потока параметра f нет.
        let uri = format!(
            "/rest/{method}.view?u={USER}&t={}&s={salt}&v=1.16.1&c=podkassetnik&f=json&{query}",
            token(PASSWORD, salt)
        );
        let mut request = Request::get(uri);
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        let response = self
            .app
            .clone()
            .router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        Reply {
            status,
            headers,
            body,
        }
    }
}

fn header_of(reply: &Reply, name: header::HeaderName) -> Option<&str> {
    reply.headers.get(name).map(|v| v.to_str().unwrap())
}

fn error_code(reply: &Reply) -> u64 {
    assert_eq!(reply.status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(value["subsonic-response"]["status"], "failed");
    value["subsonic-response"]["error"]["code"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn whole_file_and_ranges() {
    let server = Server::new();
    let id = own_id("track", "A/big.flac");
    let size = server.big.len();
    assert!(size > 524_288);
    let query = format!("id={id}");

    let whole = server.get("stream", &query, None).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body, server.big, "байт в байт");
    assert_eq!(header_of(&whole, header::CONTENT_TYPE), Some("audio/flac"));
    assert_eq!(
        header_of(&whole, header::CONTENT_LENGTH),
        Some(size.to_string().as_str())
    );
    assert_eq!(header_of(&whole, header::ACCEPT_RANGES), Some("bytes"));
    assert!(header_of(&whole, header::CONTENT_RANGE).is_none());

    // Подгрузка следующего трека, как у сайта.
    let preload = server.get("stream", &query, Some("bytes=0-524287")).await;
    assert_eq!(preload.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(preload.body, server.big[..524_288]);
    assert_eq!(header_of(&preload, header::CONTENT_LENGTH), Some("524288"));
    assert_eq!(
        header_of(&preload, header::CONTENT_RANGE),
        Some(format!("bytes 0-524287/{size}").as_str())
    );

    let middle = server
        .get("stream", &query, Some("bytes=600000-600099"))
        .await;
    assert_eq!(middle.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(middle.body, server.big[600_000..600_100]);

    let rest = server.get("stream", &query, Some("bytes=700000-")).await;
    assert_eq!(rest.body, server.big[700_000..]);
    assert_eq!(
        header_of(&rest, header::CONTENT_RANGE),
        Some(format!("bytes 700000-{}/{size}", size - 1).as_str())
    );

    let tail = server.get("stream", &query, Some("bytes=-500")).await;
    assert_eq!(tail.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(tail.body, server.big[size - 500..]);

    let probe = server.get("stream", &query, Some("bytes=0-1")).await;
    assert_eq!(probe.body, server.big[..2], "проба Safari");

    let beyond = server
        .get("stream", &query, Some(&format!("bytes={size}-")))
        .await;
    assert_eq!(beyond.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        header_of(&beyond, header::CONTENT_RANGE),
        Some(format!("bytes */{size}").as_str())
    );

    for odd in ["bytes=0-1,5-6", "bytes=abc", "pages=1"] {
        let reply = server.get("stream", &query, Some(odd)).await;
        assert_eq!(reply.status, StatusCode::OK, "{odd}");
        assert_eq!(reply.body.len(), size, "{odd}");
    }

    // Здесь «звук» — случайные байты: «экономия» не может его сжать и отдаёт оригинал;
    // download — всегда оригинал. Настоящее сжатие — в tests/transcode.rs.
    let economy = server
        .get(
            "stream",
            &format!("{query}&format=mp3&maxBitRate=320"),
            None,
        )
        .await;
    assert_eq!(
        header_of(&economy, header::CONTENT_TYPE),
        Some("audio/flac")
    );
    assert_eq!(economy.body, server.big);
    assert_eq!(server.get("download", &query, None).await.body, server.big);
}

#[tokio::test]
async fn errors_are_subsonic_codes() {
    let server = Server::new();
    assert_eq!(error_code(&server.get("stream", "", None).await), 10);
    assert_eq!(error_code(&server.get("stream", "id=nope", None).await), 70);

    // Файл удалили, а сканирования ещё не было.
    std::fs::remove_file(server.dir.path().join("music/A/small.flac")).unwrap();
    let id = own_id("track", "A/small.flac");
    assert_eq!(
        error_code(&server.get("stream", &format!("id={id}"), None).await),
        70
    );

    // После сканирования трек пропавший — тоже 70.
    library::scan(&server.app.db, &server.app.library).unwrap();
    assert_eq!(
        error_code(&server.get("stream", &format!("id={id}"), None).await),
        70
    );

    // Без входа поток не отдаётся.
    let response = server
        .app
        .clone()
        .router()
        .oneshot(
            Request::get(format!(
                "/rest/stream.view?u={USER}&t=00&s=11&id={id}&f=json"
            ))
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["subsonic-response"]["error"]["code"], 40);
}
