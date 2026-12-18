//! Сканер библиотеки на синтетических файлах и синтетической базе Navidrome.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use podkassetnik_server::db::Db;
use podkassetnik_server::library::{self, Library, own_id, tags};
use podkassetnik_server::{App, Config};
use support::{NavFixture, PICTURE, flac, put, track};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(env.music()).unwrap();
        env
    }
    fn music(&self) -> PathBuf {
        self.dir.path().join("music")
    }
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }
    fn nav(&self) -> PathBuf {
        self.dir.path().join("navidrome").join("navidrome.db")
    }
    fn db(&self) -> Db {
        std::fs::create_dir_all(self.data()).unwrap();
        Db::open(&self.data().join("podkassetnik.db")).unwrap()
    }
    fn library(&self, navidrome: Option<&Path>) -> Library {
        Library::new(&self.music(), navidrome, &self.data())
    }
    fn put(&self, rel: &str, bytes: &[u8]) {
        put(&self.music(), rel, bytes);
    }
}

#[derive(Debug, PartialEq)]
struct T {
    id: String,
    path: String,
    title: String,
    artist: String,
    artist_name: String,
    album: String,
    album_id: String,
    missing: bool,
    created: String,
}

fn tracks(db: &Db) -> Vec<T> {
    db.with(|c| {
        let mut s = c.prepare(
            "SELECT t.id, t.path, t.title, t.artist, a.name, t.album, t.album_id, t.missing, t.created_at
             FROM tracks t JOIN artists a ON a.id = t.artist_id ORDER BY t.path",
        )?;
        let rows = s.query_map([], |r| {
            Ok(T {
                id: r.get(0)?,
                path: r.get(1)?,
                title: r.get(2)?,
                artist: r.get(3)?,
                artist_name: r.get(4)?,
                album: r.get(5)?,
                album_id: r.get(6)?,
                missing: r.get(7)?,
                created: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .unwrap()
}

fn albums(db: &Db) -> Vec<(String, String, String, bool, Option<String>)> {
    db.with(|c| {
        let mut s = c.prepare(
            "SELECT id, name, artist_name, missing, cover_track_id FROM albums ORDER BY name",
        )?;
        let rows = s.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .unwrap()
}

#[test]
fn reads_flac_and_mp3_tags() {
    let env = Env::new();
    env.put(
        "GUF/01.flac",
        &flac(
            &[
                ("TITLE", "Сплетни"),
                ("ARTIST", "GUF feat. Птаха"),
                ("ALBUM", "Город дорог"),
                ("ALBUMARTIST", "GUF"),
                ("TRACKNUMBER", "3"),
                ("DISCNUMBER", "1"),
                ("DATE", "2007-10-01"),
                ("GENRE", "Hip-Hop"),
                (
                    "MUSICBRAINZ_ALBUMID",
                    "8ae14351-f6c9-495e-b652-491f8d480609",
                ),
            ],
            Some(PICTURE),
            125,
        ),
    );
    let t = tags::read(&env.music().join("GUF/01.flac")).unwrap();
    assert_eq!(t.title, "Сплетни");
    assert_eq!(t.artist, "GUF feat. Птаха");
    assert_eq!(t.album_artist, "GUF");
    assert_eq!(t.track_no, Some(3));
    assert_eq!(t.disc_no, Some(1));
    assert_eq!(t.year, Some(2007));
    assert_eq!(t.genre(), Some("Hip-Hop"));
    assert_eq!(
        t.mbz_album_id.as_deref(),
        Some("8ae14351-f6c9-495e-b652-491f8d480609")
    );
    assert_eq!(t.duration.round() as i64, 125);
    assert_eq!(t.sample_rate, Some(44_100));
    assert_eq!(t.bit_depth, Some(16));
    assert_eq!(t.channels, Some(2));
    assert!(t.has_cover);

    let cover = tags::cover(&env.music().join("GUF/01.flac"))
        .unwrap()
        .unwrap();
    assert_eq!(cover.data, PICTURE);
    assert_eq!(cover.mime, "image/png");

    use lofty::tag::ItemKey;
    let mp3 = env.music().join("Кино/song.MP3");
    std::fs::create_dir_all(mp3.parent().unwrap()).unwrap();
    support::write_mp3(
        &mp3,
        &[
            (ItemKey::TrackTitle, "Группа крови"),
            (ItemKey::TrackArtist, "Кино"),
            (ItemKey::AlbumTitle, "Группа крови"),
            (ItemKey::TrackNumber, "1"),
        ],
        200,
    );
    let t = tags::read(&mp3).unwrap();
    assert_eq!(t.title, "Группа крови");
    assert_eq!(
        t.album_artist, "Кино",
        "без тега исполнителя альбома берётся исполнитель трека"
    );
    assert_eq!(t.bit_rate, Some(128));
    assert!(t.duration > 4.0 && t.duration < 6.0, "{}", t.duration);
    assert!(!t.has_cover);
}

#[test]
fn scans_flat_and_nested_and_skips_the_rest() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    env.put(
        "Баста/Альбом/Диск 1/02.FLAC",
        &track("Два", "Баста", "Баста 1", "Баста", 2),
    );
    env.put("GUF/01.lrc", b"[00:01.00] text");
    env.put("GUF/list.m3u", b"01.flac");
    env.put("GUF/broken.flac", b"not a flac at all");
    let db = env.db();
    let report = library::scan(&db, &env.library(None)).unwrap();
    assert_eq!(report.files, 3);
    assert_eq!(report.added, 2);
    assert_eq!(report.failed, 1);
    let paths: Vec<_> = tracks(&db).into_iter().map(|t| t.path).collect();
    assert_eq!(paths, ["GUF/01.flac", "Баста/Альбом/Диск 1/02.FLAC"]);
}

#[test]
fn groups_albums_by_mbz_then_by_name() {
    let env = Env::new();
    let mbz = |title: &str, album: &str| {
        flac(
            &[
                ("TITLE", title),
                ("ARTIST", "GUF"),
                ("ALBUM", album),
                ("ALBUMARTIST", "GUF"),
                ("MUSICBRAINZ_ALBUMID", "AAAA-1"),
            ],
            None,
            1,
        )
    };
    env.put("GUF/a.flac", &mbz("a", "Город дорог"));
    env.put("GUF/b.flac", &mbz("b", "Город Дорог (Deluxe)"));
    env.put(
        "GUF/c.flac",
        &track("c", "GUF feat. Птаха", "О'пять", "GUF", 1),
    );
    env.put("GUF/d.flac", &track("d", "GUF", "о'ПЯТЬ", "guf", 2));
    env.put("Other/e.flac", &track("e", "Other", "О'пять", "Other", 1));
    let db = env.db();
    library::scan(&db, &env.library(None)).unwrap();

    let t = tracks(&db);
    assert_eq!(
        t[0].album_id, t[1].album_id,
        "одна метка MusicBrainz — один альбом"
    );
    assert_eq!(
        t[2].album_id, t[3].album_id,
        "исполнитель альбома + название без учёта регистра"
    );
    assert_ne!(
        t[2].album_id, t[4].album_id,
        "другой исполнитель альбома — другой альбом"
    );
    assert_ne!(t[0].album_id, t[2].album_id);
    assert_eq!(t[2].artist, "GUF feat. Птаха");
    // Как у Navidrome: подпись — как в теге, основной исполнитель — до «feat.».
    assert_eq!(t[2].artist_name, "GUF");
    assert_eq!(albums(&db).len(), 3);
}

#[test]
fn playlist_files_become_playlists_and_follow_changes() {
    let env = Env::new();
    env.put("A/1.flac", &track("Раз", "A", "Альбом", "A", 1));
    env.put("A/2.flac", &track("Два", "A", "Альбом", "A", 2));
    env.put(
        "Списки/мой.m3u",
        "#EXTM3U\r\n../A/2.flac\r\n../A/нет.flac\r\n../A/1.flac\r\n../A/2.flac\r\n".as_bytes(),
    );
    let db = env.db();
    let lib = env.library(None);
    let id = |path: &str| tracks(&db).into_iter().find(|t| t.path == path).unwrap().id;
    let playlist = |db: &Db| -> Vec<(String, String, Vec<String>)> {
        db.with(|c| {
            let mut s = c.prepare("SELECT id, name, comment FROM playlists ORDER BY id")?;
            let rows: Vec<(String, String, String)> = s
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            let mut out = Vec::new();
            for (id, name, comment) in rows {
                let mut t = c.prepare(
                    "SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY position",
                )?;
                let ids: Vec<String> = t
                    .query_map([&id], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                out.push((name, comment, ids));
            }
            Ok(out)
        })
        .unwrap()
    };

    let report = library::scan(&db, &lib).unwrap();
    assert_eq!(
        report.playlists, 0,
        "пока нет пользователей, плейлисту некому принадлежать"
    );
    assert!(playlist(&db).is_empty());

    db.with(|c| {
        Ok(c.execute(
            "INSERT INTO users (name, password) VALUES ('vik', x'00')",
            [],
        )?)
    })
    .unwrap();
    let report = library::scan(&db, &lib).unwrap();
    assert_eq!(report.playlists, 1);
    let (one, two) = (id("A/1.flac"), id("A/2.flac"));
    assert_eq!(
        playlist(&db),
        [(
            "мой".to_owned(),
            "Auto-imported from 'мой.m3u'".to_owned(),
            vec![two.clone(), one.clone(), two.clone()]
        )],
        "порядок и повторы как в файле, отсутствующего нет"
    );

    let report = library::scan(&db, &lib).unwrap();
    assert_eq!(
        report.playlists, 0,
        "файл не менялся — плейлист не трогается"
    );

    env.put("Списки/мой.m3u", b"../A/1.flac\n");
    let report = library::scan(&db, &lib).unwrap();
    assert_eq!(report.playlists, 1);
    assert_eq!(playlist(&db)[0].2, [one]);
}

#[test]
fn rescan_reads_only_changes_and_keeps_ids() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    env.put("GUF/02.flac", &track("Два", "GUF", "Город дорог", "GUF", 2));
    let db = env.db();
    let lib = env.library(None);
    library::scan(&db, &lib).unwrap();
    let before = tracks(&db);

    let report = library::scan(&db, &lib).unwrap();
    assert_eq!(
        (report.added, report.updated, report.gone, report.failed),
        (0, 0, 0, 0)
    );
    assert_eq!(tracks(&db), before);

    std::thread::sleep(Duration::from_millis(20));
    env.put(
        "GUF/01.flac",
        &track("Раз (исправлено)", "GUF", "Город дорог", "GUF", 1),
    );
    let report = library::scan(&db, &lib).unwrap();
    assert_eq!((report.added, report.updated), (0, 1));
    let after = tracks(&db);
    assert_eq!(after[0].title, "Раз (исправлено)");
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(
        after[0].created, before[0].created,
        "дата добавления не меняется"
    );
}

#[test]
fn missing_files_are_marked_and_come_back_with_same_id() {
    let env = Env::new();
    let bytes = track("Раз", "GUF", "Город дорог", "GUF", 1);
    env.put("GUF/01.flac", &bytes);
    env.put("GUF/02.flac", &track("Два", "Other", "Другой", "Other", 1));
    let db = env.db();
    let lib = env.library(None);
    library::scan(&db, &lib).unwrap();
    let id = tracks(&db)[0].id.clone();

    std::fs::remove_file(env.music().join("GUF/01.flac")).unwrap();
    assert_eq!(library::scan(&db, &lib).unwrap().gone, 1);
    let t = tracks(&db);
    assert!(t[0].missing);
    let album = albums(&db)
        .into_iter()
        .find(|a| a.1 == "Город дорог")
        .unwrap();
    assert!(album.3, "альбом без живых треков помечен пропавшим");

    env.put("GUF/01.flac", &bytes);
    library::scan(&db, &lib).unwrap();
    let t = tracks(&db);
    assert!(!t[0].missing);
    assert_eq!(t[0].id, id);
    assert!(
        !albums(&db)
            .into_iter()
            .find(|a| a.1 == "Город дорог")
            .unwrap()
            .3
    );
}

#[test]
fn unmounted_music_dir_does_not_wipe_library() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    let db = env.db();
    let lib = env.library(None);
    library::scan(&db, &lib).unwrap();
    std::fs::remove_file(env.music().join("GUF/01.flac")).unwrap();
    std::fs::remove_dir(env.music().join("GUF")).unwrap();
    assert!(
        library::scan(&db, &lib).is_err(),
        "пустая папка при живой библиотеке — ошибка"
    );
    assert!(!tracks(&db)[0].missing);
    std::fs::remove_dir(env.music()).unwrap();
    assert!(library::scan(&db, &lib).is_err(), "нет папки — ошибка");
    assert!(!tracks(&db)[0].missing);
}

#[test]
fn own_ids_are_the_same_on_a_fresh_database() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    let first = {
        let db = env.db();
        library::scan(&db, &env.library(None)).unwrap();
        tracks(&db)
    };
    assert_eq!(first[0].id, own_id("track", "GUF/01.flac"));
    std::fs::remove_dir_all(env.data()).unwrap();
    let db = env.db();
    library::scan(&db, &env.library(None)).unwrap();
    let second = tracks(&db);
    assert_eq!(first[0].id, second[0].id);
    assert_eq!(first[0].album_id, second[0].album_id);
}

#[test]
fn takes_ids_and_dates_from_navidrome() {
    let env = Env::new();
    env.put(
        "GUF/05 Хлоп-хлоп.flac",
        &track("Хлоп-хлоп", "GUF", "Город дорог", "GUF", 5),
    );
    env.put(
        "GUF/03 Сплетни.flac",
        &track("Сплетни", "GUF feat. Птаха", "Город дорог", "GUF", 3),
    );
    env.put(
        "GUF/new.flac",
        &track("Новый", "GUF", "Город дорог", "GUF", 9),
    );
    env.put("Баста/x.flac", &track("x", "Баста", "Баста 1", "Баста", 1));
    std::fs::create_dir_all(env.nav().parent().unwrap()).unwrap();
    NavFixture {
        tracks: vec![
            (
                "0UOhHqLxRYshIxZ8DI71Vd",
                "GUF/05 Хлоп-хлоп.flac",
                "7DMWKz4Dq00LEittwoFHvu",
                "2026-09-16 09:15:37.239877544+00:00",
                false,
            ),
            (
                "3ngNBVjzVuAdVcCkka07Yh",
                "GUF/03 Сплетни.flac",
                "7DMWKz4Dq00LEittwoFHvu",
                "2026-09-16 09:15:38.100000000+00:00",
                false,
            ),
            // Пропавшая запись Navidrome: файл вернулся — идентификатор тот же.
            (
                "1111111111111111111111",
                "Баста/x.flac",
                "2222222222222222222222",
                "2025-01-01 00:00:00+00:00",
                true,
            ),
        ],
        albums: vec![
            (
                "7DMWKz4Dq00LEittwoFHvu",
                "2026-09-16 09:15:31.809249719+00:00",
            ),
            ("2222222222222222222222", "2025-01-01 00:00:00+00:00"),
        ],
        artists: vec![
            ("1sDh9GxzIuVccd8VOuPm4z", "GUF", false),
            ("6PFJ99Te4L7h9oO0jLRGO2", "Птаха", false),
            ("deadartist000000000000", "Баста", true),
        ],
    }
    .write(&env.nav());

    let db = env.db();
    let report = library::scan(&db, &env.library(Some(&env.nav()))).unwrap();
    assert_eq!(report.added, 4);
    assert!(report.navidrome_error.is_none());

    let t = tracks(&db);
    let by_path = |p: &str| t.iter().find(|t| t.path == p).unwrap();
    let a = by_path("GUF/05 Хлоп-хлоп.flac");
    assert_eq!(a.id, "0UOhHqLxRYshIxZ8DI71Vd");
    assert_eq!(a.created, "2026-09-16T09:15:37.239Z");
    assert_eq!(a.album_id, "7DMWKz4Dq00LEittwoFHvu");
    assert_eq!(by_path("GUF/03 Сплетни.flac").id, "3ngNBVjzVuAdVcCkka07Yh");
    let new = by_path("GUF/new.flac");
    assert_eq!(new.id, own_id("track", "GUF/new.flac"));
    assert_eq!(
        new.album_id, "7DMWKz4Dq00LEittwoFHvu",
        "новый трек в знакомом альбоме"
    );
    assert_eq!(by_path("Баста/x.flac").id, "1111111111111111111111");

    let (album_created, artist_id): (String, String) = db
        .with(|c| {
            Ok(c.query_row(
                "SELECT al.created_at, ar.id FROM albums al JOIN artists ar ON ar.id = al.artist_id
                 WHERE al.id = '7DMWKz4Dq00LEittwoFHvu'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(album_created, "2026-09-16T09:15:31.809Z");
    assert_eq!(
        artist_id, "1sDh9GxzIuVccd8VOuPm4z",
        "живой исполнитель Navidrome по имени"
    );
    let basta: String = db
        .with(|c| {
            Ok(c.query_row(
                "SELECT id FROM artists WHERE name = 'Баста'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        basta,
        own_id("artist", "баста"),
        "пропавший исполнитель Navidrome не берётся"
    );

    // Копия базы Navidrome убрана за собой, сама база не тронута.
    assert_eq!(
        std::fs::read_dir(env.data().join("tmp")).unwrap().count(),
        0
    );

    let report = library::compare::compare(&db, &env.library(Some(&env.nav()))).unwrap();
    assert!(
        report.contains("Идентификаторы треков совпадают у 3 из 3"),
        "{report}"
    );
    assert!(
        report.contains("Треки сервера, которых нет у Navidrome: 2"),
        "{report}"
    );
}

#[test]
fn unreadable_navidrome_defers_new_files() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    std::fs::create_dir_all(env.nav().parent().unwrap()).unwrap();
    std::fs::write(env.nav(), b"this is not sqlite").unwrap();
    let db = env.db();
    let report = library::scan(&db, &env.library(Some(&env.nav()))).unwrap();
    assert_eq!(report.added, 0);
    assert_eq!(report.deferred, 1);
    assert!(report.navidrome_error.is_some());
    assert!(tracks(&db).is_empty());

    let missing = env.dir.path().join("nowhere.db");
    let report = library::scan(&db, &env.library(Some(&missing))).unwrap();
    assert_eq!(report.deferred, 1);
}

#[test]
fn album_cover_is_first_track_with_picture() {
    let env = Env::new();
    env.put("A/01.flac", &track("Один", "A", "Альбом", "A", 1));
    env.put(
        "A/02.flac",
        &flac(
            &[
                ("TITLE", "Два"),
                ("ARTIST", "A"),
                ("ALBUM", "Альбом"),
                ("TRACKNUMBER", "2"),
            ],
            Some(PICTURE),
            1,
        ),
    );
    let db = env.db();
    library::scan(&db, &env.library(None)).unwrap();
    let album = &albums(&db)[0];
    assert_eq!(
        album.4.as_deref(),
        Some(own_id("track", "A/02.flac").as_str())
    );
    let cover = tags::cover(&env.music().join("A/02.flac"))
        .unwrap()
        .unwrap();
    assert_eq!(cover.data, PICTURE);
    assert!(
        tags::cover(&env.music().join("A/01.flac"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn compare_names_albums_merged_from_several_navidrome_albums() {
    let env = Env::new();
    env.put(
        "2rbina/a.flac",
        &track("a", "2rbina 2rista", "Nuclear Rap", "2rbina 2rista", 1),
    );
    env.put(
        "2rbina/b.flac",
        &track("b", "2rbina 2rista", "Nuclear Rap", "2rbina 2rista", 2),
    );
    std::fs::create_dir_all(env.nav().parent().unwrap()).unwrap();
    NavFixture {
        tracks: vec![
            (
                "trackA0000000000000000",
                "2rbina/a.flac",
                "albumOne00000000000000",
                "2026-01-01 00:00:00+00:00",
                false,
            ),
            (
                "trackB0000000000000000",
                "2rbina/b.flac",
                "albumTwo00000000000000",
                "2026-01-01 00:00:00+00:00",
                false,
            ),
        ],
        albums: vec![
            ("albumOne00000000000000", "2026-01-01 00:00:00+00:00"),
            ("albumTwo00000000000000", "2026-01-01 00:00:00+00:00"),
        ],
        artists: vec![],
    }
    .write(&env.nav());
    let db = env.db();
    let lib = env.library(Some(&env.nav()));
    library::scan(&db, &lib).unwrap();
    let report = library::compare::compare(&db, &lib).unwrap();
    assert!(
        report.contains("собранные из нескольких альбомов Navidrome: 1"),
        "{report}"
    );
    assert!(
        report.contains("albumOne00000000000000, albumTwo00000000000000"),
        "{report}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn background_scanner_picks_up_new_files() {
    let env = Env::new();
    env.put("A/01.flac", &track("Один", "A", "Альбом", "A", 1));
    let config = Config {
        data_dir: env.data(),
        music_dir: env.music(),
        ..Config::default()
    };
    let app = App::open(&config).unwrap();
    let handle = app.spawn_scanner(Some(Duration::from_millis(100)), false);
    let count = |app: &App| tracks(&app.db).iter().filter(|t| !t.missing).count();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while count(&app) < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(count(&app), 1, "первый проход сразу после запуска");

    env.put("A/02.flac", &track("Два", "A", "Альбом", "A", 2));
    while count(&app) < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(count(&app), 2, "следующий проход по расписанию");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn watcher_scans_right_after_changes() {
    let env = Env::new();
    env.put("A/01.flac", &track("Один", "A", "Альбом", "A", 1));
    let config = Config {
        data_dir: env.data(),
        music_dir: env.music(),
        ..Config::default()
    };
    let app = App::open(&config).unwrap();
    // Без расписания: новые файлы находит только слежение.
    let handle = app.spawn_scanner(None, true);
    let live = |app: &App| tracks(&app.db).iter().filter(|t| !t.missing).count();
    let wait = |want: usize, what: &'static str| {
        let app = app.clone();
        async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while live(&app) != want && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(live(&app), want, "{what}");
        }
    };
    wait(1, "первый проход").await;
    // Слежение запускается в своём потоке: дать ему встать.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let started = std::time::Instant::now();
    env.put("B/01.flac", &track("Новый", "B", "Новый альбом", "B", 1));
    wait(2, "новая папка с файлом").await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");

    std::fs::rename(env.music().join("B"), env.music().join("C")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let moved = |app: &App| {
        tracks(&app.db)
            .iter()
            .any(|t| !t.missing && t.path.starts_with("C/"))
    };
    while !moved(&app) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(moved(&app), "переименованная папка");
    assert_eq!(live(&app), 2);

    std::fs::remove_file(env.music().join("A/01.flac")).unwrap();
    wait(1, "удалённый файл").await;
    handle.abort();
}

#[test]
fn search_index_catches_up_after_an_interrupted_scan() {
    let env = Env::new();
    env.put("GUF/01.flac", &track("Раз", "GUF", "Город дорог", "GUF", 1));
    let db = env.db();
    let lib = env.library(None);
    library::scan(&db, &lib).unwrap();
    let found = |word: &str| -> i64 {
        db.with(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM tracks_fts WHERE tracks_fts MATCH ?1",
                [word],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    };
    assert_eq!(found("Раз"), 1);
    // Как будто порция записалась, а до пересборки указателя дело не дошло.
    db.with(|c| Ok(c.execute("UPDATE tracks SET title = 'Сорок', search_tags = '{}'", [])?))
        .unwrap();
    assert_eq!(found("Сорок"), 0);
    // Следующий проход файлов не перечитывает, но указатель пересобирает.
    let report = library::scan(&db, &lib).unwrap();
    assert_eq!((report.added, report.updated), (0, 0));
    assert_eq!(found("Сорок"), 1);
}
