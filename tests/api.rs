//! HTTP-слой сервера в процессе, без сети: вход, ping, 501, 404, журнал.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::Value;
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "секрет пароль";

struct Server {
    _dir: tempfile::TempDir,
    app: App,
}

impl Server {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().join("data"),
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, USER, PASSWORD).map(|_| ()))
            .unwrap();
        Self { _dir: dir, app }
    }

    fn router(&self) -> Router {
        self.app.clone().router()
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String, Option<String>) {
        let response = self.router().oneshot(request).await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            String::from_utf8(bytes.to_vec()).unwrap(),
            content_type,
        )
    }

    async fn get(&self, uri: &str) -> (StatusCode, String, Option<String>) {
        self.send(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }
}

/// Строка входа так, как её собирает сайт.
fn auth(user: &str, password: &str) -> String {
    let salt = "a1b2c3d4e5f60718";
    format!(
        "u={user}&t={}&s={salt}&v=1.16.1&c=podkassetnik&f=json",
        token(password, salt)
    )
}

fn json(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("не JSON ({e}): {body}"))
}

fn error_code(body: &str) -> u64 {
    let value = json(body);
    assert_eq!(value["subsonic-response"]["status"], "failed", "{body}");
    value["subsonic-response"]["error"]["code"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn ping_with_valid_login() {
    let server = Server::new();
    let (status, body, content_type) = server
        .get(&format!("/rest/ping.view?{}", auth(USER, PASSWORD)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    let value = json(&body);
    let response = &value["subsonic-response"];
    assert_eq!(response["status"], "ok");
    assert_eq!(response["version"], "1.16.1");
    assert_eq!(response["type"], "podkassetnik-server");
    assert!(
        response["serverVersion"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    assert!(
        value.as_object().unwrap().len() == 1,
        "одно поле верхнего уровня"
    );
}

#[tokio::test]
async fn ping_without_view_suffix_and_without_f() {
    let server = Server::new();
    let (status, body, _) = server
        .get(&format!("/rest/ping?{}", auth(USER, PASSWORD)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["subsonic-response"]["status"], "ok");

    // Без f и с f=xml — XML, как у Subsonic и Navidrome: так ждут приложения вроде Amperfy.
    for query in [
        auth(USER, PASSWORD).replace("&f=json", "&f=xml"),
        auth(USER, PASSWORD).replace("&f=json", ""),
    ] {
        let (status, body, content_type) = server.get(&format!("/rest/ping.view?{query}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("text/xml; charset=utf-8"));
        assert!(
            body.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?><subsonic-response "#),
            "{body}"
        );
        assert!(body.contains(r#" status="ok""#), "{body}");
        assert!(
            body.contains(r#"xmlns="http://subsonic.org/restapi""#),
            "{body}"
        );
    }
    let query = auth(USER, "не тот").replace("&f=json", "");
    let (status, body, _) = server.get(&format!("/rest/ping.view?{query}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"<error code="40""#), "{body}");
}

#[tokio::test]
async fn token_in_upper_case_and_name_in_other_case() {
    let server = Server::new();
    let salt = "abc123";
    let t = token(PASSWORD, salt).to_uppercase();
    let (_, body, _) = server
        .get(&format!("/rest/ping.view?u=Vik&t={t}&s={salt}&f=json"))
        .await;
    assert_eq!(json(&body)["subsonic-response"]["status"], "ok");
}

#[tokio::test]
async fn wrong_password_is_code_40_with_http_200() {
    let server = Server::new();
    let (status, body, _) = server
        .get(&format!("/rest/ping.view?{}", auth(USER, "не тот")))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn wrong_salt_is_code_40() {
    let server = Server::new();
    let t = token(PASSWORD, "one");
    let (_, body, _) = server
        .get(&format!("/rest/ping.view?u={USER}&t={t}&s=two&f=json"))
        .await;
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn unknown_user_looks_exactly_like_wrong_password() {
    let server = Server::new();
    let (status, unknown, _) = server
        .get(&format!("/rest/ping.view?{}", auth("nobody", PASSWORD)))
        .await;
    let (_, wrong, _) = server
        .get(&format!("/rest/ping.view?{}", auth(USER, "не тот")))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unknown, wrong);
}

#[tokio::test]
async fn empty_password_of_unknown_user_does_not_open_the_door() {
    let server = Server::new();
    let (_, body, _) = server
        .get(&format!("/rest/ping.view?{}", auth("nobody", "")))
        .await;
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn missing_parameters_are_code_10() {
    let server = Server::new();
    let t = token(PASSWORD, "abc");
    for query in [
        format!("u={USER}&t={t}&f=json"),
        format!("t={t}&s=abc&f=json"),
        "f=json".to_owned(),
    ] {
        let (status, body, _) = server.get(&format!("/rest/ping.view?{query}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(error_code(&body), 10, "запрос: {query}");
    }
}

#[tokio::test]
async fn password_in_url_works_and_api_key_is_code_42() {
    let server = Server::new();
    let ping = |query: String| {
        let server = &server;
        async move {
            let (status, body, _) = server
                .get(&format!("/rest/ping.view?u={USER}&{query}&f=json"))
                .await;
            assert_eq!(status, StatusCode::OK);
            json(&body)["subsonic-response"].clone()
        }
    };
    // Так входит AudioMuse: пароль шестнадцатеричными цифрами после `enc:`.
    let hex = hex::encode(PASSWORD.as_bytes());
    assert_eq!(ping(format!("p=enc:{hex}")).await["status"], "ok");
    assert_eq!(
        ping(format!("p=enc:{}", hex.to_uppercase())).await["status"],
        "ok"
    );
    let plain: String = form_urlencoded::byte_serialize(PASSWORD.as_bytes()).collect();
    assert_eq!(ping(format!("p={plain}")).await["status"], "ok");
    for wrong in ["p=secret", "p=enc:zz", "p=enc:00", "p="] {
        assert_eq!(ping(wrong.to_owned()).await["error"]["code"], 40, "{wrong}");
    }
    let (_, body, _) = server.get("/rest/ping.view?u=nobody&p=secret&f=json").await;
    assert_eq!(error_code(&body), 40);
    let (_, body, _) = server.get("/rest/ping.view?apiKey=whatever&f=json").await;
    assert_eq!(error_code(&body), 42);
}

#[tokio::test]
async fn login_in_post_form_body() {
    let server = Server::new();
    let request = Request::post("/rest/ping.view")
        .header(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded;charset=UTF-8",
        )
        .body(Body::from(auth(USER, PASSWORD)))
        .unwrap();
    let (status, body, _) = server.send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["subsonic-response"]["status"], "ok");
}

#[tokio::test]
async fn unsupported_methods_are_501_after_login() {
    let server = Server::new();
    for method in [
        "createPodcastChannel",
        "getSonicSimilarTracks",
        "noSuchMethod",
        "getTopSongs",
    ] {
        let (status, body, _) = server
            .get(&format!("/rest/{method}.view?{}", auth(USER, PASSWORD)))
            .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method}");
        assert_eq!(json(&body)["subsonic-response"]["status"], "failed");
    }
    let request = Request::post("/rest/createPodcastChannel.view")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(auth(USER, PASSWORD)))
        .unwrap();
    assert_eq!(server.send(request).await.0, StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn unsupported_method_with_wrong_login_is_code_40_not_501() {
    let server = Server::new();
    let (status, body, _) = server
        .get(&format!(
            "/rest/getSimilarSongs2.view?{}",
            auth(USER, "не тот")
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn health_without_login_and_404_outside_rest() {
    let server = Server::new();
    let (status, body, _) = server.get("/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");
    for uri in ["/", "/api/song", "/rest", "/auth/login"] {
        assert_eq!(server.get(uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn password_change_applies_to_running_server() {
    let server = Server::new();
    let key = server.app.key.clone();
    server
        .app
        .db
        .with(|c| users::set_password(c, &key, USER, "новый"))
        .unwrap();
    let (_, old, _) = server
        .get(&format!("/rest/ping.view?{}", auth(USER, PASSWORD)))
        .await;
    assert_eq!(error_code(&old), 40);
    let (_, new, _) = server
        .get(&format!("/rest/ping.view?{}", auth(USER, "новый")))
        .await;
    assert_eq!(json(&new)["subsonic-response"]["status"], "ok");
}

#[tokio::test]
async fn password_guessing_is_paused_per_address_and_name() {
    let server = Server::new();
    // Как сейчас на сервере: Traefik → nginx сайта → сервер.
    let from = |ip: &str, user: &str, password: &str| {
        Request::get(format!("/rest/ping.view?{}", auth(user, password)))
            .header("x-forwarded-for", format!("{ip}, 172.18.0.5"))
            .body(Body::empty())
            .unwrap()
    };
    let server = Server {
        app: App {
            throttle: std::sync::Arc::new(podkassetnik_server::throttle::Throttle::new(2)),
            ..server.app.clone()
        },
        ..server
    };
    for _ in 0..podkassetnik_server::throttle::FREE {
        let (_, body, _) = server.send(from("1.1.1.1", USER, "не тот")).await;
        assert_eq!(error_code(&body), 40);
    }
    // Одиннадцатая ошибка закрывает вход: теперь не пускает и верный пароль. Код не 40,
    // иначе сайт выкинул бы человека из учётной записи.
    server.send(from("1.1.1.1", USER, "не тот")).await;
    let (_, body, _) = server.send(from("1.1.1.1", USER, PASSWORD)).await;
    assert_eq!(error_code(&body), 0);
    assert!(body.contains("подождите"), "{body}");
    // С другого адреса владелец входит как обычно.
    let (_, body, _) = server.send(from("2.2.2.2", USER, PASSWORD)).await;
    assert_eq!(json(&body)["subsonic-response"]["status"], "ok");
}

#[tokio::test]
async fn scan_status_tells_free_disk_space() {
    let server = Server::new();
    let (_, body, _) = server
        .get(&format!(
            "/rest/getScanStatus.view?{}",
            auth(USER, PASSWORD)
        ))
        .await;
    let status = &json(&body)["subsonic-response"]["scanStatus"];
    assert_eq!(status["scanning"], false, "{body}");
    assert_eq!(status["count"], 0);
    // Папки музыки в тесте нет (`/music`): место не известно — полей нет.
    assert!(status.get("diskFree").is_none(), "{body}");
}
