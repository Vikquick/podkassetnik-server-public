//! Библиотека: обход папки музыки, теги, сборка альбомов и исполнителей,
//! идентификаторы от Navidrome, обложки, сверка.

pub mod compare;
pub mod m3u;
pub mod navidrome;
pub mod raw;
pub mod scan;
pub mod search;
pub mod tags;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use md5::{Digest, Md5};

pub use scan::{ScanReport, scan};

/// Звуковые файлы, которые сервер заносит в библиотеку.
pub const AUDIO_EXTENSIONS: &[&str] = &["flac", "mp3", "m4a"];

pub const UNKNOWN_ARTIST: &str = "[Unknown Artist]";
pub const UNKNOWN_ALBUM: &str = "[Unknown Album]";
/// Исполнитель альбома-сборника без своего тега.
pub const VARIOUS_ARTISTS: &str = "Various Artists";

/// Где лежит библиотека и откуда брать идентификаторы Navidrome.
#[derive(Clone, Debug)]
pub struct Library {
    pub music_dir: PathBuf,
    pub navidrome_db: Option<PathBuf>,
    /// Папка для временной копии базы Navidrome (внутри папки данных).
    pub work_dir: PathBuf,
    /// Кэш сжатых треков (см. `transcode`): при замене файла его сжатые копии удаляются.
    pub transcode_dir: PathBuf,
    /// Два сканирования в одном процессе одновременно не идут.
    pub lock: Arc<Mutex<()>>,
}

impl Library {
    pub fn new(music_dir: &Path, navidrome_db: Option<&Path>, data_dir: &Path) -> Self {
        Self {
            music_dir: music_dir.to_path_buf(),
            navidrome_db: navidrome_db.map(Path::to_path_buf),
            work_dir: data_dir.join("tmp"),
            transcode_dir: data_dir.join("transcode"),
            lock: Arc::new(Mutex::new(())),
        }
    }
}

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.iter().any(|a| e.eq_ignore_ascii_case(a)))
}

/// Свой устойчивый идентификатор: 22 знака base62 от md5 строки `вид:значение`.
pub fn own_id(kind: &str, value: &str) -> String {
    let digest = Md5::new()
        .chain_update(kind)
        .chain_update(":")
        .chain_update(value)
        .finalize();
    base62(u128::from_be_bytes(digest.into()))
}

/// 22 знака base62 — длина и алфавит идентификаторов Navidrome.
pub fn base62(mut n: u128) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = [b'0'; 22];
    for slot in out.iter_mut().rev() {
        *slot = ALPHABET[(n % 62) as usize];
        n /= 62;
    }
    String::from_utf8(out.to_vec()).expect("base62")
}

/// Случайный идентификатор (плейлисты): 128 бит из системного генератора.
pub fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("системный генератор случайных чисел");
    base62(u128::from_be_bytes(bytes))
}

/// Ключ сборки альбома: метка MusicBrainz, иначе исполнитель альбома + название без учёта регистра.
pub fn album_key(mbz_album_id: Option<&str>, album_artist: &str, album: &str) -> String {
    match mbz_album_id.map(str::trim).filter(|m| !m.is_empty()) {
        Some(mbz) => format!("mbz:{}", mbz.to_lowercase()),
        None => format!(
            "name:{}\u{1f}{}",
            album_artist.trim().to_lowercase(),
            album.trim().to_lowercase()
        ),
    }
}

/// Ключ исполнителя: имя без учёта регистра для любых букв («КИНО» и «Кино» — один исполнитель).
pub fn artist_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Дата Navidrome `2026-09-16 09:15:37.239877544+00:00` → `2026-09-16T09:15:37.239Z`.
pub fn normalize_navidrome_time(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() < 19 || !value.is_char_boundary(19) {
        return None;
    }
    let (date_time, rest) = value.split_at(19);
    let date_time = date_time.replacen(' ', "T", 1);
    let millis: String = rest
        .strip_prefix('.')
        .map(|r| r.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    let millis = format!("{millis:0<3}");
    Some(format!("{date_time}.{}Z", &millis[..3]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_ids_are_stable_and_22_chars() {
        let a = own_id("track", "GUF/05.flac");
        assert_eq!(a.len(), 22);
        assert_eq!(a, own_id("track", "GUF/05.flac"));
        assert_ne!(a, own_id("track", "GUF/06.flac"));
        assert_ne!(a, own_id("album", "GUF/05.flac"));
    }

    #[test]
    fn album_keys() {
        assert_eq!(album_key(Some("ABC-1"), "x", "y"), "mbz:abc-1");
        assert_eq!(
            album_key(Some(" "), "GUF", "Город дорог"),
            album_key(None, "guf", "город дорог")
        );
        assert_ne!(album_key(None, "A", "B"), album_key(None, "A", "C"));
    }

    #[test]
    fn artist_keys() {
        assert_eq!(artist_key(" КИНО "), artist_key("Кино"));
        assert_ne!(artist_key("Кино"), artist_key("Кина"));
    }

    #[test]
    fn navidrome_times() {
        assert_eq!(
            normalize_navidrome_time("2026-09-16 09:15:37.239877544+00:00").as_deref(),
            Some("2026-09-16T09:15:37.239Z")
        );
        assert_eq!(
            normalize_navidrome_time("2026-09-16 09:15:37+00:00").as_deref(),
            Some("2026-09-16T09:15:37.000Z")
        );
        assert_eq!(normalize_navidrome_time("bad"), None);
    }

    #[test]
    fn audio_extensions() {
        assert!(is_audio(Path::new("a/b.FLAC")));
        assert!(is_audio(Path::new("a/b.mp3")));
        assert!(is_audio(Path::new("a/b.m4a")));
        assert!(!is_audio(Path::new("a/b.lrc")));
        assert!(!is_audio(Path::new("a/flac")));
    }
}
