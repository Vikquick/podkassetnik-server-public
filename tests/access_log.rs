//! Журнал не пишет строк запросов. Отдельный файл — отдельный процесс: подписчик журнала
//! здесь общий для всего процесса, и параллельные тесты без журнала ему не мешают.

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use tower::ServiceExt;

/// Пишет журнал в общий буфер.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn log_has_path_and_status_but_no_query() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().join("data"),
        ..Config::default()
    };
    let app = App::open(&config).unwrap();
    let key = app.key.clone();
    let password = "секрет";
    app.db
        .with(|c| users::create(c, &key, "vik", password).map(|_| ()))
        .unwrap();

    let salt = "deadbeefcafe0042";
    let t = token(password, salt);
    let send = |request: Request<Body>| app.clone().router().oneshot(request);

    // Неизвестное имя: в журнал не должно попасть ни оно, ни ключ.
    let unknown =
        format!("/rest/ping.view?u=loguser-7f3a&t={t}&s={salt}&v=1.16.1&c=podkassetnik&f=json");
    let response = send(Request::get(unknown).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let good = format!("u=vik&t={t}&s={salt}&v=1.16.1&c=podkassetnik&f=json");
    let response = send(
        Request::get(format!("/rest/ping.view?{good}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let post = Request::post("/rest/createPodcastChannel.view?extra=1")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(good.clone()))
        .unwrap();
    assert_eq!(
        send(post).await.unwrap().status(),
        StatusCode::NOT_IMPLEMENTED
    );

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("/rest/ping.view"), "{log}");
    assert!(log.contains("/rest/createPodcastChannel.view"), "{log}");
    assert!(log.contains("status=200"), "{log}");
    assert!(log.contains("status=501"), "{log}");
    assert!(log.contains("GET") && log.contains("POST"), "{log}");
    for secret in [t.as_str(), salt, "loguser-7f3a", "u=vik", "extra=1", "?"] {
        assert!(!log.contains(secret), "в журнале «{secret}»:\n{log}");
    }
}
