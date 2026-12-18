//! Синтетические звуковые файлы для тестов: настоящей музыки в репозитории нет (решение 21).
#![allow(dead_code)]

use std::path::Path;

/// FLAC с настоящим звуком: синус 440 Гц на половине громкости, кадры VERBATIM по 4096 отсчётов
/// с верными CRC — такой файл декодирует любой декодер. `bits` — 16 или 24.
pub fn flac_sine(
    seconds: f64,
    rate: u32,
    channels: u8,
    bits: u8,
    tags: &[(&str, &str)],
) -> Vec<u8> {
    const BLOCK: u64 = 4096;
    let total = (seconds * rate as f64).round() as u64;

    let mut info = Vec::new();
    info.extend_from_slice(&(BLOCK as u16).to_be_bytes());
    info.extend_from_slice(&(BLOCK as u16).to_be_bytes());
    info.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let packed: u64 = ((rate as u64) << 44)
        | (((channels - 1) as u64) << 41)
        | (((bits - 1) as u64) << 36)
        | total;
    info.extend_from_slice(&packed.to_be_bytes());
    info.extend_from_slice(&[0u8; 16]);

    let mut comments = Vec::new();
    let vendor = b"podkassetnik-test";
    comments.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    comments.extend_from_slice(vendor);
    comments.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (key, value) in tags {
        let entry = format!("{key}={value}");
        comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        comments.extend_from_slice(entry.as_bytes());
    }

    let mut out = b"fLaC".to_vec();
    out.push(0);
    out.extend_from_slice(&(info.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&info);
    out.push(0x80 | 4);
    out.extend_from_slice(&(comments.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&comments);

    let peak = ((1i64 << (bits - 1)) - 1) as f64 * 0.5;
    let mut start = 0u64;
    let mut number = 0u32;
    while start < total {
        let len = BLOCK.min(total - start);
        let mut frame = vec![0xFF, 0xF8, 0x70, ((channels - 1) << 4)];
        frame.extend_from_slice(&utf8_number(number));
        frame.extend_from_slice(&((len - 1) as u16).to_be_bytes());
        frame.push(crc8(&frame));
        for channel in 0..channels {
            frame.push(0b0000_0010); // VERBATIM, без «лишних» битов
            for i in start..start + len {
                let phase = 2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64;
                // Второй канал — со сдвигом фазы, чтобы каналы различались.
                let value = (peak * (phase + channel as f64).sin()) as i64;
                let bytes = value.to_be_bytes();
                frame.extend_from_slice(&bytes[8 - (bits as usize / 8)..]);
            }
        }
        let crc = crc16(&frame);
        frame.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&frame);
        start += len;
        number += 1;
    }
    out
}

/// Номер кадра FLAC: как UTF-8, только для чисел до 2³¹.
fn utf8_number(n: u32) -> Vec<u8> {
    if n < 0x80 {
        return vec![n as u8];
    }
    let mut tail = Vec::new();
    let mut rest = n;
    let mut room = 0x3Fu32; // сколько бит помещается в первый байт
    while rest > room {
        tail.push(0x80 | (rest & 0x3F) as u8);
        rest >>= 6;
        room >>= 1;
    }
    let lead = !((0xFFu32 >> (tail.len() + 1)) as u8) | rest as u8;
    tail.push(lead);
    tail.reverse();
    tail
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Байты маленькой «картинки» — сканеру важно только, что она есть.
pub const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\nfake-cover-bytes";

/// FLAC: заголовок STREAMINFO на `seconds` секунд 44,1 кГц / 16 бит / стерео,
/// комментарии Vorbis из `tags` и, если надо, встроенная картинка. Звук — нули.
pub fn flac(tags: &[(&str, &str)], picture: Option<&[u8]>, seconds: u64) -> Vec<u8> {
    let mut blocks: Vec<(u8, Vec<u8>)> = Vec::new();

    let mut info = Vec::new();
    info.extend_from_slice(&4096u16.to_be_bytes());
    info.extend_from_slice(&4096u16.to_be_bytes());
    info.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let sample_rate: u64 = 44_100;
    let packed: u64 = (sample_rate << 44) | (1 << 41) | (15 << 36) | (sample_rate * seconds);
    info.extend_from_slice(&packed.to_be_bytes());
    info.extend_from_slice(&[0u8; 16]);
    blocks.push((0, info));

    let mut comments = Vec::new();
    let vendor = b"podkassetnik-test";
    comments.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    comments.extend_from_slice(vendor);
    comments.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (key, value) in tags {
        let entry = format!("{key}={value}");
        comments.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        comments.extend_from_slice(entry.as_bytes());
    }
    blocks.push((4, comments));

    if let Some(data) = picture {
        let mut pic = Vec::new();
        pic.extend_from_slice(&3u32.to_be_bytes()); // передняя обложка
        let mime = b"image/png";
        pic.extend_from_slice(&(mime.len() as u32).to_be_bytes());
        pic.extend_from_slice(mime);
        pic.extend_from_slice(&0u32.to_be_bytes()); // описание
        for _ in 0..4 {
            pic.extend_from_slice(&1u32.to_be_bytes()); // ширина, высота, глубина, цвета
        }
        pic.extend_from_slice(&(data.len() as u32).to_be_bytes());
        pic.extend_from_slice(data);
        blocks.push((6, pic));
    }

    let mut out = b"fLaC".to_vec();
    let last = blocks.len() - 1;
    for (i, (kind, body)) in blocks.into_iter().enumerate() {
        let flag = if i == last { 0x80 } else { 0 };
        out.push(flag | kind);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&body);
    }
    out.extend(std::iter::repeat_n(0u8, 4096));
    out
}

/// MP3: кадры MPEG-1 Layer III 128 кбит/с 44,1 кГц (тишина), затем тег ID3v2 через lofty.
pub fn write_mp3(path: &Path, tags: &[(lofty::tag::ItemKey, &str)], frames: usize) {
    let mut data = Vec::new();
    for _ in 0..frames {
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
        data.extend(std::iter::repeat_n(0u8, 417 - 4));
    }
    std::fs::write(path, data).unwrap();
    if !tags.is_empty() {
        use lofty::config::WriteOptions;
        use lofty::tag::{Tag, TagExt, TagType};
        let mut tag = Tag::new(TagType::Id3v2);
        for (key, value) in tags {
            tag.insert_text(*key, (*value).to_owned());
        }
        tag.save_to_path(path, WriteOptions::default()).unwrap();
    }
}

pub fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Типичный трек: название, исполнитель, альбом, исполнитель альбома, номер.
pub fn track(title: &str, artist: &str, album: &str, album_artist: &str, no: u32) -> Vec<u8> {
    flac(
        &[
            ("TITLE", title),
            ("ARTIST", artist),
            ("ALBUM", album),
            ("ALBUMARTIST", album_artist),
            ("TRACKNUMBER", &no.to_string()),
            ("DATE", "2004-05-01"),
            ("GENRE", "Hip-Hop"),
        ],
        None,
        3,
    )
}

/// Синтетическая база Navidrome с нужными сканеру столбцами, в режиме WAL, как настоящая.
pub struct NavFixture {
    pub tracks: Vec<(&'static str, &'static str, &'static str, &'static str, bool)>,
    pub albums: Vec<(&'static str, &'static str)>,
    pub artists: Vec<(&'static str, &'static str, bool)>,
}

impl NavFixture {
    pub fn write(&self, path: &Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE media_file (id TEXT PRIMARY KEY, path TEXT, album_id TEXT, created_at DATETIME, missing BOOL);
             CREATE TABLE album (id TEXT PRIMARY KEY, created_at DATETIME);
             CREATE TABLE artist (id TEXT PRIMARY KEY, name TEXT, missing BOOL);",
        )
        .unwrap();
        for (id, path, album, created, missing) in &self.tracks {
            conn.execute(
                "INSERT INTO media_file VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, path, album, created, missing],
            )
            .unwrap();
        }
        for (id, created) in &self.albums {
            conn.execute(
                "INSERT INTO album VALUES (?1, ?2)",
                rusqlite::params![id, created],
            )
            .unwrap();
        }
        for (id, name, missing) in &self.artists {
            conn.execute(
                "INSERT INTO artist VALUES (?1, ?2, ?3)",
                rusqlite::params![id, name, missing],
            )
            .unwrap();
        }
        // Соединение не закрываем до конца записи: часть данных остаётся в журнале WAL, как у живой базы.
        std::mem::forget(conn);
    }
}
