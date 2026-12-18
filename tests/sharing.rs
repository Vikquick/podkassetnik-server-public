//! Ссылки «Поделиться»: методы владельца и адреса `/share/…` без входа.

mod support;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, sharing, users};
use serde_json::Value;
use support::{PICTURE, flac, put};
use tower::ServiceExt;

const OWNER: &str = "vik";
const OTHER: &str = "gost";
const PASSWORD: &str = "пароль";
const DANGER: &str = "Опасный </script><b> трек";

struct Server {
    dir: tempfile::TempDir,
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
}

fn tags<'a>(title: &'a str, album: &'a str, no: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("TITLE", title),
        ("ARTIST", "Исполнитель"),
        ("ALBUM", album),
        ("TRACKNUMBER", no),
    ]
}

impl Server {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        put(
            &music,
            "A/01.flac",
            &flac(&tags("Второй", "Альбом", "2"), None, 3),
        );
        put(
            &music,
            "A/02.flac",
            &flac(&tags("Первый", "Альбом", "1"), None, 3),
        );
        put(
            &music,
            "B/x.flac",
            &flac(&tags(DANGER, "Другой", "1"), Some(PICTURE), 3),
        );
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| {
                users::create(c, &key, OWNER, PASSWORD)?;
                users::create(c, &key, OTHER, PASSWORD).map(|_| ())
            })
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self { dir, app }
    }

    fn track(rel: &str) -> String {
        own_id("track", rel)
    }

    fn file(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join("music").join(rel)).unwrap()
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.app.clone().router().oneshot(request).await.unwrap();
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

    async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Request::get(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    /// Метод Subsonic от имени `user`; ответ — `subsonic-response`.
    async fn call(&self, user: &str, method: &str, query: &str) -> Value {
        let salt = "0123456789abcdef";
        let uri = format!(
            "/rest/{method}.view?u={user}&t={}&s={salt}&v=1.16.1&c=test&f=json&{query}",
            token(PASSWORD, salt)
        );
        let reply = self.get(&uri, &[("host", "127.0.0.1:4534")]).await;
        assert_eq!(reply.status, StatusCode::OK, "{method}");
        let value: Value = serde_json::from_slice(&reply.body).unwrap();
        value["subsonic-response"].clone()
    }

    async fn album_id(&self) -> String {
        let song = self
            .call(
                OWNER,
                "getSong",
                &format!("id={}", Self::track("A/01.flac")),
            )
            .await;
        song["song"]["albumId"].as_str().unwrap().to_owned()
    }

    /// Создаёт ссылку и возвращает её запись из ответа.
    async fn share(&self, query: &str) -> Value {
        let answer = self.call(OWNER, "createShare", query).await;
        assert_eq!(answer["status"], "ok", "{answer}");
        answer["shares"]["share"][0].clone()
    }
}

/// То же, что делает сайт: регулярное выражение `/__SHARE_INFO__ = ("(?:[^"\\]|\\.)*")/` и два разбора JSON.
fn share_info(html: &str) -> Value {
    let start = html
        .find("__SHARE_INFO__ = \"")
        .expect("нет __SHARE_INFO__")
        + 17;
    let bytes = html.as_bytes();
    let mut end = start + 1;
    while bytes[end] != b'"' {
        end += if bytes[end] == b'\\' { 2 } else { 1 };
    }
    let inner: String = serde_json::from_str(&html[start..=end]).unwrap();
    serde_json::from_str(&inner).unwrap()
}

/// Значение `content` у мета-тега `property`.
fn meta<'a>(html: &'a str, property: &str) -> &'a str {
    let at = html
        .find(&format!("property=\"{property}\" content=\""))
        .unwrap_or_else(|| panic!("нет {property}"));
    let rest = &html[at + property.len() + 21..];
    &rest[..rest.find('"').unwrap()]
}

#[tokio::test]
async fn album_share_page_sound_and_visits() {
    let server = Server::new();
    let album = server.album_id().await;
    let week = 7 * 24 * 3600 * 1000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let share = server
        .share(&format!(
            "id={album}&description=%D0%94%D0%BB%D1%8F%20%D0%B4%D1%80%D1%83%D0%B3%D0%B0&expires={}",
            now + week
        ))
        .await;
    let id = share["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 22);
    assert!(id.bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
    assert_eq!(share["url"], format!("http://127.0.0.1:4534/share/{id}"));
    assert_eq!(share["description"], "Для друга");
    assert_eq!(share["username"], OWNER);
    assert_eq!(share["visitCount"], 0);
    let entries = share["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["isDir"], true);
    assert_eq!(entries[0]["title"], "Альбом");
    assert_eq!(entries[0]["id"], album.as_str());
    // Срок — через неделю, ISO 8601 с миллисекундами.
    let expires = share["expires"].as_str().unwrap();
    assert_eq!(expires.len(), 24, "{expires}");
    assert!(expires.ends_with('Z'));

    let page = server
        .get(
            &format!("/share/{id}"),
            &[
                ("host", "podkassetnik-server:4534"),
                ("x-forwarded-host", "music.example.ru"),
                ("x-forwarded-proto", "https"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let html = page.text();
    assert!(html.contains("<title>Подкассетник</title>"));
    assert_eq!(meta(&html, "og:title"), "Для друга");
    assert_eq!(meta(&html, "og:site_name"), "Подкассетник");
    let image = meta(&html, "og:image");
    assert!(
        image.starts_with("https://music.example.ru/share/img/") && image.ends_with("?size=300"),
        "{image}"
    );
    let info = share_info(&html);
    assert_eq!(info["id"], id.as_str());
    assert_eq!(info["description"], "Для друга");
    let tracks = info["tracks"].as_array().unwrap();
    let titles: Vec<&str> = tracks
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Первый", "Второй"], "по номерам, не по файлам");
    assert_eq!(tracks[0]["artist"], "Исполнитель");
    assert_eq!(tracks[0]["album"], "Альбом");
    assert_eq!(tracks[0]["duration"], 3);

    // Ключ: три части, в средней — срок в секундах, как читает сайт.
    let key = tracks[0]["id"].as_str().unwrap();
    assert_eq!(key.split('.').count(), 3);
    assert_eq!(
        sharing::parse_token(key),
        Some((id.clone(), Server::track("A/02.flac")))
    );

    // Звук целиком, с именем после ключа и диапазоном.
    let whole = server.get(&format!("/share/s/{key}"), &[]).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body, server.file("A/02.flac"));
    assert_eq!(whole.headers[header::CONTENT_TYPE], "audio/flac");
    let named = server
        .get(&format!("/share/s/{key}/Первый.flac"), &[])
        .await;
    assert_eq!(named.status, StatusCode::OK);
    let part = server
        .get(&format!("/share/s/{key}"), &[("range", "bytes=4-13")])
        .await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body, server.file("A/02.flac")[4..14]);

    // Открытие считается; список ссылок показывает и посещение.
    server.get(&format!("/share/{id}"), &[]).await;
    let list = server.call(OWNER, "getShares", "").await;
    let mine = &list["shares"]["share"][0];
    assert_eq!(mine["visitCount"], 2);
    assert!(mine["lastVisited"].as_str().is_some());
    let theirs = server.call(OTHER, "getShares", "").await;
    assert_eq!(theirs["shares"]["share"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn track_share_escapes_title_and_gives_cover() {
    let server = Server::new();
    let track = Server::track("B/x.flac");
    let share = server.share(&format!("id={track}")).await;
    let id = share["id"].as_str().unwrap();
    assert_eq!(share["entry"][0]["title"], DANGER);
    assert!(share["entry"][0].get("isDir").is_none_or(|d| d == false));
    // Без срока — через год.
    let year = share["expires"].as_str().unwrap()[..4]
        .parse::<i32>()
        .unwrap();
    let created = share["created"].as_str().unwrap()[..4]
        .parse::<i32>()
        .unwrap();
    assert_eq!(year, created + 1);

    let html = server.get(&format!("/share/{id}"), &[]).await.text();
    assert_eq!(
        html.matches("</script>").count(),
        1,
        "название не закрывает скрипт"
    );
    assert!(!html.contains("<b>"));
    let info = share_info(&html);
    assert_eq!(info["tracks"][0]["title"], DANGER);
    assert_eq!(
        meta(&html, "og:title"),
        "Исполнитель — Опасный &lt;/script&gt;&lt;b&gt; трек"
    );

    let key = info["tracks"][0]["id"].as_str().unwrap();
    let cover = server.get(&format!("/share/img/{key}"), &[]).await;
    assert_eq!(cover.status, StatusCode::OK);
    assert_eq!(cover.headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(
        server.get("/share/img/ping", &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn forged_expired_and_deleted_links_are_404() {
    let server = Server::new();
    let shared = Server::track("A/01.flac");
    let share = server.share(&format!("id={shared}")).await;
    let id = share["id"].as_str().unwrap().to_owned();

    // Трек не из этой ссылки и чужой номер ссылки.
    let forged = sharing::token(&id, &Server::track("B/x.flac"), 0);
    assert_eq!(
        server.get(&format!("/share/s/{forged}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server
            .get(&format!("/share/img/{forged}"), &[])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let unknown = sharing::token("nope", &shared, 0);
    assert_eq!(
        server.get(&format!("/share/s/{unknown}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get("/share/s/garbage", &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get("/share/nope", &[]).await.status,
        StatusCode::NOT_FOUND
    );
    let good = sharing::token(&id, &shared, 0);
    assert_eq!(
        server.get(&format!("/share/s/{good}"), &[]).await.status,
        StatusCode::OK
    );

    // Срок прошёл: всё 404, но в списке владельца ссылка есть.
    let answer = server
        .call(OWNER, "updateShare", &format!("id={id}&expires=1000"))
        .await;
    assert_eq!(answer["status"], "ok");
    assert_eq!(
        server.get(&format!("/share/{id}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get(&format!("/share/s/{good}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    let list = server.call(OWNER, "getShares", "").await;
    assert_eq!(
        list["shares"]["share"][0]["expires"],
        "1970-01-01T00:00:01.000Z"
    );

    // Срок продлили — ссылка снова открывается; удалили — закрыта сразу.
    server
        .call(
            OWNER,
            "updateShare",
            &format!("id={id}&expires=99999999999999"),
        )
        .await;
    assert_eq!(
        server.get(&format!("/share/{id}"), &[]).await.status,
        StatusCode::OK
    );
    server.call(OWNER, "deleteShare", &format!("id={id}")).await;
    assert_eq!(
        server.get(&format!("/share/{id}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get(&format!("/share/s/{good}"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn foreign_unknown_and_missing_are_errors() {
    let server = Server::new();
    let share = server
        .share(&format!("id={}", Server::track("A/01.flac")))
        .await;
    let id = share["id"].as_str().unwrap();
    let code = |v: &Value| v["error"]["code"].as_u64().unwrap();

    for method in ["deleteShare", "updateShare"] {
        let answer = server
            .call(OTHER, method, &format!("id={id}&description=x"))
            .await;
        assert_eq!(code(&answer), 50, "{method}");
        let answer = server.call(OWNER, method, "id=nope").await;
        assert_eq!(code(&answer), 70, "{method}");
        let answer = server.call(OWNER, method, "").await;
        assert_eq!(code(&answer), 10, "{method}");
    }
    let list = server.call(OWNER, "getShares", "").await;
    assert_eq!(
        list["shares"]["share"][0]["description"], "",
        "чужой не поменял"
    );

    assert_eq!(code(&server.call(OWNER, "createShare", "").await), 10);
    let mixed = format!("id={}&id=nope", Server::track("A/01.flac"));
    assert_eq!(code(&server.call(OWNER, "createShare", &mixed).await), 70);

    // Несколько треков — в порядке запроса.
    let two = format!(
        "id={}&id={}",
        Server::track("B/x.flac"),
        Server::track("A/01.flac")
    );
    let share = server.share(&two).await;
    let titles: Vec<&str> = share["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, [DANGER, "Второй"]);
    let renamed = server
        .call(
            OWNER,
            "updateShare",
            &format!("id={}&description=new", share["id"].as_str().unwrap()),
        )
        .await;
    assert_eq!(renamed["status"], "ok");
    let list = server.call(OWNER, "getShares", "").await;
    let descriptions: Vec<&str> = list["shares"]["share"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["description"].as_str().unwrap())
        .collect();
    assert_eq!(descriptions, ["new", ""], "новые сверху");
}
