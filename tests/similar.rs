//! Похожие и исполнители: поддельные Deezer и AudioMuse на локальном порту.

mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use http_body_util::BodyExt;
use podkassetnik_server::artists::Artists;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::{Value, json};
use support::{PICTURE, flac, put};
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "пароль";
const TOKEN: &str = "test-token";

#[derive(Default)]
struct Calls {
    search: AtomicUsize,
    related: AtomicUsize,
    image: AtomicUsize,
    audiomuse: AtomicUsize,
    albums: AtomicUsize,
    artist_albums: AtomicUsize,
}

/// Большая настоящая картинка 1000×800 — фото «с Deezer».
fn photo() -> Vec<u8> {
    let image = image::RgbImage::from_pixel(1000, 800, image::Rgb([20, 120, 200]));
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[derive(Clone)]
struct Fake {
    base: String,
    calls: Arc<Calls>,
    tracks: Arc<HashMap<&'static str, String>>,
}

async fn search(State(fake): State<Fake>, Query(q): Query<HashMap<String, String>>) -> Response {
    fake.calls.search.fetch_add(1, Ordering::SeqCst);
    let base = &fake.base;
    let data = match q.get("q").map(String::as_str) {
        // Тёзка первым и с большим числом слушателей, но альбомы совпадают у второго.
        Some("Каста") => json!([
            { "id": 2, "name": "Каста 2", "picture_xl": format!("{base}/img/2.png") },
            { "id": 7, "name": "Каста", "nb_fan": 9000, "picture_xl": format!("{base}/img/7.png") },
            { "id": 1, "name": "КАСТА", "nb_fan": 10, "picture_xl": format!("{base}/img/1.png") },
        ]),
        Some("Guf") => {
            json!([{ "id": 9, "name": "GUFI", "picture_xl": format!("{base}/img/9.png") }])
        }
        Some("Смоки Мо") => json!([{
            "id": 3, "name": "Смоки Мо",
            "picture_xl": "https://e-cdns-images.dzcdn.net/images/artist//1000x1000-000000-80-0-0.jpg",
        }]),
        Some("Сломан") => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ => json!([]),
    };
    axum::Json(json!({ "data": data, "total": 1 })).into_response()
}

/// Поиск альбомов: у «Смоки Мо» тот же, у Guf — с хвостом в скобках и другим регистром, у «Сломан» — чужой.
async fn search_album(
    State(fake): State<Fake>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    fake.calls.albums.fetch_add(1, Ordering::SeqCst);
    let base = &fake.base;
    let q = q.get("q").cloned().unwrap_or_default();
    let data = if q.contains("Смоки Мо") {
        json!([{ "title": "Смоки Мо альбом", "artist": { "name": "Смоки Мо" }, "cover_xl": format!("{base}/img/smoky.png") }])
    } else if q.contains("Guf") {
        json!([{ "title": "GUF АЛЬБОМ (Deluxe)", "artist": { "name": "GUF" }, "cover_xl": format!("{base}/img/guf.png") }])
    } else if q.contains("Сломан") {
        json!([{ "title": "Сломан альбом", "artist": { "name": "Другой" }, "cover_xl": format!("{base}/img/x.png") }])
    } else {
        json!([])
    };
    axum::Json(json!({ "data": data })).into_response()
}

/// Альбомы исполнителя Deezer: у настоящей «Касты» наш альбом с хвостом в скобках.
async fn artist_albums(State(fake): State<Fake>, Path(id): Path<u32>) -> Response {
    fake.calls.artist_albums.fetch_add(1, Ordering::SeqCst);
    let titles: &[&str] = match id {
        1 => &["Другой", "КАСТА альбом (Deluxe Edition)"],
        7 => &["Чужой альбом"],
        _ => &[],
    };
    let data: Vec<Value> = titles.iter().map(|t| json!({ "title": t })).collect();
    axum::Json(json!({ "data": data })).into_response()
}

async fn related(State(fake): State<Fake>, Path(id): Path<u32>) -> Response {
    fake.calls.related.fetch_add(1, Ordering::SeqCst);
    let names: &[&str] = match id {
        1 => &["Смоки Мо", "Нет в библиотеке", "guf", "Каста"],
        3 => &["Каста"],
        _ => &[],
    };
    let data: Vec<Value> = names.iter().map(|n| json!({ "name": n })).collect();
    axum::Json(json!({ "data": data })).into_response()
}

async fn picture(State(fake): State<Fake>) -> Response {
    fake.calls.image.fetch_add(1, Ordering::SeqCst);
    ([(header::CONTENT_TYPE, "image/png")], photo()).into_response()
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

async fn am_tracks(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    fake.calls.audiomuse.fetch_add(1, Ordering::SeqCst);
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if q.get("item_id") != Some(&fake.tracks["kasta1"]) {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(json!([
        { "item_id": fake.tracks["guf1"], "title": "", "author": "", "album": "", "distance": 0.1 },
        { "item_id": "неизвестный", "distance": 0.2 },
        { "item_id": fake.tracks["kasta1"], "distance": 0.0 },
        { "item_id": fake.tracks["smoky1"], "distance": 0.3 },
    ]))
    .into_response()
}

async fn am_artists(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    fake.calls.audiomuse.fetch_add(1, Ordering::SeqCst);
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match q.get("artist").map(String::as_str) {
        Some("Каста") => {
            axum::Json(json!([{ "artist": "Guf", "artist_id": null, "divergence": 0.1 }]))
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn am_text(
    State(fake): State<Fake>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    fake.calls.audiomuse.fetch_add(1, Ordering::SeqCst);
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body["query"] != "sad rap" || body["limit"] != 5 {
        return axum::Json(json!({ "query": body["query"], "count": 0, "results": [] }))
            .into_response();
    }
    axum::Json(json!({ "query": "sad rap", "count": 3, "results": [
        { "item_id": fake.tracks["smoky1"], "title": "", "author": "", "similarity": 0.61 },
        { "item_id": "неизвестный", "similarity": 0.6 },
        { "item_id": fake.tracks["kasta1"], "title": "", "author": "", "similarity": 0.52 },
    ]}))
    .into_response()
}

struct Server {
    dir: tempfile::TempDir,
    app: App,
    calls: Arc<Calls>,
}

fn tags<'a>(title: &'a str, artist: &'a str, album: &'a str) -> [(&'a str, &'a str); 3] {
    [("TITLE", title), ("ARTIST", artist), ("ALBUM", album)]
}

impl Server {
    /// `audiomuse`: `None` — не настроен, `Some(true)` — настроен и работает, `Some(false)` — настроен, но отказывает (чужой ключ).
    async fn new(audiomuse: Option<bool>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        let files: &[(&str, &str, &str, bool)] = &[
            ("K/1.flac", "Первый", "Каста", true),
            ("K/2.flac", "Второй", "Каста", true),
            ("K/3.flac", "Третий", "Каста", true),
            ("S/1.flac", "Дым", "Смоки Мо", false),
            ("S/2.flac", "Пар", "Смоки Мо", false),
            ("G/1.flac", "Город", "Guf", false),
            ("G/2.flac", "Дорог", "Guf", false),
            ("B/1.flac", "Треск", "Сломан", false),
        ];
        for (rel, title, artist, cover) in files {
            let album = format!("{artist} альбом");
            let picture = cover.then_some(PICTURE);
            put(&music, rel, &flac(&tags(title, artist, &album), picture, 3));
        }
        let tracks: HashMap<&'static str, String> = [
            ("kasta1", own_id("track", "K/1.flac")),
            ("smoky1", own_id("track", "S/1.flac")),
            ("guf1", own_id("track", "G/1.flac")),
        ]
        .into();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Calls::default());
        let fake = Fake {
            base: base.clone(),
            calls: calls.clone(),
            tracks: Arc::new(tracks),
        };
        let router = Router::new()
            .route("/search/artist", get(search))
            .route("/search/album", get(search_album))
            .route("/artist/{id}/related", get(related))
            .route("/artist/{id}/albums", get(artist_albums))
            .route("/img/{name}", get(picture))
            .route("/api/similar_tracks", get(am_tracks))
            .route("/api/similar_artists", get(am_artists))
            .route("/api/clap/search", axum::routing::post(am_text))
            .with_state(fake);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let token_file = dir.path().join("audiomuse.token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        if audiomuse == Some(false) {
            std::fs::write(&token_file, "wrong-token").unwrap();
        }
        let audiomuse_url = audiomuse.map(|_| base.clone());
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            deezer_url: base,
            audiomuse_url,
            audiomuse_token_file: audiomuse.map(|_| token_file),
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, USER, PASSWORD).map(|_| ()))
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self { dir, app, calls }
    }

    async fn raw(&self, method: &str, query: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let salt = "0011223344556677";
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
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, body)
    }

    async fn call(&self, method: &str, query: &str) -> Value {
        let (status, _, body) = self.raw(method, query).await;
        assert_eq!(status, StatusCode::OK, "{method}");
        serde_json::from_slice::<Value>(&body).unwrap()["subsonic-response"].clone()
    }

    async fn artist(&self, name: &str) -> String {
        let all = self.call("getArtists", "").await;
        all["artists"]["index"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|i| i["artist"].as_array().unwrap().clone())
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("нет {name}"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn calls(&self) -> (usize, usize, usize) {
        (
            self.calls.search.load(Ordering::SeqCst),
            self.calls.related.load(Ordering::SeqCst),
            self.calls.image.load(Ordering::SeqCst),
        )
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|a| {
            a.iter()
                .map(|x| x["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn artists_of(songs: &Value) -> Vec<String> {
    songs
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["artist"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn photo_first_album_cover_then_deezer_in_background() {
    let server = Server::new(None).await;
    let kasta = server.artist("Каста").await;

    // Сведений нет: сразу обложка альбома, ненадолго; Deezer — в фоне.
    let (status, headers, body) = server.raw("getCoverArt", &format!("id=ar-{kasta}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PICTURE);
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=600");
    let mut waited = 0;
    while !server
        .dir
        .path()
        .join(format!("data/artists/{kasta}.jpg"))
        .exists()
    {
        assert!(waited < 100, "фото не пришло из фона");
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(server.calls(), (1, 1, 1));

    let (status, headers, body) = server.raw("getCoverArt", &format!("id=ar-{kasta}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(body, photo());
    let (_, headers, body) = server
        .raw("getCoverArt", &format!("id=ar-{kasta}&size=300"))
        .await;
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    let small = image::load_from_memory(&body).unwrap();
    assert_eq!((small.width(), small.height()), (300, 240));

    // Из двух «Каст» выбрана та, чьи альбомы совпали с нашими: её фото и её похожие.
    assert_eq!(server.calls.artist_albums.load(Ordering::SeqCst), 2);
    // Похожие — уже из базы, без новых запросов; только те, что есть в библиотеке, без себя.
    let info = server.call("getArtistInfo2", &format!("id={kasta}")).await;
    assert_eq!(
        names(&info["artistInfo2"]["similarArtist"]),
        ["Смоки Мо", "Guf"]
    );
    let limited = server
        .call("getArtistInfo2", &format!("id={kasta}&count=1"))
        .await;
    assert_eq!(
        names(&limited["artistInfo2"]["similarArtist"]),
        ["Смоки Мо"]
    );
    assert_eq!(server.calls(), (1, 1, 1));
}

#[tokio::test]
async fn exact_name_placeholder_and_coverless_artists() {
    let server = Server::new(None).await;
    let guf = server.artist("Guf").await;
    let smoky = server.artist("Смоки Мо").await;

    // На «Guf» Deezer нашёл только «GUFI»: исполнитель не найден.
    let info = server.call("getArtistInfo2", &format!("id={guf}")).await;
    assert_eq!(info["status"], "ok");
    assert!(info["artistInfo2"].get("similarArtist").is_none());
    let cached = server
        .app
        .db
        .with(|c| Artists::cached(c, &guf))
        .unwrap()
        .unwrap();
    assert!(!cached.found && !cached.photo && !cached.stale);
    assert_eq!(server.calls(), (1, 0, 0));

    // Заглушка вместо фото не скачивается, похожие есть.
    let info = server.call("getArtistInfo2", &format!("id={smoky}")).await;
    assert_eq!(names(&info["artistInfo2"]["similarArtist"]), ["Каста"]);
    assert_eq!(server.calls(), (2, 1, 0));
    // Ни своего фото, ни обложки альбома: у исполнителя нет coverArt, getCoverArt — 404.
    let artist = server.call("getArtist", &format!("id={smoky}")).await;
    assert!(artist["artist"].get("coverArt").is_none());
    assert_eq!(
        server.raw("getCoverArt", &format!("id=ar-{smoky}")).await.0,
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        server.call("getArtistInfo2", "id=nope").await["error"]["code"],
        70
    );

    // Обратные связи: Guf у Deezer не нашёлся, но «Каста» считает его похожим.
    let kasta = server.artist("Каста").await;
    server.call("getArtistInfo2", &format!("id={kasta}")).await;
    let info = server.call("getArtistInfo2", &format!("id={guf}")).await;
    assert_eq!(names(&info["artistInfo2"]["similarArtist"]), ["Каста"]);
}

#[tokio::test]
async fn whole_library_is_queued_in_background() {
    let server = Server::new(None).await;
    assert_eq!(server.app.artists.request_missing().unwrap(), 4);
    let count = || {
        server
            .app
            .db
            .with(|c| {
                Ok(c.query_row("SELECT count(*) FROM artist_info", [], |r| {
                    r.get::<_, i64>(0)
                })?)
            })
            .unwrap()
    };
    let mut waited = 0;
    // По алфавиту: Guf, Каста, Сломан (ошибка — пауза), Смоки Мо (в паузе не спрашивается).
    while count() < 2 {
        assert!(waited < 200, "очередь не прошла");
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(count(), 2);
    assert_eq!(
        server.calls().0,
        3,
        "после ошибки Deezer больше не спрашивали"
    );
    // Оба оставшихся — на следующий проход.
    assert_eq!(server.app.artists.request_missing().unwrap(), 2);
}

#[tokio::test]
async fn deezer_error_pauses_requests() {
    let server = Server::new(None).await;
    let broken = server.artist("Сломан").await;
    let guf = server.artist("Guf").await;
    let info = server.call("getArtistInfo2", &format!("id={broken}")).await;
    assert_eq!(info["status"], "ok");
    assert!(info["artistInfo2"].get("similarArtist").is_none());
    assert_eq!(server.calls(), (1, 0, 0));
    // Ошибка не запомнена в базе, а Deezer 10 минут не спрашивается.
    assert!(
        server
            .app
            .db
            .with(|c| Artists::cached(c, &broken))
            .unwrap()
            .is_none()
    );
    server.call("getArtistInfo2", &format!("id={guf}")).await;
    assert_eq!(server.calls(), (1, 0, 0));
}

#[tokio::test]
async fn similar_songs_from_similar_artists() {
    let server = Server::new(None).await;
    let kasta = server.artist("Каста").await;
    let seed = own_id("track", "K/1.flac");

    let found = server
        .call("getSimilarSongs", &format!("id={seed}&count=10"))
        .await;
    let songs = &found["similarSongs"]["song"];
    let artists = artists_of(songs);
    assert!(
        !songs
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == seed.as_str()),
        "без самого трека"
    );
    assert_eq!(artists.iter().filter(|a| *a == "Смоки Мо").count(), 2);
    assert_eq!(artists.iter().filter(|a| *a == "Guf").count(), 2);
    assert_eq!(
        artists.iter().filter(|a| *a == "Каста").count(),
        2,
        "пятая часть от 10"
    );
    assert_eq!(artists.len(), 6);

    let by_artist = server
        .call("getSimilarSongs2", &format!("id={kasta}&count=3"))
        .await;
    let artists = artists_of(&by_artist["similarSongs2"]["song"]);
    assert_eq!(artists.len(), 3);
    assert!(
        artists.iter().all(|a| a == "Смоки Мо" || a == "Guf"),
        "{artists:?}"
    );
    // Amperfy спрашивает getSimilarSongs2 по треку: тот же подбор, что у getSimilarSongs.
    let by_track = server
        .call("getSimilarSongs2", &format!("id={seed}&count=10"))
        .await;
    let mut from_track = artists_of(&by_track["similarSongs2"]["song"]);
    let mut from_song = artists_of(songs);
    from_track.sort();
    from_song.sort();
    assert_eq!(from_track, from_song);
    assert_eq!(
        server.call("getSimilarSongs2", "id=nope").await["error"]["code"],
        70
    );

    // Похожих нет — пустой список, сайт идёт дальше.
    let broken = own_id("track", "B/1.flac");
    let empty = server
        .call("getSimilarSongs", &format!("id={broken}"))
        .await;
    assert_eq!(empty["similarSongs"]["song"], json!([]));
    assert_eq!(
        server.call("getSimilarSongs", "id=nope").await["error"]["code"],
        70
    );

    // Без AudioMuse: тексты и POST, «по звучанию» — «не умею».
    assert_eq!(
        server.call("getOpenSubsonicExtensions", "").await["openSubsonicExtensions"],
        json!([
            { "name": "songLyrics", "versions": [1] },
            { "name": "formPost", "versions": [1] },
            { "name": "indexBasedQueue", "versions": [1] },
        ])
    );
    assert_eq!(
        server
            .raw("getSonicSimilarTracks", &format!("id={seed}"))
            .await
            .0,
        StatusCode::NOT_IMPLEMENTED
    );
}

#[tokio::test]
async fn audiomuse_sonic_and_similar() {
    let server = Server::new(Some(true)).await;
    let kasta = server.artist("Каста").await;
    let seed = own_id("track", "K/1.flac");

    let extensions = server.call("getOpenSubsonicExtensions", "").await;
    assert_eq!(
        extensions["openSubsonicExtensions"],
        json!([
            { "name": "songLyrics", "versions": [1] },
            { "name": "formPost", "versions": [1] },
            { "name": "indexBasedQueue", "versions": [1] },
            { "name": "sonicSimilarity", "versions": [1] },
            { "name": "sonicTextSearch", "versions": [1] },
        ])
    );

    // Поиск по описанию: порядок AudioMuse, неизвестный пропущен.
    let text = server
        .call("getSonicTextSearch", "query=%20sad%20rap%20&count=5")
        .await;
    let found: Vec<(&str, f64)> = text["sonicMatch"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["entry"]["title"].as_str().unwrap(),
                m["similarity"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(found, [("Дым", 0.61), ("Первый", 0.52)]);
    assert_eq!(
        server.call("getSonicTextSearch", "query=%20").await["error"]["code"],
        10
    );

    let sonic = server
        .call("getSonicSimilarTracks", &format!("id={seed}&count=5"))
        .await;
    let matches = sonic["sonicMatch"].as_array().unwrap();
    let titles: Vec<&str> = matches
        .iter()
        .map(|m| m["entry"]["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Город", "Дым"], "неизвестный и сам трек пропущены");
    assert!((matches[0]["similarity"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    assert!((matches[1]["similarity"].as_f64().unwrap() - 0.7).abs() < 1e-9);

    let similar = server.call("getSimilarSongs", &format!("id={seed}")).await;
    assert_eq!(
        artists_of(&similar["similarSongs"]["song"]),
        ["Guf", "Смоки Мо"]
    );

    // Похожие исполнители — от AudioMuse, Deezer не спрашивается.
    let info = server.call("getArtistInfo2", &format!("id={kasta}")).await;
    assert_eq!(names(&info["artistInfo2"]["similarArtist"]), ["Guf"]);
    assert_eq!(server.calls.search.load(Ordering::SeqCst), 0);

    // Трек, которого AudioMuse не знает: пусто, без ошибки.
    let other = own_id("track", "S/2.flac");
    let sonic = server
        .call("getSonicSimilarTracks", &format!("id={other}"))
        .await;
    assert_eq!(sonic["status"], "ok");
    assert_eq!(sonic["sonicMatch"], json!([]));
}

#[tokio::test]
async fn audiomuse_refusing_falls_back_and_pauses() {
    let server = Server::new(Some(false)).await;
    let seed = own_id("track", "K/1.flac");
    let sonic = server
        .call("getSonicSimilarTracks", &format!("id={seed}"))
        .await;
    assert_eq!(sonic["status"], "failed");
    assert_eq!(sonic["error"]["code"], 0);
    assert_eq!(server.calls.audiomuse.load(Ordering::SeqCst), 1);
    // В паузе AudioMuse не спрашивается, похожие идут от Deezer.
    let similar = server
        .call("getSimilarSongs", &format!("id={seed}&count=10"))
        .await;
    let artists = artists_of(&similar["similarSongs"]["song"]);
    assert!(
        artists.contains(&"Guf".to_owned()) && artists.contains(&"Смоки Мо".to_owned()),
        "{artists:?}"
    );
    assert_eq!(server.calls.audiomuse.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn album_covers_from_deezer_when_files_have_none() {
    let server = Server::new(None).await;
    let album_of = |name: &'static str| {
        let server = &server;
        async move {
            let artist = server.artist(name).await;
            let found = server.call("getArtist", &format!("id={artist}")).await;
            found["artist"]["album"][0].clone()
        }
    };
    // До поиска у альбомов без картинки в файлах обложки нет.
    assert!(album_of("Guf").await.get("coverArt").is_none());

    // Свою обложку («Каста») не ищем; остальные три — в фоне.
    assert_eq!(server.app.artists.request_missing_albums().unwrap(), 3);
    let done = || {
        server
            .app
            .db
            .with(
                |c| Ok(c.query_row("SELECT count(*) FROM album_art", [], |r| r.get::<_, i64>(0))?),
            )
            .unwrap()
    };
    let mut waited = 0;
    while done() < 3 {
        assert!(waited < 200, "обложки не нашлись в фоне");
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }

    // Guf: название совпало без хвоста в скобках и регистра — обложка есть у альбома и его треков.
    let guf = album_of("Guf").await;
    let cover = guf["coverArt"].as_str().unwrap().to_owned();
    assert_eq!(cover, format!("al-{}", guf["id"].as_str().unwrap()));
    let (status, headers, body) = server
        .raw("getCoverArt", &format!("id={cover}&size=300"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    let small = image::load_from_memory(&body).unwrap();
    assert_eq!((small.width(), small.height()), (300, 240));
    let (_, headers, body) = server.raw("getCoverArt", &format!("id={cover}")).await;
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(body, photo());
    let album = server
        .call("getAlbum", &format!("id={}", guf["id"].as_str().unwrap()))
        .await;
    let song = &album["album"]["song"][0];
    assert_eq!(song["coverArt"], cover.as_str());
    assert_eq!(
        server
            .raw(
                "getCoverArt",
                &format!("id={}", song["id"].as_str().unwrap())
            )
            .await
            .0,
        StatusCode::OK
    );

    // «Сломан»: нашёлся только чужой исполнитель — обложки нет, и неделю её не ищем.
    assert!(album_of("Сломан").await.get("coverArt").is_none());
    assert!(album_of("Смоки Мо").await.get("coverArt").is_some());
    assert_eq!(server.app.artists.request_missing_albums().unwrap(), 0);
    // Своя обложка в файлах остаётся своей.
    let kasta = album_of("Каста").await;
    assert_eq!(
        server
            .raw(
                "getCoverArt",
                &format!("id={}", kasta["coverArt"].as_str().unwrap())
            )
            .await
            .2,
        PICTURE
    );
}
