//! Одна коробка: сервер сам отдаёт сайт, сжимает текст, а у ссылок — переход, разметка и лента.

mod support;

use std::path::Path;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::Value;
use support::{flac, put};
use tower::ServiceExt;

const OWNER: &str = "vik";
const PASSWORD: &str = "пароль";
const INDEX: &str = "<!doctype html><title>Подкассетник</title><div id=app></div>";

struct Server {
    _dir: tempfile::TempDir,
    app: App,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }
    fn header(&self, name: header::HeaderName) -> &str {
        self.headers
            .get(&name)
            .map(|v| v.to_str().unwrap())
            .unwrap_or("")
    }
}

/// Сборка сайта, как у `npm run build`: страница, файлы с меткой, манифест.
fn site(root: &Path) {
    std::fs::create_dir_all(root.join("assets")).unwrap();
    std::fs::write(root.join("index.html"), INDEX).unwrap();
    let script = "export const x = 1;\n".repeat(200);
    std::fs::write(root.join("assets/index-abc123.js"), script).unwrap();
    std::fs::write(
        root.join("manifest.webmanifest"),
        r#"{"name":"Подкассетник"}"#,
    )
    .unwrap();
}

impl Server {
    fn new(with_site: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        for no in 1..=6 {
            let title = format!("Трек номер {no} с длинным названием для объёма ответа");
            let no = no.to_string();
            put(
                &music,
                &format!("A/{no:0>2}.flac"),
                &flac(
                    &[
                        ("TITLE", title.as_str()),
                        ("ARTIST", "Исполнитель"),
                        ("ALBUM", "Альбом"),
                        ("TRACKNUMBER", no.as_str()),
                    ],
                    None,
                    3,
                ),
            );
        }
        let site_dir = dir.path().join("site");
        site(&site_dir);
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            site_dir: with_site.then_some(site_dir),
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, OWNER, PASSWORD).map(|_| ()))
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self { _dir: dir, app }
    }

    async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Request::get(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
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

    fn rest(method: &str, query: &str) -> String {
        let salt = "0123456789abcdef";
        format!(
            "/rest/{method}.view?u={OWNER}&t={}&s={salt}&v=1.16.1&c=test&f=json&{query}",
            token(PASSWORD, salt)
        )
    }

    async fn call(&self, method: &str, query: &str) -> Value {
        let reply = self.get(&Self::rest(method, query), &[]).await;
        assert_eq!(reply.status, StatusCode::OK, "{method}");
        let value: Value = serde_json::from_slice(&reply.body).unwrap();
        value["subsonic-response"].clone()
    }

    async fn share(&self, id: &str) -> String {
        let answer = self.call("createShare", &format!("id={id}")).await;
        assert_eq!(answer["status"], "ok", "{answer}");
        answer["shares"]["share"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn album(&self) -> String {
        let song = self
            .call("getSong", &format!("id={}", own_id("track", "A/01.flac")))
            .await;
        song["song"]["albumId"].as_str().unwrap().to_owned()
    }
}

/// Содержимое единственного `<script type="application/ld+json">`.
fn json_ld(html: &str) -> Value {
    let open = "<script type=\"application/ld+json\">";
    assert_eq!(html.matches(open).count(), 1, "{html}");
    let start = html.find(open).unwrap() + open.len();
    let end = start + html[start..].find("</script>").unwrap();
    serde_json::from_str(&html[start..end]).unwrap()
}

const FORWARDED: [(&str, &str); 3] = [
    ("host", "podkassetnik-server:4534"),
    ("x-forwarded-host", "music.example.ru"),
    ("x-forwarded-proto", "https"),
];

#[tokio::test]
async fn site_files_fallback_and_cache() {
    let server = Server::new(true);
    for path in ["/", "/library", "/albums/x", "/share/a/b/c"] {
        let reply = server.get(path, &[]).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}");
        assert_eq!(reply.text(), INDEX, "{path}");
        assert_eq!(reply.header(header::CACHE_CONTROL), "no-cache", "{path}");
        assert!(reply.header(header::CONTENT_TYPE).starts_with("text/html"));
    }

    let script = server.get("/assets/index-abc123.js", &[]).await;
    assert_eq!(script.status, StatusCode::OK);
    assert_eq!(
        script.header(header::CACHE_CONTROL),
        "public, max-age=31536000, immutable"
    );
    assert!(
        script.header(header::CONTENT_TYPE).contains("javascript"),
        "{}",
        script.header(header::CONTENT_TYPE)
    );

    // Файл прежней сборки: 404, а не страница.
    let old = server.get("/assets/index-old.js", &[]).await;
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    assert_ne!(old.text(), INDEX);

    let manifest = server.get("/manifest.webmanifest", &[]).await;
    assert_eq!(
        manifest.header(header::CONTENT_TYPE),
        "application/manifest+json"
    );
    assert_eq!(manifest.header(header::CACHE_CONTROL), "no-cache");

    // Выйти из папки сайта нельзя.
    let escape = server.get("/../data/podkassetnik.db", &[]).await;
    assert!(
        escape.status == StatusCode::NOT_FOUND || escape.text() == INDEX,
        "{}",
        escape.status
    );
    // Свои адреса сервера на месте.
    assert_eq!(server.get("/health", &[]).await.text(), "ok");
    assert_eq!(server.call("ping", "").await["status"], "ok");
}

#[tokio::test]
async fn without_site_unknown_is_404() {
    let server = Server::new(false);
    assert_eq!(server.get("/", &[]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        server.get("/library", &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn site_without_index_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("site")).unwrap();
    let config = Config {
        data_dir: dir.path().join("data"),
        site_dir: Some(dir.path().join("site")),
        ..Config::default()
    };
    let error = App::open(&config).err().expect("должна быть ошибка");
    assert!(format!("{error:#}").contains("index.html"), "{error:#}");
}

#[tokio::test]
async fn text_is_gzipped_sound_is_not() {
    let server = Server::new(true);
    let gzip = [("accept-encoding", "gzip")];

    let script = server.get("/assets/index-abc123.js", &gzip).await;
    assert_eq!(script.header(header::CONTENT_ENCODING), "gzip");
    assert!(script.body.len() < 1000, "{}", script.body.len());

    let list = server
        .get(&Server::rest("search3", "query=&songCount=50"), &gzip)
        .await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.header(header::CONTENT_ENCODING), "gzip");
    // Без gzip у клиента — как есть.
    let plain = server
        .get(&Server::rest("search3", "query=&songCount=50"), &[])
        .await;
    assert_eq!(plain.header(header::CONTENT_ENCODING), "");
    assert!(plain.body.len() > 1024, "{}", plain.body.len());
    let _: Value = serde_json::from_slice(&plain.body).unwrap();

    let track = own_id("track", "A/01.flac");
    let sound = server
        .get(&Server::rest("stream", &format!("id={track}")), &gzip)
        .await;
    assert_eq!(sound.status, StatusCode::OK);
    assert_eq!(sound.header(header::CONTENT_ENCODING), "");
    assert_eq!(sound.header(header::CONTENT_TYPE), "audio/flac");

    // Маленький ответ сжимать незачем.
    let ping = server.get(&Server::rest("ping", ""), &gzip).await;
    assert_eq!(ping.header(header::CONTENT_ENCODING), "");
}

#[tokio::test]
async fn track_share_with_site_has_markup_and_redirect() {
    let server = Server::new(true);
    let id = server.share(&own_id("track", "A/03.flac")).await;
    let page = server.get(&format!("/share/{id}"), &FORWARDED).await;
    assert_eq!(page.status, StatusCode::OK);
    let html = page.text();

    // Переход в гостевой вид — в <head>, после сведений о ссылке, как ставил nginx.
    let script = html
        .find("sessionStorage.setItem(\"podkassetnik.shared\"")
        .unwrap();
    assert!(html.find("__SHARE_INFO__").unwrap() < script);
    assert!(script < html.find("</head>").unwrap());
    assert!(html.contains("location.replace(\"/#/shared/\""));
    assert!(html.contains("/bot|facebookexternalhit/i"));

    let data = json_ld(&html);
    assert_eq!(data["@type"], "AudioObject");
    assert_eq!(
        data["name"],
        "Трек номер 3 с длинным названием для объёма ответа"
    );
    assert_eq!(data["author"]["name"], "Исполнитель");
    assert_eq!(data["byArtist"]["@type"], "MusicGroup");
    assert_eq!(data["duration"], "PT3S");
    let url = data["contentUrl"].as_str().unwrap();
    let prefix = "https://music.example.ru/share/s/";
    assert!(url.starts_with(prefix), "{url}");
    assert!(url.ends_with(&format!("/{id}")), "{url}");
    let thumb = data["thumbnailUrl"].as_str().unwrap();
    assert!(
        thumb.starts_with("https://music.example.ru/share/img/") && thumb.ends_with("?size=600"),
        "{thumb}"
    );

    // Адрес из разметки играет.
    let path = &url["https://music.example.ru".len()..];
    let sound = server.get(path, &[]).await;
    assert_eq!(sound.status, StatusCode::OK);
    assert_eq!(sound.header(header::CONTENT_TYPE), "audio/flac");

    // Удалили — переход в гостевой вид, сайт скажет, что ссылки нет.
    server.call("deleteShare", &format!("id={id}")).await;
    let gone = server.get(&format!("/share/{id}"), &[]).await;
    assert_eq!(gone.status, StatusCode::FOUND);
    assert_eq!(gone.header(header::LOCATION), format!("/#/shared/{id}"));
    let unknown = server.get("/share/nope", &[]).await;
    assert_eq!(unknown.header(header::LOCATION), "/#/shared/nope");
    assert_eq!(
        server.get(&format!("/share/{id}/feed"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn album_share_points_to_feed() {
    let server = Server::new(true);
    let id = server.share(&server.album().await).await;
    let html = server.get(&format!("/share/{id}"), &FORWARDED).await.text();
    let data = json_ld(&html);
    assert_eq!(data["name"], "Альбом");
    assert_eq!(
        data["contentUrl"],
        format!("https://music.example.ru/share/{id}/feed")
    );
    assert!(data.get("duration").is_none());

    let feed = server.get(&format!("/share/{id}/feed"), &FORWARDED).await;
    assert_eq!(feed.status, StatusCode::OK);
    assert_eq!(
        feed.header(header::CONTENT_TYPE),
        "application/rss+xml; charset=utf-8"
    );
    let xml = feed.text();
    assert!(xml.starts_with("<?xml"));
    assert_eq!(xml.matches("<item>").count(), 6);
    let first = xml.find("Трек номер 1 ").unwrap();
    let last = xml.find("Трек номер 6 ").unwrap();
    assert!(first < last, "в порядке альбома");
    assert!(xml.contains("<title>Исполнитель — Трек номер 1 с длинным"));
    assert!(xml.contains(&format!("/{id}-6\" type=\"audio/flac\"")));
    assert!(xml.contains("<itunes:duration>3</itunes:duration>"));
    assert!(xml.contains(&format!("<link>https://music.example.ru/share/{id}</link>")));
    // Каждый адрес ленты играет.
    let start = xml.find("enclosure url=\"").unwrap() + 15;
    let url = &xml[start..start + xml[start..].find('"').unwrap()];
    let sound = server
        .get(&url["https://music.example.ru".len()..], &[])
        .await;
    assert_eq!(sound.status, StatusCode::OK);

    // Лента посещением не считается: одно открытие страницы выше.
    let list = server.call("getShares", "").await;
    assert_eq!(list["shares"]["share"][0]["visitCount"], 1);
}

#[tokio::test]
async fn without_site_page_stays_as_navidrome() {
    let server = Server::new(false);
    let id = server.share(&own_id("track", "A/01.flac")).await;
    let html = server.get(&format!("/share/{id}"), &[]).await.text();
    assert!(!html.contains("application/ld+json"));
    assert!(!html.contains("sessionStorage"));
    assert_eq!(html.matches("</script>").count(), 1);
    // Лента есть и без сайта; закрытая ссылка — 404, а не переход.
    assert_eq!(
        server.get(&format!("/share/{id}/feed"), &[]).await.status,
        StatusCode::OK
    );
    assert_eq!(
        server.get("/share/nope", &[]).await.status,
        StatusCode::NOT_FOUND
    );
}
