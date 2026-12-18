//! Личное: отметки, оценки, прослушивания, плейлисты — у каждого пользователя своё.

mod support;

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::{App, Config, users};
use serde_json::Value;
use support::{put, track};
use tower::ServiceExt;

const VIK: &str = "vik";
const OTHER: &str = "other";
const PASSWORD: &str = "пароль";

struct Server {
    dir: tempfile::TempDir,
    app: App,
}

fn auth(user: &str) -> String {
    let salt = "0123456789abcdef";
    format!(
        "u={user}&t={}&s={salt}&v=1.16.1&c=podkassetnik&f=json",
        token(PASSWORD, salt)
    )
}

impl Server {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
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
        put(
            &music,
            "B/1.flac",
            &track("B1", "Бета", "Альбом Б", "Бета", 1),
        );
        put(
            &music,
            "C/1.flac",
            &track("C1", "Гамма", "Альбом В", "Гамма", 1),
        );
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        for name in [VIK, OTHER] {
            app.db
                .with(|c| users::create(c, &key, name, PASSWORD).map(|_| ()))
                .unwrap();
        }
        library::scan(&app.db, &app.library).unwrap();
        Self { dir, app }
    }

    fn scan(&self) {
        library::scan(&self.app.db, &self.app.library).unwrap();
    }

    async fn send(&self, request: Request<Body>) -> Value {
        let response = self.app.clone().router().oneshot(request).await.unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()["subsonic-response"].clone()
    }

    /// GET от имени пользователя; тело без конверта.
    async fn get(&self, user: &str, method: &str, query: &str) -> Value {
        self.send(
            Request::get(format!("/rest/{method}.view?{}&{query}", auth(user)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn ok(&self, user: &str, method: &str, query: &str) -> Value {
        let value = self.get(user, method, query).await;
        assert_eq!(value["status"], "ok", "{method}?{query}: {value}");
        value
    }

    async fn code(&self, user: &str, method: &str, query: &str) -> u64 {
        let value = self.get(user, method, query).await;
        assert_eq!(value["status"], "failed", "{method}?{query}: {value}");
        value["error"]["code"].as_u64().unwrap()
    }

    /// POST с формой, как у сайта для плейлистов.
    async fn post(&self, user: &str, method: &str, form: &str) -> Value {
        self.send(
            Request::post(format!("/rest/{method}.view"))
                .header(
                    header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded;charset=UTF-8",
                )
                .body(Body::from(format!("{}&{form}", auth(user))))
                .unwrap(),
        )
        .await
    }
}

fn track_id(path: &str) -> String {
    own_id("track", path)
}

fn titles(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|a| {
            a.iter()
                .map(|t| t["title"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn album_names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn star_and_unstar_per_user() {
    let s = Server::new();
    let a1 = track_id("A/1.flac");
    let album_a = s.ok(VIK, "getSong", &format!("id={a1}")).await["song"]["albumId"]
        .as_str()
        .unwrap()
        .to_owned();
    let artist_a = own_id("artist", "альфа");

    s.ok(
        VIK,
        "star",
        &format!("id={a1}&albumId={album_a}&artistId={artist_a}"),
    )
    .await;
    let song = s.ok(VIK, "getSong", &format!("id={a1}")).await;
    assert!(song["song"]["starred"].as_str().unwrap().ends_with('Z'));
    let album = s.ok(VIK, "getAlbum", &format!("id={album_a}")).await;
    assert!(album["album"]["starred"].is_string());
    assert!(
        album["album"]["song"][1].get("starred").is_none(),
        "отметка альбома не трогает треки"
    );
    assert!(
        s.ok(VIK, "getArtist", &format!("id={artist_a}")).await["artist"]["starred"].is_string()
    );

    let starred = s.ok(VIK, "getStarred2", "").await;
    assert_eq!(titles(&starred["starred2"]["song"]), ["A1"]);
    assert_eq!(album_names(&starred["starred2"]["album"]), ["Альбом А"]);
    assert_eq!(starred["starred2"]["artist"][0]["name"], "Альфа");

    // У другого пользователя ничего не отмечено.
    assert!(
        s.ok(OTHER, "getSong", &format!("id={a1}")).await["song"]
            .get("starred")
            .is_none()
    );
    let theirs = s.ok(OTHER, "getStarred2", "").await;
    assert_eq!(theirs["starred2"]["song"], serde_json::json!([]));

    // Отмеченные альбомы как порядок списка.
    let list = s.ok(VIK, "getAlbumList2", "type=starred").await;
    assert_eq!(album_names(&list["albumList2"]["album"]), ["Альбом А"]);

    s.ok(VIK, "unstar", &format!("id={a1}")).await;
    assert!(
        s.ok(VIK, "getSong", &format!("id={a1}")).await["song"]
            .get("starred")
            .is_none()
    );

    // id, указывающий на альбом, отмечает альбом.
    let album_b = s
        .ok(VIK, "getSong", &format!("id={}", track_id("B/1.flac")))
        .await["song"]["albumId"]
        .as_str()
        .unwrap()
        .to_owned();
    s.ok(VIK, "star", &format!("id={album_b}")).await;
    assert!(s.ok(VIK, "getAlbum", &format!("id={album_b}")).await["album"]["starred"].is_string());

    // Неизвестный среди известных — 70, и ничего не отмечено; без идентификаторов — 10.
    let b1 = track_id("B/1.flac");
    assert_eq!(s.code(VIK, "star", &format!("id={b1}&id=nope")).await, 70);
    assert!(
        s.ok(VIK, "getSong", &format!("id={b1}")).await["song"]
            .get("starred")
            .is_none()
    );
    assert_eq!(s.code(VIK, "star", "").await, 10);
}

#[tokio::test]
async fn starred_track_hides_while_its_file_is_missing() {
    let s = Server::new();
    let c1 = track_id("C/1.flac");
    s.ok(VIK, "star", &format!("id={c1}")).await;
    let path = s.dir.path().join("music/C/1.flac");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    s.scan();
    assert_eq!(
        titles(&s.ok(VIK, "getStarred2", "").await["starred2"]["song"]),
        Vec::<String>::new()
    );
    std::fs::write(&path, bytes).unwrap();
    s.scan();
    assert_eq!(
        titles(&s.ok(VIK, "getStarred2", "").await["starred2"]["song"]),
        ["C1"]
    );
}

#[tokio::test]
async fn ratings() {
    let s = Server::new();
    let a1 = track_id("A/1.flac");
    s.ok(VIK, "setRating", &format!("id={a1}&rating=1")).await;
    assert_eq!(
        s.ok(VIK, "getSong", &format!("id={a1}")).await["song"]["userRating"],
        1
    );
    let album = s
        .ok(VIK, "getSong", &format!("id={}", track_id("B/1.flac")))
        .await["song"]["albumId"]
        .as_str()
        .unwrap()
        .to_owned();
    s.ok(VIK, "setRating", &format!("id={album}&rating=5"))
        .await;
    let highest = s.ok(VIK, "getAlbumList2", "type=highest").await;
    assert_eq!(album_names(&highest["albumList2"]["album"]), ["Альбом Б"]);

    s.ok(VIK, "setRating", &format!("id={a1}&rating=0")).await;
    assert!(
        s.ok(VIK, "getSong", &format!("id={a1}")).await["song"]
            .get("userRating")
            .is_none()
    );
    for bad in ["6", "-1", "abc", ""] {
        assert_eq!(
            s.code(VIK, "setRating", &format!("id={a1}&rating={bad}"))
                .await,
            10,
            "{bad}"
        );
    }
    assert_eq!(s.code(VIK, "setRating", "id=nope&rating=3").await, 70);
}

#[tokio::test]
async fn scrobbles_count_plays_and_order_albums() {
    let s = Server::new();
    let (a1, a2, b1) = (
        track_id("A/1.flac"),
        track_id("A/2.flac"),
        track_id("B/1.flac"),
    );
    for id in [&a1, &a2, &a1] {
        s.ok(VIK, "scrobble", &format!("id={id}&submission=true"))
            .await;
    }
    // Время из параметра — в миллисекундах; это прослушивание самое позднее.
    s.ok(VIK, "scrobble", &format!("id={b1}&time=1893456000000"))
        .await;
    // «Сейчас играет» ничего не копит.
    s.ok(VIK, "scrobble", &format!("id={b1}&submission=false"))
        .await;

    let song = s.ok(VIK, "getSong", &format!("id={a1}")).await;
    assert_eq!(song["song"]["playCount"], 2);
    assert!(song["song"]["played"].is_string());
    let b = s.ok(VIK, "getSong", &format!("id={b1}")).await;
    assert_eq!(b["song"]["playCount"], 1);
    assert_eq!(b["song"]["played"], "2030-01-01T00:00:00.000Z");

    let frequent = s.ok(VIK, "getAlbumList2", "type=frequent").await;
    assert_eq!(
        album_names(&frequent["albumList2"]["album"]),
        ["Альбом А", "Альбом Б"]
    );
    assert_eq!(frequent["albumList2"]["album"][0]["playCount"], 3);
    let recent = s.ok(VIK, "getAlbumList2", "type=recent").await;
    assert_eq!(
        album_names(&recent["albumList2"]["album"]),
        ["Альбом Б", "Альбом А"]
    );
    let artist = s
        .ok(
            VIK,
            "getArtist",
            &format!("id={}", own_id("artist", "альфа")),
        )
        .await;
    assert_eq!(artist["artist"]["playCount"], 3);

    // У другого — пусто.
    let theirs = s.ok(OTHER, "getAlbumList2", "type=frequent").await;
    assert_eq!(theirs["albumList2"]["album"], serde_json::json!([]));

    assert_eq!(s.code(VIK, "scrobble", "id=nope").await, 70);
    assert_eq!(s.code(VIK, "scrobble", "").await, 10);
}

async fn entries(s: &Server, user: &str, id: &str) -> Vec<String> {
    titles(&s.ok(user, "getPlaylist", &format!("id={id}")).await["playlist"]["entry"])
}

#[tokio::test]
async fn playlists_create_replace_edit_delete() {
    let s = Server::new();
    let (a1, b1, c1) = (
        track_id("A/1.flac"),
        track_id("B/1.flac"),
        track_id("C/1.flac"),
    );

    let created = s
        .post(
            VIK,
            "createPlaylist",
            &format!("name=%D0%9C%D0%BE%D0%B9&songId={a1}&songId={b1}&songId={a1}&songId=nope"),
        )
        .await;
    assert_eq!(created["status"], "ok", "{created}");
    let id = created["playlist"]["id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 22);
    assert_eq!(created["playlist"]["name"], "Мой");
    assert_eq!(created["playlist"]["owner"], VIK);
    assert_eq!(created["playlist"]["public"], false);
    assert_eq!(created["playlist"]["readonly"], false);
    assert_eq!(created["playlist"]["songCount"], 3);
    assert_eq!(
        titles(&created["playlist"]["entry"]),
        ["A1", "B1", "A1"],
        "повторы сохраняются, неизвестный пропущен"
    );

    let list = s.ok(VIK, "getPlaylists", "").await;
    assert_eq!(list["playlists"]["playlist"][0]["id"], id.as_str());
    assert!(list["playlists"]["playlist"][0]["changed"].is_string());

    // Замена состава; пустой список состав не меняет.
    let replaced = s
        .post(
            VIK,
            "createPlaylist",
            &format!("playlistId={id}&songId={c1}&songId={a1}"),
        )
        .await;
    assert_eq!(replaced["status"], "ok");
    assert_eq!(entries(&s, VIK, &id).await, ["C1", "A1"]);
    s.post(VIK, "createPlaylist", &format!("playlistId={id}"))
        .await;
    assert_eq!(entries(&s, VIK, &id).await, ["C1", "A1"]);

    // Убрать номер 0 и дописать два трека; переименовать.
    let updated = s
        .post(
            VIK,
            "updatePlaylist",
            &format!(
                "playlistId={id}&songIndexToRemove=0&songIdToAdd={b1}&songIdToAdd={b1}&name=Renamed"
            ),
        )
        .await;
    assert_eq!(updated["status"], "ok", "{updated}");
    assert_eq!(entries(&s, VIK, &id).await, ["A1", "B1", "B1"]);
    assert_eq!(
        s.ok(VIK, "getPlaylist", &format!("id={id}")).await["playlist"]["name"],
        "Renamed"
    );

    // Закрытый плейлист чужому не виден; общий — виден, но менять нельзя.
    assert_eq!(
        s.ok(OTHER, "getPlaylists", "").await["playlists"]["playlist"],
        serde_json::json!([])
    );
    assert_eq!(s.code(OTHER, "getPlaylist", &format!("id={id}")).await, 70);
    s.post(
        VIK,
        "updatePlaylist",
        &format!("playlistId={id}&public=true"),
    )
    .await;
    assert_eq!(
        s.ok(OTHER, "getPlaylists", "").await["playlists"]["playlist"][0]["owner"],
        VIK
    );
    assert_eq!(entries(&s, OTHER, &id).await, ["A1", "B1", "B1"]);
    let foreign = s
        .post(
            OTHER,
            "updatePlaylist",
            &format!("playlistId={id}&name=Взлом"),
        )
        .await;
    assert_eq!(foreign["error"]["code"], 50);
    assert_eq!(
        s.post(OTHER, "deletePlaylist", &format!("id={id}")).await["error"]["code"],
        50
    );
    assert_eq!(
        s.post(
            OTHER,
            "createPlaylist",
            &format!("playlistId={id}&songId={c1}")
        )
        .await["error"]["code"],
        50
    );
    assert_eq!(
        s.ok(VIK, "getPlaylist", &format!("id={id}")).await["playlist"]["name"],
        "Renamed"
    );

    // Удаление.
    assert_eq!(
        s.post(VIK, "deletePlaylist", &format!("id={id}")).await["status"],
        "ok"
    );
    assert_eq!(s.code(VIK, "getPlaylist", &format!("id={id}")).await, 70);
    assert_eq!(
        s.post(VIK, "deletePlaylist", &format!("id={id}")).await["error"]["code"],
        70
    );
    assert_eq!(
        s.post(VIK, "createPlaylist", "songId=x").await["error"]["code"],
        10
    );
}

#[tokio::test]
async fn missing_tracks_do_not_shift_playlist_indexes() {
    let s = Server::new();
    let (a1, b1, c1) = (
        track_id("A/1.flac"),
        track_id("B/1.flac"),
        track_id("C/1.flac"),
    );
    let created = s
        .post(
            VIK,
            "createPlaylist",
            &format!("name=P&songId={a1}&songId={b1}&songId={c1}"),
        )
        .await;
    let id = created["playlist"]["id"].as_str().unwrap().to_owned();

    let path = s.dir.path().join("music/B/1.flac");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    s.scan();
    assert_eq!(entries(&s, VIK, &id).await, ["A1", "C1"]);
    assert_eq!(
        s.ok(VIK, "getPlaylist", &format!("id={id}")).await["playlist"]["songCount"],
        2
    );

    // Номер 1 по показанному списку — это C1, а не пропавший B1.
    s.post(
        VIK,
        "updatePlaylist",
        &format!("playlistId={id}&songIndexToRemove=1"),
    )
    .await;
    assert_eq!(entries(&s, VIK, &id).await, ["A1"]);

    std::fs::write(&path, bytes).unwrap();
    s.scan();
    assert_eq!(
        entries(&s, VIK, &id).await,
        ["A1", "B1"],
        "вернувшийся трек на своём месте"
    );
}

/// Очередь между устройствами: у каждого своя, повторы и номер текущего сохраняются,
/// пропавший трек пропускается, пустой список очищает очередь.
#[tokio::test]
async fn play_queue_by_id_and_by_index() {
    let server = Server::new();
    let a1 = own_id("track", "A/1.flac");
    let a2 = own_id("track", "A/2.flac");
    let b1 = own_id("track", "B/1.flac");
    let c1 = own_id("track", "C/1.flac");

    // Пока ничего не сохранено — пустой ответ.
    let empty = server.ok(VIK, "getPlayQueue", "").await;
    assert!(empty.get("playQueue").is_none(), "{empty}");

    // По номеру: трек A1 стоит дважды, текущий — второе вхождение.
    server
        .ok(
            VIK,
            "savePlayQueueByIndex",
            &format!("id={a1}&id={b1}&id={a1}&id={c1}&currentIndex=2&position=61500"),
        )
        .await;
    let queue = &server.ok(VIK, "getPlayQueueByIndex", "").await["playQueueByIndex"];
    let ids: Vec<&str> = queue["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [a1.as_str(), b1.as_str(), a1.as_str(), c1.as_str()]);
    assert_eq!(queue["currentIndex"], 2);
    assert_eq!(queue["position"], 61500);
    assert_eq!(queue["username"], VIK);
    assert_eq!(queue["changedBy"], "podkassetnik");
    // Старый вид отдаёт текущий трек идентификатором.
    let old = &server.ok(VIK, "getPlayQueue", "").await["playQueue"];
    assert_eq!(old["current"], a1.as_str());
    assert_eq!(old["entry"].as_array().unwrap().len(), 4);

    // У другого пользователя своя очередь.
    assert!(
        server
            .ok(OTHER, "getPlayQueue", "")
            .await
            .get("playQueue")
            .is_none()
    );

    // По идентификатору: текущий — первое вхождение.
    server
        .ok(
            OTHER,
            "savePlayQueue",
            &format!("id={b1}&id={a2}&current={a2}&position=1000"),
        )
        .await;
    let other = &server.ok(OTHER, "getPlayQueueByIndex", "").await["playQueueByIndex"];
    assert_eq!(other["currentIndex"], 1);

    // Пропал текущий трек — очередь без него, позиция с начала, текущий — первый.
    std::fs::remove_file(server.dir.path().join("music/A/2.flac")).unwrap();
    server.scan();
    let other = &server.ok(OTHER, "getPlayQueueByIndex", "").await["playQueueByIndex"];
    assert_eq!(other["entry"].as_array().unwrap().len(), 1);
    assert_eq!(other["currentIndex"], 0);
    assert_eq!(other["position"], 0);

    // Неверный номер — ошибка 10; пустой список очищает.
    assert_eq!(
        server
            .code(
                VIK,
                "savePlayQueueByIndex",
                &format!("id={a1}&currentIndex=5")
            )
            .await,
        10
    );
    server.ok(VIK, "savePlayQueue", "").await;
    assert!(
        server
            .ok(VIK, "getPlayQueue", "")
            .await
            .get("playQueue")
            .is_none()
    );
}
