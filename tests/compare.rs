//! `compare` против двух настоящих серверов в процессе с разными данными и паролями.

mod support;

use podkassetnik_server::compare::{Side, compare};
use podkassetnik_server::library::own_id;
use podkassetnik_server::{App, Config, library, users};
use support::{put, track};

async fn serve(dir: &std::path::Path, extra: bool, password: &str) -> String {
    let music = dir.join("music");
    put(
        &music,
        "A/1.flac",
        &track("A1", "Альфа", "Альбом А", "Альфа", 1),
    );
    put(
        &music,
        "A/2.flac",
        &track("A2", "Альфа", "Альбом А", "Альфа", 2),
    );
    if extra {
        put(
            &music,
            "B/1.flac",
            &track("B1", "Бета", "Альбом Б", "Бета", 1),
        );
    }
    let config = Config {
        data_dir: dir.join("data"),
        music_dir: music,
        ..Config::default()
    };
    let app = App::open(&config).unwrap();
    library::scan(&app.db, &app.library).unwrap();
    let key = app.key.clone();
    let user = app
        .db
        .with(|c| users::create(c, &key, "vik", password))
        .unwrap();
    if extra {
        let id = own_id("track", "A/1.flac");
        app.db
            .with(|c| {
                c.execute(
                    "INSERT INTO annotations (user_id, kind, item_id, starred_at)
                     VALUES (?1, 'track', ?2, '2026-11-01T00:00:00.000Z')",
                    rusqlite::params![user.id, id],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app.router()).await });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_sets_and_fields_that_differ() {
    let dir = tempfile::tempdir().unwrap();
    let navidrome = Side {
        base: serve(&dir.path().join("nav"), false, "раз").await,
        user: "vik".into(),
        password: "раз".into(),
    };
    let ours = Side {
        base: serve(&dir.path().join("own"), true, "два").await,
        user: "vik".into(),
        password: "два".into(),
    };
    let report = tokio::task::spawn_blocking(move || compare(&navidrome, &ours, false))
        .await
        .unwrap()
        .unwrap();
    assert!(
        report.contains("альбомы: общих 1, только в Navidrome 0, только здесь 1"),
        "{report}"
    );
    assert!(report.contains("«Альбом Б — Бета»"), "{report}");
    assert!(
        report.contains("треки: общих 2, только в Navidrome 0, только здесь 1"),
        "{report}"
    );
    assert!(
        report.contains("отмеченное: общих 0, только в Navidrome 0, только здесь 1"),
        "{report}"
    );
    assert!(
        report.contains("альбом.name: совпало 1, расходится 0"),
        "{report}"
    );
    assert!(
        report.contains("трек.starred: совпало 1, расходится 1"),
        "{report}"
    );
    assert!(
        report.contains("«A1» (Альбом А): Navidrome — | здесь «2026-11-01T00:00:00.000Z»"),
        "{report}"
    );
    assert!(
        !report.contains("раз") && !report.contains("два"),
        "пароли не печатаются"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_password_is_an_error_naming_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve(dir.path(), false, "раз").await;
    let side = |password: &str| Side {
        base: base.clone(),
        user: "vik".into(),
        password: password.into(),
    };
    let (good, bad) = (side("раз"), side("неверный"));
    let error = tokio::task::spawn_blocking(move || compare(&good, &bad, false))
        .await
        .unwrap()
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.starts_with("этот сервер"), "{text}");
    assert!(text.contains("ошибка 40"), "{text}");
    assert!(!text.contains("неверный"), "{text}");
}
