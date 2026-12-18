//! Методы каталога через HTTP в процессе, на синтетической библиотеке.

mod support;

use std::io::Cursor;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::Value;
use support::{flac, put, track};
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "пароль";

fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb([10, 120, 200]));
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

struct Server {
    dir: tempfile::TempDir,
    app: App,
}

impl Server {
    /// Сервер над папкой музыки, которую заполняет `fill`.
    fn new(fill: impl FnOnce(&std::path::Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        fill(&music);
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
        let server = Self { dir, app };
        server.scan();
        server
    }

    fn scan(&self) {
        library::scan(&self.app.db, &self.app.library).unwrap();
    }

    fn music(&self) -> std::path::PathBuf {
        self.dir.path().join("music")
    }

    async fn raw(&self, method: &str, query: &str) -> (StatusCode, Option<String>, Vec<u8>) {
        let salt = "0011223344556677";
        let uri = format!(
            "/rest/{method}.view?u={USER}&t={}&s={salt}&v=1.16.1&c=podkassetnik&f=json&{query}",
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
        let kind = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, kind, bytes.to_vec())
    }

    /// Тело успешного ответа без конверта.
    async fn call(&self, method: &str, query: &str) -> Value {
        let (status, _, body) = self.raw(method, query).await;
        assert_eq!(status, StatusCode::OK, "{method}");
        let value: Value = serde_json::from_slice(&body).unwrap();
        let response = value["subsonic-response"].clone();
        assert_eq!(response["status"], "ok", "{method}?{query}: {response}");
        response
    }

    async fn error(&self, method: &str, query: &str) -> u64 {
        let (status, _, body) = self.raw(method, query).await;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["subsonic-response"]["status"], "failed", "{value}");
        value["subsonic-response"]["error"]["code"]
            .as_u64()
            .unwrap()
    }

    fn sql(&self, sql: &str) {
        self.app.db.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
    }
}

fn names(list: &Value, field: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v[field].as_str().unwrap().to_owned())
        .collect()
}

fn library_of_four(music: &std::path::Path) {
    put(
        music,
        "a/1.flac",
        &track("Раз", "Баста", "яблоко", "Баста", 1),
    );
    put(
        music,
        "b/1.flac",
        &track("Два", "GUF", "Город дорог", "GUF", 1),
    );
    put(
        music,
        "c/1.flac",
        &track("Три", "Zeta", "Zeta Album", "Zeta", 1),
    );
    put(
        music,
        "d/1.flac",
        &flac(
            &[
                ("TITLE", "Четыре"),
                ("ARTIST", "Каста"),
                ("ALBUM", "Альфа"),
                ("GENRE", "Русский рэп"),
                ("DATE", "1999"),
            ],
            None,
            2,
        ),
    );
}

#[tokio::test]
async fn album_lists_in_every_order_and_in_pages() {
    let server = Server::new(library_of_four);
    let id = |album: &str| -> String {
        server
            .app
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT id FROM albums WHERE name = ?1", [album], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap()
    };
    server.sql(&format!(
        "UPDATE albums SET created_at = '2026-01-0' || (rowid) || 'T00:00:00.000Z';
         UPDATE albums SET created_at = '2026-12-01T00:00:00.000Z' WHERE id = '{}';",
        id("Zeta Album")
    ));

    let newest = server.call("getAlbumList2", "type=newest&size=500").await;
    assert_eq!(newest["albumList2"]["album"][0]["name"], "Zeta Album");

    let mut all = Vec::new();
    for offset in [0, 3] {
        let page = server
            .call(
                "getAlbumList2",
                &format!("type=alphabeticalByName&size=3&offset={offset}"),
            )
            .await;
        all.extend(names(&page["albumList2"]["album"], "name"));
    }
    assert_eq!(
        all,
        ["Zeta Album", "Альфа", "Город дорог", "яблоко"],
        "регистр не влияет, по одному разу"
    );

    let random = server.call("getAlbumList2", "type=random&size=10").await;
    assert_eq!(random["albumList2"]["album"].as_array().unwrap().len(), 4);

    let genre = server
        .call("getAlbumList2", "type=byGenre&genre=РУССКИЙ%20РЭП")
        .await;
    assert_eq!(names(&genre["albumList2"]["album"], "name"), ["Альфа"]);

    let years = server
        .call(
            "getAlbumList2",
            "type=byYear&fromYear=2010&toYear=1990&size=10",
        )
        .await;
    assert_eq!(
        names(&years["albumList2"]["album"], "name")[0],
        "яблоко",
        "от 2010 к 1990 — новые первыми"
    );
    assert_eq!(years["albumList2"]["album"].as_array().unwrap().len(), 4);

    for later in ["frequent", "recent", "starred", "highest"] {
        let empty = server.call("getAlbumList2", &format!("type={later}")).await;
        assert_eq!(
            empty["albumList2"]["album"],
            serde_json::json!([]),
            "{later}"
        );
    }
    assert_eq!(server.error("getAlbumList2", "").await, 10);
    assert_eq!(server.error("getAlbumList2", "type=bogus").await, 0);
    assert_eq!(
        server
            .error("getAlbumList2", "type=newest&size=много")
            .await,
        10
    );
}

#[tokio::test]
async fn alphabetical_by_artist_groups_by_album_artist() {
    let server = Server::new(library_of_four);
    let list = server
        .call("getAlbumList2", "type=alphabeticalByArtist&size=10")
        .await;
    assert_eq!(
        names(&list["albumList2"]["album"], "artist"),
        ["GUF", "Zeta", "Баста", "Каста"]
    );
}

#[tokio::test]
async fn album_with_two_discs_and_its_fields() {
    let server = Server::new(|music| {
        let disc = |title: &str, disc: &str, no: &str, subtitle: Option<&str>, seconds| {
            let mut tags = vec![
                ("TITLE", title),
                ("ARTIST", "Баста"),
                ("ALBUM", "Баста 1"),
                ("ALBUMARTIST", "Баста"),
                ("DISCNUMBER", disc),
                ("TRACKNUMBER", no),
                ("DATE", "2006"),
                ("GENRE", "Hip-Hop"),
            ];
            if let Some(s) = subtitle {
                tags.push(("DISCSUBTITLE", s));
            }
            flac(&tags, None, seconds)
        };
        put(
            music,
            "Баста/2-1.flac",
            &disc("Бонус-трек", "2", "1", Some("Бонус"), 200),
        );
        put(
            music,
            "Баста/1-2.flac",
            &disc("Второй", "1", "2", None, 100),
        );
        put(
            music,
            "Баста/1-1.flac",
            &disc("Первый", "1", "1", None, 100),
        );
        put(
            music,
            "Баста/x.flac",
            &flac(
                &[
                    ("TITLE", "Без номера"),
                    ("ARTIST", "Баста"),
                    ("ALBUM", "Баста 1"),
                    ("ALBUMARTIST", "Баста"),
                ],
                None,
                1,
            ),
        );
    });
    let album_id: String = server
        .app
        .db
        .with(|c| Ok(c.query_row("SELECT id FROM albums", [], |r| r.get(0))?))
        .unwrap();
    let response = server.call("getAlbum", &format!("id={album_id}")).await;
    let album = &response["album"];
    assert_eq!(album["name"], "Баста 1");
    assert_eq!(album["artist"], "Баста");
    assert_eq!(album["songCount"], 4);
    assert_eq!(album["duration"], 401);
    assert_eq!(album["year"], 2006);
    assert_eq!(album["genre"], "Hip-Hop");
    assert!(album.get("coverArt").is_none(), "обложки нет — поля нет");
    assert!(album["created"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        names(&album["song"], "title"),
        // Без номера трека — как номер 0, первым (порядок Navidrome).
        ["Без номера", "Первый", "Второй", "Бонус-трек"]
    );
    assert_eq!(
        album["discTitles"],
        serde_json::json!([{ "disc": 2, "title": "Бонус" }])
    );

    let song = &album["song"][1];
    assert_eq!(song["suffix"], "flac");
    assert_eq!(song["contentType"], "audio/flac");
    assert_eq!(song["isDir"], false);
    assert_eq!(song["albumId"], album_id.as_str());
    assert_eq!(song["track"], 1);
    assert_eq!(song["discNumber"], 1);
    assert_eq!(song["samplingRate"], 44_100);
    assert_eq!(song["bitDepth"], 16);
    assert!(song["size"].as_i64().unwrap() > 0);
    let unnumbered = &album["song"][0];
    assert!(unnumbered.get("track").is_none(), "{unnumbered}");
    assert!(unnumbered.get("discNumber").is_none());
    assert!(unnumbered.get("year").is_none());

    // Трек по идентификатору; пропавший и неизвестный — код 70; без id — 10.
    let id = song["id"].as_str().unwrap().to_owned();
    assert_eq!(
        server.call("getSong", &format!("id={id}")).await["song"]["title"],
        "Первый"
    );
    std::fs::remove_file(server.music().join("Баста/1-1.flac")).unwrap();
    server.scan();
    assert_eq!(server.error("getSong", &format!("id={id}")).await, 70);
    assert_eq!(
        server.call("getAlbum", &format!("id={album_id}")).await["album"]["songCount"],
        3
    );
    assert_eq!(server.error("getSong", "id=nope").await, 70);
    assert_eq!(server.error("getAlbum", "id=nope").await, 70);
    assert_eq!(server.error("getArtist", "id=nope").await, 70);
    assert_eq!(server.error("getSong", "").await, 10);
}

#[tokio::test]
async fn artists_index_and_participant_without_albums() {
    let server = Server::new(|music| {
        put(
            music,
            "a/1.flac",
            &track("Раз", "Птаха", "Сборник", "Баста", 1),
        );
        put(
            music,
            "b/1.flac",
            &track("Два", "2rbina 2rista", "Nuclear Rap", "2rbina 2rista", 1),
        );
        put(
            music,
            "c/1.flac",
            &track("Три", "баскет", "Б-сайд", "баскет", 1),
        );
    });
    let artists = server.call("getArtists", "").await;
    let index = artists["artists"]["index"].as_array().unwrap();
    assert_eq!(names(&artists["artists"]["index"], "name"), ["#", "Б"]);
    assert_eq!(names(&index[1]["artist"], "name"), ["баскет", "Баста"]);
    assert_eq!(index[1]["artist"][0]["albumCount"], 1);

    let ptaha = own_id("artist", "птаха");
    let response = server.call("getArtist", &format!("id={ptaha}")).await;
    assert_eq!(response["artist"]["name"], "Птаха");
    assert_eq!(response["artist"]["album"], serde_json::json!([]));
    assert_eq!(response["artist"]["albumCount"], 0);

    let basta = server
        .call("getArtist", &format!("id={}", own_id("artist", "баста")))
        .await;
    assert_eq!(names(&basta["artist"]["album"], "name"), ["Сборник"]);
}

#[tokio::test]
async fn search_by_word_starts_in_russian() {
    let server = Server::new(|music| {
        library_of_four(music);
        put(
            music,
            "e/1.flac",
            &track("Ёлка", "Мой исполнитель", "Новый год", "Мой исполнитель", 1),
        );
    });
    let songs = |v: &Value| names(&v["searchResult3"]["song"], "title");

    let found = server
        .call(
            "search3",
            "query=гор%20дор&artistCount=0&albumCount=0&songCount=100",
        )
        .await;
    assert_eq!(songs(&found), ["Два"]);
    assert_eq!(found["searchResult3"]["album"], serde_json::json!([]));

    let upper = server.call("search3", "query=ГОРОД").await;
    assert_eq!(songs(&upper), ["Два"]);
    assert_eq!(
        names(&upper["searchResult3"]["album"], "name"),
        ["Город дорог"]
    );

    assert_eq!(songs(&server.call("search3", "query=ёлка").await), ["Ёлка"]);
    assert!(
        songs(&server.call("search3", "query=елка").await).is_empty(),
        "ё и е — разные буквы"
    );
    assert!(
        songs(&server.call("search3", "query=мои").await).is_empty(),
        "й не становится и"
    );
    assert_eq!(songs(&server.call("search3", "query=мой").await), ["Ёлка"]);
    assert_eq!(
        names(
            &server.call("search3", "query=баст").await["searchResult3"]["artist"],
            "name"
        ),
        ["Баста"]
    );

    // Знаки синтаксиса FTS5 не ломают запрос.
    for odd in ["AC%2FDC*", "%22", "NEAR(", "-", "a%20OR%20b"] {
        server.call("search3", &format!("query={odd}")).await;
    }

    // Пустой запрос — все треки, страницами, без повторов.
    for empty in ["", "%22%22"] {
        let mut all = Vec::new();
        for offset in [0, 2, 4] {
            let page = server
                .call(
                    "search3",
                    &format!(
                        "query={empty}&songCount=2&songOffset={offset}&artistCount=0&albumCount=0"
                    ),
                )
                .await;
            all.extend(songs(&page));
        }
        all.sort();
        assert_eq!(all, ["Ёлка", "Два", "Раз", "Три", "Четыре"]);
    }
    assert_eq!(server.error("search3", "").await, 10);

    // Новый файл находится после сканирования.
    put(
        &server.music(),
        "f/1.flac",
        &track("Новая песня", "Zeta", "Zeta Album", "Zeta", 2),
    );
    assert!(songs(&server.call("search3", "query=новая").await).is_empty());
    server.scan();
    assert_eq!(
        songs(&server.call("search3", "query=новая").await),
        ["Новая песня"]
    );
}

#[tokio::test]
async fn genres_random_songs_extensions_and_folders() {
    let server = Server::new(|music| {
        library_of_four(music);
        put(
            music,
            "e/1.flac",
            &track("Пять", "Zeta", "Zeta Album", "Zeta", 2),
        );
    });
    let genres = server.call("getGenres", "").await;
    let list = genres["genres"]["genre"].as_array().unwrap();
    let hiphop = list.iter().find(|g| g["value"] == "Hip-Hop").unwrap();
    assert_eq!(
        (hiphop["songCount"].as_i64(), hiphop["albumCount"].as_i64()),
        (Some(4), Some(3))
    );
    // Ответ держится в памяти, но после сканирования с новым треком — новый.
    put(
        &server.music(),
        "g/1.flac",
        &track("Шесть", "Zeta", "Zeta Album 2", "Zeta", 1),
    );
    server.scan();
    let genres = server.call("getGenres", "").await;
    let list = genres["genres"]["genre"].as_array().unwrap();
    let hiphop = list.iter().find(|g| g["value"] == "Hip-Hop").unwrap();
    assert_eq!(
        (hiphop["songCount"].as_i64(), hiphop["albumCount"].as_i64()),
        (Some(5), Some(4))
    );
    std::fs::remove_file(server.music().join("g/1.flac")).unwrap();
    server.scan();

    let random = server.call("getRandomSongs", "genre=hip-hop&size=50").await;
    let mut titles = names(&random["randomSongs"]["song"], "title");
    titles.sort();
    assert_eq!(titles, ["Два", "Пять", "Раз", "Три"]);
    let one = server.call("getRandomSongs", "size=1").await;
    assert_eq!(one["randomSongs"]["song"].as_array().unwrap().len(), 1);
    let russian = server.call("getRandomSongs", "genre=русский%20рэп").await;
    assert_eq!(names(&russian["randomSongs"]["song"], "title"), ["Четыре"]);
    let years = server
        .call("getRandomSongs", "fromYear=1990&toYear=2000&size=50")
        .await;
    assert_eq!(names(&years["randomSongs"]["song"], "title"), ["Четыре"]);

    let extensions = server.call("getOpenSubsonicExtensions", "").await;
    assert_eq!(
        extensions["openSubsonicExtensions"],
        serde_json::json!([
            { "name": "songLyrics", "versions": [1] },
            { "name": "formPost", "versions": [1] },
            { "name": "indexBasedQueue", "versions": [1] },
        ])
    );
    assert_eq!(extensions["openSubsonic"], true);
    let folders = server.call("getMusicFolders", "").await;
    assert_eq!(folders["musicFolders"]["musicFolder"][0]["id"], 1);
}

#[tokio::test]
async fn cover_art_from_track_album_and_artist() {
    let picture = png(1000, 800);
    let server = Server::new(|music| {
        put(
            music,
            "A/01.flac",
            &track("Без картинки", "A", "С обложкой", "A", 1),
        );
        put(
            music,
            "A/02.flac",
            &flac(
                &[
                    ("TITLE", "С картинкой"),
                    ("ARTIST", "A"),
                    ("ALBUM", "С обложкой"),
                    ("ALBUMARTIST", "A"),
                    ("TRACKNUMBER", "2"),
                ],
                Some(picture.as_slice()),
                1,
            ),
        );
        put(
            music,
            "B/01.flac",
            &track("Голый", "B", "Без обложки", "B", 1),
        );
    });
    let list = server
        .call("getAlbumList2", "type=alphabeticalByName&size=10")
        .await;
    let albums = list["albumList2"]["album"].as_array().unwrap();
    let with = albums.iter().find(|a| a["name"] == "Без обложки").unwrap();
    assert!(with.get("coverArt").is_none());
    let album = albums.iter().find(|a| a["name"] == "С обложкой").unwrap();
    let album_cover = album["coverArt"].as_str().unwrap().to_owned();
    assert!(album_cover.starts_with("al-"));

    let tracks = server
        .call("getAlbum", &format!("id={}", album["id"].as_str().unwrap()))
        .await;
    let songs = tracks["album"]["song"].as_array().unwrap();
    assert_eq!(
        songs[0]["coverArt"],
        album_cover.as_str(),
        "трек без картинки — обложка альбома"
    );
    assert!(songs[1]["coverArt"].as_str().unwrap().starts_with("mf-"));

    // Уменьшение с сохранением пропорций, в JPEG.
    let (status, kind, body) = server
        .raw("getCoverArt", &format!("id={album_cover}&size=300"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kind.as_deref(), Some("image/jpeg"));
    let small = image::load_from_memory(&body).unwrap();
    assert_eq!((small.width(), small.height()), (300, 240));
    // Повторный запрос — из кэша, те же байты.
    assert_eq!(
        server
            .raw("getCoverArt", &format!("id={album_cover}&size=300"))
            .await
            .2,
        body
    );

    // Без размера — исходная картинка как есть.
    let (_, kind, original) = server
        .raw("getCoverArt", &format!("id={album_cover}"))
        .await;
    assert_eq!(kind.as_deref(), Some("image/png"));
    assert_eq!(original, picture);

    // Хвост Navidrome, обложка трека без картинки, исполнитель, голый идентификатор.
    for id in [
        format!("{album_cover}_6650b5a1"),
        format!("mf-{}", own_id("track", "A/01.flac")),
        format!("ar-{}", own_id("artist", "a")),
        own_id("track", "A/02.flac"),
    ] {
        let (status, kind, _) = server.raw("getCoverArt", &format!("id={id}&size=64")).await;
        assert_eq!(status, StatusCode::OK, "{id}");
        assert_eq!(kind.as_deref(), Some("image/jpeg"), "{id}");
    }

    // Нет картинки или неизвестный идентификатор — 404.
    let bare = own_id("track", "B/01.flac");
    for id in [
        format!("mf-{bare}"),
        "al-nope".to_owned(),
        "nope".to_owned(),
    ] {
        assert_eq!(
            server.raw("getCoverArt", &format!("id={id}")).await.0,
            StatusCode::NOT_FOUND,
            "{id}"
        );
    }
}

/// Обзор по папкам, пустые радио и подкасты, ответ в XML — то, что спрашивает Amperfy.
#[tokio::test]
async fn folders_radio_podcasts_and_xml_for_apps() {
    let server = Server::new(library_of_four);
    let indexes = server.call("getIndexes", "musicFolderId=1").await;
    let index = &indexes["indexes"]["index"];
    let first = index
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|i| i["artist"].as_array().unwrap())
        .find(|a| a["name"] == "Каста")
        .expect("Каста в указателе")
        .clone();
    assert!(indexes["indexes"]["lastModified"].as_i64().is_some());

    let artist_dir = server
        .call(
            "getMusicDirectory",
            &format!("id={}", first["id"].as_str().unwrap()),
        )
        .await;
    let dir = &artist_dir["directory"];
    assert_eq!(dir["name"], "Каста");
    let album = &dir["child"][0];
    assert_eq!(album["isDir"], true);
    assert_eq!(album["title"], "Альфа");
    assert_eq!(album["parent"], first["id"]);

    let album_dir = server
        .call(
            "getMusicDirectory",
            &format!("id={}", album["id"].as_str().unwrap()),
        )
        .await;
    let dir = &album_dir["directory"];
    assert_eq!(dir["name"], "Альфа");
    assert_eq!(dir["parent"], first["id"]);
    assert_eq!(dir["child"][0]["title"], "Четыре");
    assert_eq!(dir["child"][0]["isDir"], false);
    assert_eq!(server.error("getMusicDirectory", "id=nope").await, 70);

    for (method, key) in [
        ("getInternetRadioStations", "internetRadioStations"),
        ("getPodcasts", "podcasts"),
        ("getNewestPodcasts", "newestPodcasts"),
    ] {
        let answer = server.call(method, "").await;
        assert!(answer[key].is_object(), "{method}: {answer}");
    }

    // Тот же альбом в XML: без f=json ответ — XML с атрибутами и вложенными песнями.
    let salt = "8899aabbccddeeff";
    let uri = format!(
        "/rest/getAlbum.view?u={USER}&t={}&s={salt}&v=1.16.1&c=Amperfy&id={}",
        token(PASSWORD, salt),
        album["id"].as_str().unwrap()
    );
    let response = server
        .app
        .clone()
        .router()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/xml; charset=utf-8"
    );
    let xml = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(xml.contains(r#"<album "#), "{xml}");
    assert!(xml.contains(r#"name="Альфа""#), "{xml}");
    assert!(
        xml.contains(r#"<song "#) && xml.contains(r#"title="Четыре""#),
        "{xml}"
    );
    assert!(xml.contains(r#"year="1999""#), "{xml}");
}

/// Выравнивание громкости из тегов `REPLAYGAIN_*` — в `replayGain` трека; без тегов поля нет.
#[tokio::test]
async fn replay_gain_from_tags() {
    let server = Server::new(|music| {
        put(
            music,
            "g/1.flac",
            &flac(
                &[
                    ("TITLE", "Громкий"),
                    ("ARTIST", "Тест"),
                    ("ALBUM", "Громкость"),
                    ("REPLAYGAIN_TRACK_GAIN", "-7.23 dB"),
                    ("REPLAYGAIN_TRACK_PEAK", "0.988"),
                    ("REPLAYGAIN_ALBUM_GAIN", "-6,5 dB"),
                    ("REPLAYGAIN_ALBUM_PEAK", "не число"),
                ],
                None,
                1,
            ),
        );
        put(
            music,
            "g/2.flac",
            &track("Тихий", "Тест", "Громкость", "Тест", 2),
        );
        // R128 (как у Opus): −512/256 + 5 = 3 дБ, как считает Navidrome.
        put(
            music,
            "g/3.flac",
            &flac(
                &[
                    ("TITLE", "R128"),
                    ("ARTIST", "Тест"),
                    ("ALBUM", "Громкость"),
                    ("R128_TRACK_GAIN", "-512"),
                    ("R128_ALBUM_GAIN", "0"),
                ],
                None,
                1,
            ),
        );
    });
    let album_id = server
        .app
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT id FROM albums WHERE name = 'Громкость'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    let album = server.call("getAlbum", &format!("id={album_id}")).await;
    let songs = album["album"]["song"].as_array().unwrap();
    let loud = songs.iter().find(|s| s["title"] == "Громкий").unwrap();
    assert_eq!(
        loud["replayGain"],
        serde_json::json!({ "trackGain": -7.23, "trackPeak": 0.988, "albumGain": -6.5 })
    );
    let quiet = songs.iter().find(|s| s["title"] == "Тихий").unwrap();
    assert!(quiet.get("replayGain").is_none(), "{quiet}");
    let r128 = songs.iter().find(|s| s["title"] == "R128").unwrap();
    assert_eq!(
        r128["replayGain"],
        serde_json::json!({ "trackGain": 3.0, "albumGain": 5.0 })
    );
}
