//! Перенос из Navidrome на синтетической базе: соответствие записей, слитый альбом,
//! пропуск чужих пользователей и умных плейлистов, плейлист из файла с путём, ссылки
//! «Поделиться» с теми же адресами, повтор без удвоения, пробный запуск.

mod support;

use std::path::PathBuf;

use podkassetnik_server::db::Db;
use podkassetnik_server::{App, Config, library, migrate, users};
use support::{NavFixture, put, track};

struct Env {
    _dir: tempfile::TempDir,
    app: App,
    nav: PathBuf,
    tmp: PathBuf,
}

const T_A: &str = "trackA0000000000000000";
const T_B: &str = "trackB0000000000000000";
const T_G: &str = "trackG0000000000000000";
const GONE: &str = "gone000000000000000000";

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    put(
        &music,
        "2rbina/a.flac",
        &track("a", "2rbina 2rista", "Nuclear Rap", "2rbina 2rista", 1),
    );
    put(
        &music,
        "2rbina/b.flac",
        &track("b", "2rbina 2rista", "Nuclear Rap", "2rbina 2rista", 2),
    );
    put(
        &music,
        "GUF/g.flac",
        &track("g", "GUF", "Город дорог", "GUF", 1),
    );
    let nav = dir.path().join("navidrome").join("navidrome.db");
    std::fs::create_dir_all(nav.parent().unwrap()).unwrap();
    let t = "2026-01-01 00:00:00+00:00";
    NavFixture {
        tracks: vec![
            (T_A, "2rbina/a.flac", "albumOne00000000000000", t, false),
            (T_B, "2rbina/b.flac", "albumTwo00000000000000", t, false),
            (T_G, "GUF/g.flac", "albumGUF00000000000000", t, false),
        ],
        albums: vec![
            ("albumOne00000000000000", t),
            ("albumTwo00000000000000", t),
            ("albumGUF00000000000000", t),
        ],
        artists: vec![("artistGUF0000000000000", "GUF", false)],
    }
    .write(&nav);
    let config = Config {
        data_dir: dir.path().join("data"),
        music_dir: music,
        navidrome_db: Some(nav.clone()),
        ..Config::default()
    };
    let app = App::open(&config).unwrap();
    library::scan(&app.db, &app.library).unwrap();
    let key = app.key.clone();
    app.db
        .with(|c| users::create(c, &key, "ListenerBeta", "пароль").map(|_| ()))
        .unwrap();

    // Личное Navidrome дописывается после сканирования: исполнитель-двойник с другим id
    // находится только по имени, как бывает после пересборки базы Navidrome.
    let conn = rusqlite::Connection::open(&nav).unwrap();
    conn.execute_batch(
        "INSERT INTO artist VALUES ('artistGhost00000000000', 'guf', 0);
         CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT);
         INSERT INTO user VALUES ('u1', 'listenerbeta'), ('u2', 'listeneralpha');
         CREATE TABLE annotation (user_id TEXT, item_id TEXT, item_type TEXT, play_count INTEGER,
             play_date DATETIME, rating INTEGER, starred BOOL, starred_at DATETIME, rated_at DATETIME);
         INSERT INTO annotation VALUES
           ('u1', 'trackA0000000000000000', 'media_file', 3, '2026-11-02 08:00:00.250000000+00:00', 0, 1,
            '2026-11-01 10:00:00.500000000+00:00', NULL),
           ('u1', 'gone000000000000000000', 'media_file', 7, NULL, 0, 1, '2026-11-01 10:00:00+00:00', NULL),
           ('u1', 'albumOne00000000000000', 'album', 2, '2026-11-01 00:00:00+00:00', 0, 0, NULL, NULL),
           ('u1', 'albumTwo00000000000000', 'album', 2, '2026-11-03 00:00:00+00:00', 0, 1,
            '2026-10-01 00:00:00+00:00', NULL),
           ('u1', 'artistGhost00000000000', 'artist', 5, NULL, 4, 0, NULL, NULL),
           ('u2', 'trackA0000000000000000', 'media_file', 1, NULL, 0, 0, NULL, NULL);
         CREATE TABLE library (id INTEGER PRIMARY KEY, path TEXT);
         INSERT INTO library VALUES (1, '/music');
         CREATE TABLE playlist (id TEXT PRIMARY KEY, name TEXT, comment TEXT, public BOOL,
             created_at DATETIME, updated_at DATETIME, owner_id TEXT, rules TEXT, path TEXT);
         INSERT INTO playlist VALUES
           ('plYandex00000000000000', 'Яндекс', '', 0, '2026-10-01 00:00:00+00:00',
            '2026-11-01 00:00:00+00:00', 'u1', NULL, '/music/Яндекс/Мне нравится.m3u'),
           ('plSmart000000000000000', 'Умный', '', 0, '2026-10-01 00:00:00+00:00',
            '2026-10-01 00:00:00+00:00', 'u1', '{\"all\":[{\"is\":{\"loved\":true}}]}', '');
         CREATE TABLE share (id TEXT PRIMARY KEY, expires_at DATETIME, last_visited_at DATETIME,
             resource_ids TEXT, created_at DATETIME, updated_at DATETIME, user_id TEXT,
             downloadable BOOL, description TEXT, resource_type TEXT, contents TEXT, format TEXT,
             max_bit_rate INTEGER, visit_count INTEGER);
         INSERT INTO share VALUES
           ('shAlbum', '2027-01-01 00:00:00+00:00', '2026-11-05 00:00:00+00:00', 'albumOne00000000000000',
            '2026-11-01 00:00:00+00:00', NULL, 'u1', 0, 'Альбом', 'album', '', '', 0, 4),
           ('shSongs', NULL, NULL, 'trackA0000000000000000,gone000000000000000000,trackB0000000000000000',
            '2026-11-02 00:00:00+00:00', NULL, 'u1', 0, '', 'media_file', '', '', 0, 0),
           ('shList', NULL, NULL, 'plYandex00000000000000',
            '2026-11-03 00:00:00+00:00', NULL, 'u1', 0, '', 'playlist', '', '', 0, 0),
           ('shGone', NULL, NULL, 'gone000000000000000000',
            '2026-11-04 00:00:00+00:00', NULL, 'u1', 0, '', 'media_file', '', '', 0, 0),
           ('shOther', NULL, NULL, 'trackG0000000000000000',
            '2026-11-04 00:00:00+00:00', NULL, 'u2', 0, '', 'media_file', '', '', 0, 0);
         CREATE TABLE playlist_tracks (id INTEGER, playlist_id TEXT, media_file_id TEXT);
         INSERT INTO playlist_tracks VALUES
           (1, 'plYandex00000000000000', 'trackB0000000000000000'),
           (2, 'plYandex00000000000000', 'gone000000000000000000'),
           (3, 'plYandex00000000000000', 'trackA0000000000000000');",
    )
    .unwrap();
    drop(conn);
    let tmp = dir.path().join("data").join("tmp");
    Env {
        _dir: dir,
        app,
        nav,
        tmp,
    }
}

type Row = (Option<String>, i64, i64, Option<String>);

fn note(db: &Db, kind: &str, id: &str) -> Option<Row> {
    db.with(|c| {
        use rusqlite::OptionalExtension;
        Ok(c.query_row(
            "SELECT starred_at, rating, play_count, played_at FROM annotations
             WHERE kind = ?1 AND item_id = ?2",
            [kind, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
    })
    .unwrap()
}

fn count(db: &Db, table: &str) -> i64 {
    db.with(|c| Ok(c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?))
        .unwrap()
}

fn merged_album(db: &Db) -> String {
    db.with(|c| {
        Ok(
            c.query_row("SELECT album_id FROM tracks WHERE id = ?1", [T_B], |r| {
                r.get(0)
            })?,
        )
    })
    .unwrap()
}

#[test]
fn dry_run_reports_and_writes_nothing() {
    let env = env();
    let report = migrate::import(&env.app.db, &env.nav, &env.tmp, true, None).unwrap();
    assert!(report.contains("ничего не записано"), "{report}");
    assert!(
        report.contains(
            "listenerbeta → ListenerBeta: отметок треков 1, альбомов 2, исполнителей 1; не нашлось в библиотеке 1"
        ),
        "{report}"
    );
    assert!(
        report.contains(
            "listeneralpha: такого пользователя на сервере нет, ничего не перенесено \
             (нашлось бы отметок треков 1, альбомов 0, исполнителей 0; нет в библиотеке 0)"
        ),
        "{report}"
    );
    assert!(
        report.contains("плейлист «Яндекс» — треков 2 из 3"),
        "{report}"
    );
    assert!(
        report.contains("плейлист «Умный» — умный, пропущен"),
        "{report}"
    );
    assert!(
        report.contains("ссылка «Поделиться» shAlbum — Альбом"),
        "{report}"
    );
    assert!(
        report.contains("ссылка «Поделиться» shGone — нечего показать в библиотеке, пропущена"),
        "{report}"
    );
    assert!(
        report.contains("ссылка «Поделиться» shOther — пропущена"),
        "{report}"
    );
    assert_eq!(count(&env.app.db, "annotations"), 0);
    assert_eq!(count(&env.app.db, "playlists"), 0);
    assert_eq!(count(&env.app.db, "shares"), 0);
    assert!(
        std::fs::read_dir(&env.tmp).unwrap().next().is_none(),
        "копия базы Navidrome убрана"
    );
}

#[test]
fn imports_notes_merges_albums_and_repeats_without_doubling() {
    let env = env();
    for _ in 0..2 {
        migrate::import(&env.app.db, &env.nav, &env.tmp, false, None).unwrap();
        let db = &env.app.db;
        assert_eq!(
            note(db, "track", T_A),
            Some((
                Some("2026-11-01T10:00:00.500Z".into()),
                0,
                3,
                Some("2026-11-02T08:00:00.250Z".into())
            ))
        );
        assert_eq!(note(db, "track", GONE), None, "трека нет в библиотеке");
        assert_eq!(
            note(db, "album", &merged_album(db)),
            Some((
                Some("2026-10-01T00:00:00.000Z".into()),
                0,
                4,
                Some("2026-11-03T00:00:00.000Z".into())
            )),
            "два альбома Navidrome — один наш: счётчики сложены"
        );
        let guf: String = db
            .with(|c| {
                Ok(
                    c.query_row("SELECT id FROM artists WHERE name = 'GUF'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(
            note(db, "artist", &guf),
            Some((None, 4, 5, None)),
            "по имени"
        );
        assert_eq!(count(db, "annotations"), 3, "у listeneralpha на сервере ничего");

        let (owner, name, created): (String, String, String) = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT u.name, p.name, p.created_at FROM playlists p JOIN users u ON u.id = p.owner_id
                     WHERE p.id = 'plYandex00000000000000'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            (owner.as_str(), name.as_str(), created.as_str()),
            ("ListenerBeta", "Яндекс", "2026-10-01T00:00:00.000Z")
        );
        let order: Vec<String> = db
            .with(|c| {
                let mut s = c.prepare(
                    "SELECT track_id FROM playlist_tracks WHERE playlist_id = 'plYandex00000000000000'
                     ORDER BY position",
                )?;
                Ok(s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(order, [T_B, T_A]);
        assert_eq!(count(db, "playlists"), 1, "умный не перенесён");
        let path: Option<String> = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT path FROM playlists WHERE id = 'plYandex00000000000000'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            path.as_deref(),
            Some("Яндекс/Мне нравится.m3u"),
            "сканер продолжит синхронизацию"
        );

        assert_eq!(
            count(db, "shares"),
            3,
            "без треков и чужая ссылка не перенесены"
        );
        let shares: Vec<(String, String, i64, Option<String>, i64, String)> = db
            .with(|c| {
                let mut s = c.prepare(
                    "SELECT s.id, s.description, s.expires_ms, s.last_visited_at, s.visit_count,
                            (SELECT group_concat(kind || ':' || item_id, ' ') FROM
                                (SELECT kind, item_id FROM share_items WHERE share_id = s.id ORDER BY position))
                     FROM shares s ORDER BY s.created_at",
                )?;
                Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        let album = merged_album(db);
        assert_eq!(
            shares,
            [
                (
                    "shAlbum".into(),
                    "Альбом".into(),
                    1_798_761_600_000,
                    Some("2026-11-05T00:00:00.000Z".into()),
                    4,
                    format!("album:{album}")
                ),
                (
                    "shSongs".into(),
                    "".into(),
                    253_402_300_799_000,
                    None,
                    0,
                    format!("track:{T_A} track:{T_B}")
                ),
                (
                    "shList".into(),
                    "".into(),
                    253_402_300_799_000,
                    None,
                    0,
                    format!("track:{T_B} track:{T_A}")
                ),
            ]
        );
    }
}

#[test]
fn one_user_is_imported_without_touching_others() {
    let env = env();
    let db = &env.app.db;
    let key = env.app.key.clone();
    db.with(|c| users::create(c, &key, "ListenerAlpha", "пароль").map(|_| ()))
        .unwrap();
    // У ListenerBeta на сервере уже своё: перенос только для listeneralpha это не трогает.
    db.with(|c| {
        Ok(c.execute(
            "INSERT INTO annotations (user_id, kind, item_id, starred_at, rating, play_count, played_at)
             SELECT id, 'track', ?1, NULL, 0, 42, NULL FROM users WHERE name = 'ListenerBeta'",
            [T_A],
        )?)
    })
    .unwrap();

    let report = migrate::import(db, &env.nav, &env.tmp, false, Some("LISTENERALPHA")).unwrap();
    assert!(
        report.contains("listeneralpha → ListenerAlpha: отметок треков 1, альбомов 0, исполнителей 0"),
        "{report}"
    );
    assert!(!report.contains("listenerbeta"), "{report}");
    let plays: Vec<(String, i64)> = db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT u.name, a.play_count FROM annotations a JOIN users u ON u.id = a.user_id
                 ORDER BY u.name",
            )?;
            Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(plays, [("ListenerAlpha".into(), 1), ("ListenerBeta".into(), 42)]);
    assert_eq!(
        count(db, "playlists"),
        0,
        "плейлисты ListenerBeta не переносились"
    );
    assert_eq!(count(db, "shares"), 1, "только ссылка listeneralpha");

    let report = migrate::import(db, &env.nav, &env.tmp, true, Some("nobody")).unwrap();
    assert!(
        report.contains("nobody: в Navidrome у такого пользователя ничего нет"),
        "{report}"
    );
}
