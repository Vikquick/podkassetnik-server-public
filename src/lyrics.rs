//! Тексты песен: файлы `.lrc`/`.txt` рядом со звуком, поля текста в тегах, кадры `USLT`/`SYLT` в MP3.
//! Читаются из файла при запросе; в базе не хранятся.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use lofty::config::ParseOptions;
use lofty::file::FileType;
use lofty::flac::FlacFile;
use lofty::id3::v2::{Frame, FrameFlags, SynchronizedTextFrame, TimestampFormat};
use lofty::mpeg::MpegFile;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::ItemKey;

/// Файл текста больше этого — не текст.
const SIDECAR_LIMIT: u64 = 1024 * 1024;
/// Метки LRC без времени; прочие `[…: …]` — часть текста (`[Hook: Drake]`).
const METADATA: &[&str] = &[
    "ar", "al", "ti", "au", "by", "re", "ve", "la", "lang", "length", "offset", "tool", "id", "#",
];
/// Язык не указан.
pub const UNKNOWN_LANG: &str = "xxx";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Миллисекунды от начала; `None` — у простого текста.
    pub start: Option<u64>,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lyrics {
    pub lang: String,
    pub synced: bool,
    /// Сдвиг из LRC, мс: положительный — строки раньше.
    pub offset: i64,
    pub lines: Vec<Line>,
    /// Исполнитель и название из меток LRC `[ar:]` и `[ti:]`: их Navidrome показывает вместо тегов.
    pub artist: Option<String>,
    pub title: Option<String>,
}

impl Lyrics {
    /// Простой текст: строки через перевод строки.
    pub fn plain(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.value.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn has_words(&self) -> bool {
        self.lines.iter().any(|l| !l.value.trim().is_empty())
    }
}

/// Метка времени `мм:сс`, `мм:сс.хх`, `мм:сс.ххх` или `мм:сс:хх` → миллисекунды.
fn timestamp(tag: &str) -> Option<u64> {
    let (minutes, rest) = tag.split_once(':')?;
    let minutes: u64 = minutes.trim().parse().ok()?;
    let (seconds, fraction) = match rest.find(['.', ':']) {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let seconds: u64 = seconds.trim().parse().ok()?;
    if seconds >= 60 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction[..3].parse::<u64>().ok()?,
    };
    Some((minutes * 60 + seconds) * 1000 + millis)
}

/// Убрать метки слов `<мм:сс.хх>` из расширенного LRC.
fn strip_word_marks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        let inside = &rest[open + 1..open + close];
        out.push_str(&rest[..open]);
        if timestamp(inside).is_none() {
            out.push_str(&rest[open..=open + close]);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// HTML-сущности (`&quot;`, `&amp;`, `&#39;`…), которые приносят тексты с сайтов:
/// Navidrome их раскрывает, иначе на экране видно `&quot;` вместо кавычек.
fn unescape_html(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('&') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| {
                let name = &rest[1..=end];
                let ch = match name {
                    "quot" => Some('"'),
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "apos" => Some('\''),
                    "nbsp" => Some('\u{a0}'),
                    _ => name
                        .strip_prefix("#x")
                        .or_else(|| name.strip_prefix("#X"))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| name.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                        .and_then(char::from_u32),
                };
                ch.map(|c| (c, end + 2))
            });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Текст: LRC (со временем строк) становится синхронным, иначе — простой по строкам.
pub fn parse(text: &str, lang: &str) -> Option<Lyrics> {
    let text = unescape_html(text);
    let mut timed: Vec<Line> = Vec::new();
    let mut plain: Vec<Line> = Vec::new();
    let mut offset = 0i64;
    let (mut artist, mut title) = (None, None);
    for raw in text.lines() {
        let mut rest = raw.trim_end_matches('\r').trim_start();
        let mut stamps = Vec::new();
        let mut metadata = false;
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let tag = &rest[1..close];
            if let Some(ms) = timestamp(tag) {
                stamps.push(ms);
            } else if let Some((key, value)) = tag.split_once(':')
                && METADATA.contains(&key.trim().to_ascii_lowercase().as_str())
            {
                let value = value.trim();
                if key.eq_ignore_ascii_case("offset") {
                    offset = value.trim_start_matches('+').parse().unwrap_or(0);
                } else if key.trim().eq_ignore_ascii_case("ar") && !value.is_empty() {
                    artist = Some(value.to_owned());
                } else if key.trim().eq_ignore_ascii_case("ti") && !value.is_empty() {
                    title = Some(value.to_owned());
                }
                metadata = true;
            } else {
                break;
            }
            rest = &rest[close + 1..];
        }
        let value = strip_word_marks(rest).trim().to_owned();
        if !stamps.is_empty() {
            for start in stamps {
                timed.push(Line {
                    start: Some(start),
                    value: value.clone(),
                });
            }
        } else if !metadata {
            plain.push(Line { start: None, value });
        }
    }
    let lyrics = if timed.is_empty() {
        // Пустые строки простого текста не показываются (так и у Navidrome).
        plain.retain(|l| !l.value.is_empty());
        Lyrics {
            lang: lang.to_owned(),
            synced: false,
            offset: 0,
            lines: plain,
            artist,
            title,
        }
    } else {
        timed.sort_by_key(|l| l.start);
        Lyrics {
            lang: lang.to_owned(),
            synced: true,
            offset,
            lines: timed,
            artist,
            title,
        }
    };
    lyrics.has_words().then_some(lyrics)
}

/// Windows-1251, верхняя половина таблицы (0x80–0xBF); 0xC0–0xFF — «А»…«я» подряд.
const CP1251_HIGH: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039,
    0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0xFFFD, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408,
    0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB,
    0x0458, 0x0405, 0x0455, 0x0457,
];

fn cp1251(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0..=0x7F => b as char,
            0x80..=0xBF => {
                char::from_u32(CP1251_HIGH[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}')
            }
            _ => char::from_u32(0x0410 + (b - 0xC0) as u32).unwrap_or('\u{FFFD}'),
        })
        .collect()
}

/// Байты файла текста → строка: BOM UTF-8/UTF-16, затем UTF-8, иначе Windows-1251.
pub fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return utf16(rest, false);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => cp1251(bytes),
    }
}

/// Файлы текста рядом: `<имя>.lrc`, затем `<имя>.txt`, регистр расширения любой.
fn sidecars(audio: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (audio.parent(), audio.file_stem()) else {
        return Vec::new();
    };
    let stem = stem.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u8, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let rank = match path
                .extension()?
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str()
            {
                "lrc" => 0,
                "txt" => 1,
                _ => return None,
            };
            (path.file_stem()?.to_string_lossy() == stem).then_some((rank, path))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, p)| p).collect()
}

fn lang_of(code: &[u8; 3]) -> String {
    let lang = String::from_utf8_lossy(code)
        .trim_matches(char::from(0))
        .trim()
        .to_ascii_lowercase();
    if lang.is_empty() || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        UNKNOWN_LANG.to_owned()
    } else {
        lang
    }
}

/// Кадры `SYLT` и `USLT` у MP3.
fn from_id3(path: &Path, out: &mut Vec<Lyrics>) -> Result<()> {
    let mut file = File::open(path)?;
    let mpeg = MpegFile::read_from(&mut file, ParseOptions::new().read_properties(false))?;
    let Some(tag) = mpeg.id3v2() else {
        return Ok(());
    };
    for frame in tag {
        match frame {
            Frame::Binary(binary) if frame.id().as_str() == "SYLT" => {
                let Ok(sylt) = SynchronizedTextFrame::parse(&binary.data, FrameFlags::default())
                else {
                    continue;
                };
                if sylt.timestamp_format != TimestampFormat::MS {
                    continue;
                }
                let lines: Vec<Line> = sylt
                    .content
                    .iter()
                    .map(|(start, text)| Line {
                        start: Some(u64::from(*start)),
                        value: unescape_html(text.trim_matches(['\n', '\r']).trim()).into_owned(),
                    })
                    .collect();
                let lyrics = Lyrics {
                    lang: lang_of(&sylt.language),
                    synced: true,
                    offset: 0,
                    lines,
                    artist: None,
                    title: None,
                };
                if lyrics.has_words() {
                    out.push(lyrics);
                }
            }
            Frame::UnsynchronizedText(uslt) => {
                out.extend(parse(&uslt.content, &lang_of(&uslt.language)));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Поля текста FLAC: `LYRICS`, `UNSYNCEDLYRICS`, `UNSYNCED LYRICS` (регистр любой).
fn from_flac(path: &Path, out: &mut Vec<Lyrics>) -> Result<()> {
    let mut file = File::open(path)?;
    let flac = FlacFile::read_from(
        &mut file,
        ParseOptions::new()
            .read_properties(false)
            .read_cover_art(false),
    )?;
    let Some(comments) = flac.vorbis_comments() else {
        return Ok(());
    };
    for (key, value) in comments.items() {
        let key = key.to_ascii_uppercase();
        if key == "LYRICS" || key == "UNSYNCEDLYRICS" || key == "UNSYNCED LYRICS" {
            out.extend(parse(value, UNKNOWN_LANG));
        }
    }
    Ok(())
}

/// Поля текста в тегах прочих форматов (M4A и другие).
fn from_tags(path: &Path, out: &mut Vec<Lyrics>) -> Result<()> {
    let tagged = Probe::open(path)?
        .options(
            ParseOptions::new()
                .read_properties(false)
                .read_cover_art(false),
        )
        .read()?;
    for tag in tagged.tags() {
        for item in tag.items() {
            if matches!(item.key(), ItemKey::Lyrics | ItemKey::UnsyncLyrics)
                && let Some(text) = item.value().text()
            {
                out.extend(parse(text, &lang_of(item.lang())));
            }
        }
    }
    Ok(())
}

/// Все тексты трека по порядку источников, без повторов.
pub fn read(audio: &Path) -> Result<Vec<Lyrics>> {
    let mut found = Vec::new();
    for sidecar in sidecars(audio) {
        let size = std::fs::metadata(&sidecar)
            .map(|m| m.len())
            .unwrap_or(u64::MAX);
        if size > SIDECAR_LIMIT {
            continue;
        }
        let bytes = std::fs::read(&sidecar)
            .with_context(|| format!("не читается {}", sidecar.display()))?;
        found.extend(parse(&decode(&bytes), UNKNOWN_LANG));
    }
    let kind = Probe::open(audio)
        .ok()
        .and_then(|p| p.guess_file_type().ok())
        .and_then(|p| p.file_type());
    let mut embedded = Vec::new();
    let tags = match kind {
        Some(FileType::Mpeg) => from_id3(audio, &mut embedded),
        Some(FileType::Flac) => from_flac(audio, &mut embedded),
        Some(_) => from_tags(audio, &mut embedded),
        None => Ok(()),
    };
    if let Err(error) = tags {
        tracing::debug!(error = %format!("{error:#}"), path = %audio.display(), "теги текста не читаются");
    }
    // Тексты из тегов Navidrome отдаёт по языкам: `eng` раньше `xxx`.
    embedded.sort_by(|a, b| a.lang.cmp(&b.lang));
    found.extend(embedded);
    // Один и тот же текст на разных языках — разные записи (так и у Navidrome).
    let mut unique: Vec<Lyrics> = Vec::new();
    for lyrics in found {
        if !unique
            .iter()
            .any(|u| u.lines == lyrics.lines && u.lang == lyrics.lang)
        {
            unique.push(lyrics);
        }
    }
    Ok(unique)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_entities_are_decoded() {
        let text = "She said &quot;I&#39;m lost&quot; &amp; &#x41;&nbsp;&bogus; & done";
        let lyrics = parse(text, "xxx").unwrap();
        assert_eq!(
            lyrics.lines[0].value,
            "She said \"I'm lost\" & A\u{a0}&bogus; & done"
        );
    }

    #[test]
    fn timestamps() {
        assert_eq!(timestamp("00:12.50"), Some(12_500));
        assert_eq!(timestamp("01:02"), Some(62_000));
        assert_eq!(timestamp("1:02.5"), Some(62_500));
        assert_eq!(timestamp("00:01.234"), Some(1_234));
        assert_eq!(timestamp("00:01:23"), Some(1_230));
        assert_eq!(timestamp("10:75.00"), None);
        assert_eq!(timestamp("ar:Каста"), None);
        assert_eq!(timestamp("offset:+200"), None);
    }

    #[test]
    fn lrc_with_offset_repeats_metadata_and_word_marks() {
        let text = "[ar:Каста]\n[ti:Вокруг шум]\n[offset:+200]\n\n[00:30.00][01:10.00]Припев\n[00:12.50]Пер<00:13.00>вая\nбез времени\n[00:20.00]";
        let lyrics = parse(text, "xxx").unwrap();
        assert!(lyrics.synced);
        assert_eq!(lyrics.offset, 200);
        let lines: Vec<(Option<u64>, &str)> = lyrics
            .lines
            .iter()
            .map(|l| (l.start, l.value.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (Some(12_500), "Первая"),
                (Some(20_000), ""),
                (Some(30_000), "Припев"),
                (Some(70_000), "Припев"),
            ]
        );
    }

    #[test]
    fn plain_text_and_empty() {
        let lyrics = parse("\n\nПервая строка\n\nВторая [не метка]\n\n", "rus").unwrap();
        assert!(!lyrics.synced);
        // Пустые строки внутри простого текста не показываются, как у Navidrome.
        assert_eq!(lyrics.plain(), "Первая строка\nВторая [не метка]");
        assert!(lyrics.lines.iter().all(|l| l.start.is_none()));
        assert_eq!(parse("  \n\n", "xxx"), None);
        assert_eq!(parse("[ar:Только метаданные]\n[00:01.00]", "xxx"), None);
        let sections = parse("[Hook: Drake]\nСтрока\n[Куплет 1]", "xxx").unwrap();
        assert_eq!(sections.plain(), "[Hook: Drake]\nСтрока\n[Куплет 1]");
    }

    #[test]
    fn encodings() {
        assert_eq!(decode("Привет".as_bytes()), "Привет");
        assert_eq!(decode(b"\xEF\xBB\xBFok"), "ok");
        assert_eq!(
            decode(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, 0x20, 0xA8, 0xB8, 0xB9]),
            "Привет Ёё№"
        );
        let mut le = vec![0xFF, 0xFE];
        le.extend("Шум".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&le), "Шум");
        let mut be = vec![0xFE, 0xFF];
        be.extend("Шум".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode(&be), "Шум");
    }

    #[test]
    fn languages() {
        assert_eq!(lang_of(b"eng"), "eng");
        assert_eq!(lang_of(b"RUS"), "rus");
        assert_eq!(lang_of(b"\0\0\0"), "xxx");
        assert_eq!(lang_of(b"XXX"), "xxx");
    }
}
