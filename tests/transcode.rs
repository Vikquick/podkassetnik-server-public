//! «Экономия»: сжатие в MP3 на синтетическом синусе, поток, перемотка, кэш.

mod support;

use std::io::Cursor;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use podkassetnik_server::library::{self, own_id};
use podkassetnik_server::subsonic::token;
use podkassetnik_server::transcode::codec::Prepared;
use podkassetnik_server::{App, Config, users};
use support::{flac_sine, put, write_mp3};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tower::ServiceExt;

const USER: &str = "vik";
const PASSWORD: &str = "пароль";
const ECONOMY: &str = "format=mp3&maxBitRate=320";

/// Длительность MP3 по декодеру, частота и битрейт первого кадра (кбит/с).
fn mp3_facts(bytes: &[u8]) -> (f64, u32, u32) {
    let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let mut format = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .unwrap()
        .format;
    let track = format.default_track().unwrap();
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .unwrap();
    let rate = track.codec_params.sample_rate.unwrap();
    let mut frames = 0u64;
    while let Ok(packet) = format.next_packet() {
        if let Ok(decoded) = decoder.decode(&packet) {
            frames += decoded.frames() as u64;
        }
    }
    let sync = bytes
        .windows(2)
        .position(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0)
        .unwrap();
    const MPEG1_L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    let kbps = MPEG1_L3[(bytes[sync + 2] >> 4) as usize];
    (frames as f64 / rate as f64, rate, kbps)
}

fn encode(bytes: &[u8], kbps: u32) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.flac");
    std::fs::write(&path, bytes).unwrap();
    let mut out = Vec::new();
    Prepared::open(&path, kbps)?.run(&mut |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

#[test]
fn compresses_stereo_hires_and_mono() {
    for (rate, channels, bits, kbps) in [
        (44_100, 2, 16, 320),
        (96_000, 2, 24, 320),
        (44_100, 1, 16, 128),
    ] {
        let mp3 = encode(&flac_sine(3.0, rate, channels, bits, &[]), kbps).unwrap();
        let (seconds, out_rate, first) = mp3_facts(&mp3);
        assert!(
            (seconds - 3.0).abs() < 0.1,
            "{rate}/{channels}: {seconds} с"
        );
        assert!([32_000, 44_100, 48_000].contains(&out_rate), "{out_rate}");
        assert_eq!(first, kbps, "{rate}/{channels}");
        // Постоянный битрейт: размер ≈ битрейт × длительность.
        let expected = kbps as f64 * 1000.0 / 8.0 * 3.0;
        assert!(
            (mp3.len() as f64 - expected).abs() < expected * 0.1,
            "{} байт",
            mp3.len()
        );
    }
}

#[test]
fn unreadable_file_fails_before_any_byte() {
    let mut junk = b"fLaC".to_vec();
    junk.extend(std::iter::repeat_n(7u8, 5000));
    assert!(encode(&junk, 320).is_err());
    assert!(encode(b"not audio at all", 320).is_err());
}

struct Server {
    dir: tempfile::TempDir,
    app: App,
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

fn tags(title: &str) -> Vec<(&'static str, String)> {
    vec![
        ("TITLE", title.to_owned()),
        ("ARTIST", "Синус".to_owned()),
        ("ALBUM", "Тесты".to_owned()),
    ]
}

impl Server {
    fn new(cache_mb: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        for (rel, seconds) in [("A/long.flac", 20.0), ("A/short.flac", 2.0)] {
            let tags = tags(rel);
            let tags: Vec<(&str, &str)> = tags.iter().map(|(k, v)| (*k, v.as_str())).collect();
            put(&music, rel, &flac_sine(seconds, 44_100, 2, 16, &tags));
        }
        std::fs::create_dir_all(music.join("A")).unwrap();
        write_mp3(
            &music.join("A/thin.mp3"),
            &[(lofty::tag::ItemKey::TrackTitle, "Тонкий")],
            200,
        );
        let config = Config {
            data_dir: dir.path().join("data"),
            music_dir: music,
            transcode_cache_mb: cache_mb,
            ..Config::default()
        };
        let app = App::open(&config).unwrap();
        let key = app.key.clone();
        app.db
            .with(|c| users::create(c, &key, USER, PASSWORD).map(|_| ()))
            .unwrap();
        library::scan(&app.db, &app.library).unwrap();
        Self { dir, app }
    }

    fn id(rel: &str) -> String {
        own_id("track", rel)
    }

    fn file(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join("music").join(rel)).unwrap()
    }

    fn cached(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("data/transcode"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    async fn get(&self, method: &str, query: &str, range: Option<&str>) -> Reply {
        let salt = "8899aabbccddeeff";
        let uri = format!(
            "/rest/{method}.view?u={USER}&t={}&s={salt}&v=1.16.1&c=podkassetnik&f=json&{query}",
            token(PASSWORD, salt)
        );
        let mut request = Request::get(uri);
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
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

    async fn economy(&self, rel: &str, range: Option<&str>) -> Reply {
        let query = format!("id={}&{ECONOMY}", Self::id(rel));
        self.get("stream", &query, range).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn economy_streams_mp3_then_serves_it_from_cache() {
    let server = Server::new(1024);
    let first = server.economy("A/long.flac", None).await;
    assert_eq!(first.status, StatusCode::OK);
    // Оригинал без потерь: размер известен заранее (20 с × 320 кбит/с и запас 0,15 с),
    // хотя байты идут по мере сжатия.
    assert_eq!(first.header(header::CONTENT_LENGTH), Some("806000"));
    assert_eq!(first.body.len(), 806_000);
    assert_eq!(first.header(header::CONTENT_TYPE), Some("audio/mpeg"));
    let (seconds, _, kbps) = mp3_facts(&first.body);
    assert!((seconds - 20.0).abs() < 0.1, "{seconds}");
    assert_eq!(kbps, 320);

    let second = server.economy("A/long.flac", None).await;
    assert_eq!(second.body, first.body, "из кэша — те же байты");
    assert_eq!(
        second.header(header::CONTENT_LENGTH),
        Some(first.body.len().to_string().as_str())
    );
    assert_eq!(second.header(header::ACCEPT_RANGES), Some("bytes"));
    let part = server.economy("A/long.flac", Some("bytes=1000-1999")).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body, first.body[1000..2000]);
    assert_eq!(
        server.cached(),
        [format!("{}-320.mp3", Server::id("A/long.flac"))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn low_sample_rate_is_streamed_without_size_promise() {
    // Ниже 32 кГц LAME пишет MPEG-2 с битрейтом не выше 160: размер заранее не обещаем.
    let server = Server::new(1024);
    let rel = "A/low.flac";
    let low_tags = tags(rel);
    let low_tags: Vec<(&str, &str)> = low_tags.iter().map(|(k, v)| (*k, v.as_str())).collect();
    put(
        &server.dir.path().join("music"),
        rel,
        &flac_sine(2.0, 22_050, 2, 16, &low_tags),
    );
    library::scan(&server.app.db, &server.app.library).unwrap();
    let reply = server.economy(rel, None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header(header::CONTENT_LENGTH), None);
    let (seconds, _, _) = mp3_facts(&reply.body);
    assert!((seconds - 2.0).abs() < 0.15, "{seconds}");
}

#[tokio::test(flavor = "multi_thread")]
async fn seek_during_compression_waits_and_parallel_requests_share_one_job() {
    let server = Server::new(1024);
    let (seek, plain, again) = tokio::join!(
        server.economy("A/long.flac", Some("bytes=100000-")),
        server.economy("A/long.flac", None),
        server.economy("A/long.flac", None),
    );
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(again.body, plain.body, "одно задание — одни байты");
    assert_eq!(seek.status, StatusCode::PARTIAL_CONTENT);
    let size = plain.body.len();
    assert_eq!(
        seek.header(header::CONTENT_RANGE),
        Some(format!("bytes 100000-{}/{size}", size - 1).as_str())
    );
    assert_eq!(seek.body, plain.body[100_000..]);
    assert_eq!(server.cached().len(), 1, "{:?}", server.cached());
}

#[tokio::test(flavor = "multi_thread")]
async fn originals_where_compression_is_not_needed() {
    let server = Server::new(1024);
    let thin = server.economy("A/thin.mp3", None).await;
    assert_eq!(
        thin.body,
        server.file("A/thin.mp3"),
        "MP3 128 не пересжимается"
    );
    assert_eq!(thin.header(header::CONTENT_TYPE), Some("audio/mpeg"));

    let id = Server::id("A/short.flac");
    for query in [
        format!("id={id}"),
        format!("id={id}&format=raw&maxBitRate=320"),
        format!("id={id}&maxBitRate=0"),
    ] {
        let reply = server.get("stream", &query, None).await;
        assert_eq!(reply.body, server.file("A/short.flac"), "{query}");
    }
    let download = server
        .get("download", &format!("id={id}&{ECONOMY}"), None)
        .await;
    assert_eq!(download.body, server.file("A/short.flac"));
    assert!(server.cached().is_empty(), "{:?}", server.cached());

    // «Экономия» на 128: MP3 320 нужно сжать.
    let id = Server::id("A/long.flac");
    let reply = server
        .get("stream", &format!("id={id}&maxBitRate=128"), None)
        .await;
    assert_eq!(mp3_facts(&reply.body).2, 128);
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_cache_is_redone_and_old_files_are_evicted() {
    // Предел 0: живёт только последний сжатый файл.
    let server = Server::new(0);
    let id = Server::id("A/short.flac");
    let cache = server.dir.path().join("data/transcode");
    std::fs::create_dir_all(&cache).unwrap();
    let stale = cache.join(format!("{id}-320.mp3"));
    std::fs::write(&stale, b"old garbage").unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .append(true)
        .open(&stale)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let reply = server.economy("A/short.flac", None).await;
    let (seconds, _, _) = mp3_facts(&reply.body);
    assert!(
        (seconds - 2.0).abs() < 0.1,
        "сжато заново, а не старый файл"
    );

    server.economy("A/long.flac", None).await;
    assert_eq!(
        server.cached(),
        [format!("{}-320.mp3", Server::id("A/long.flac"))]
    );

    // Файл заменили другим с датой старше сжатой копии: по дате копия «свежая»,
    // но сканирование видит замену и копию удаляет.
    let long = server.dir.path().join("music/A/long.flac");
    let long_tags = tags("A/long.flac");
    let long_tags: Vec<(&str, &str)> = long_tags.iter().map(|(k, v)| (*k, v.as_str())).collect();
    std::fs::write(&long, flac_sine(3.0, 44_100, 2, 16, &long_tags)).unwrap();
    std::fs::File::options()
        .append(true)
        .open(&long)
        .unwrap()
        .set_modified(old)
        .unwrap();
    library::scan(&server.app.db, &server.app.library).unwrap();
    assert!(server.cached().is_empty(), "{:?}", server.cached());
}

#[tokio::test(flavor = "multi_thread")]
async fn next_track_of_saved_queue_is_compressed_ahead() {
    let server = Server::new(1024);
    let (short, long) = (Server::id("A/short.flac"), Server::id("A/long.flac"));
    let query = format!("id={short}&id={long}&currentIndex=0&position=0");
    let saved = server.get("savePlayQueueByIndex", &query, None).await;
    assert!(
        String::from_utf8_lossy(&saved.body).contains("\"ok\""),
        "{}",
        String::from_utf8_lossy(&saved.body)
    );

    // Оригиналом — заранее ничего не сжимается.
    server.get("stream", &format!("id={short}"), None).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(server.cached().is_empty(), "{:?}", server.cached());

    // В «экономии» следом за текущим сжимается следующий из очереди.
    server.economy("A/short.flac", None).await;
    let mut want = vec![format!("{short}-320.mp3"), format!("{long}-320.mp3")];
    want.sort();
    for _ in 0..100 {
        if server.cached() == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(server.cached(), want);
    // И перемотка в нём уже из готового файла: сразу с длиной.
    let seek = server.economy("A/long.flac", Some("bytes=100000-")).await;
    assert_eq!(seek.status, StatusCode::PARTIAL_CONTENT);
}
