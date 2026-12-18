//! Плейлисты из файлов `.m3u` и `.m3u8` в папке музыки, как у Navidrome: имя — имя файла,
//! пути — относительно папки файла (или полные, внутри папки музыки), отсутствующие треки
//! пропускаются, порядок и повторы сохраняются. Плейлист перечитывается, когда меняется файл.
//! Файлы только читаются.

use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};

use super::own_id;

pub const EXTENSIONS: &[&str] = &["m3u", "m3u8"];

pub fn is_playlist(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Файл плейлиста на диске: путь относительно папки музыки, размер и время изменения.
#[derive(Debug, Clone)]
pub struct PlaylistFile {
    pub rel: String,
    pub abs: PathBuf,
    pub size: i64,
    pub mtime: i64,
}

/// Убирает `.` и `..`; выход выше папки музыки — `None`.
fn normalize(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Пути треков из текста плейлиста — относительно папки музыки.
pub fn entries(text: &str, playlist_rel: &str, music_dir: &Path) -> Vec<String> {
    let base = Path::new(playlist_rel).parent().unwrap_or(Path::new(""));
    let root = music_dir.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.contains("://") {
            continue;
        }
        let line = line.replace('\\', "/");
        let rel = if let Some(inside) = line.strip_prefix(root).filter(|rest| rest.starts_with('/'))
        {
            normalize(Path::new(inside.trim_start_matches('/')))
        } else if line.starts_with('/') {
            None
        } else {
            normalize(&base.join(&line))
        };
        if let Some(rel) = rel {
            out.push(rel);
        }
    }
    out
}

/// Сведения о плейлисте Navidrome, заведённом из файла: путь относительно папки музыки → id.
pub type NavPlaylists = std::collections::HashMap<String, String>;

/// Создаёт или перечитывает плейлисты из файлов. Владелец новых — первый пользователь сервера;
/// пока пользователей нет, плейлисты ждут. Возвращает число созданных и перечитанных.
pub fn sync(
    tx: &Transaction,
    files: &[PlaylistFile],
    music_dir: &Path,
    navidrome: Option<&NavPlaylists>,
) -> Result<usize> {
    let owner: Option<i64> = tx
        .query_row("SELECT id FROM users ORDER BY id LIMIT 1", [], |r| r.get(0))
        .optional()?;
    let mut changed = 0;
    for file in files {
        let known: Option<(String, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT id, file_size, file_mtime FROM playlists WHERE path = ?1",
                [&file.rel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((_, Some(size), Some(mtime))) = &known
            && *size == file.size
            && *mtime == file.mtime
        {
            continue;
        }
        let bytes = match std::fs::read(&file.abs) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(path = %file.rel, %error, "плейлист не читается");
                continue;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut tracks = Vec::new();
        let mut lookup = tx.prepare("SELECT id FROM tracks WHERE path = ?1 AND NOT missing")?;
        for rel in entries(&text, &file.rel, music_dir) {
            if let Some(id) = lookup
                .query_row([&rel], |r| r.get::<_, String>(0))
                .optional()?
            {
                tracks.push(id);
            }
        }
        let id = match known {
            Some((id, _, _)) => {
                tx.execute(
                    "UPDATE playlists SET file_size = ?2, file_mtime = ?3,
                        changed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                     WHERE id = ?1",
                    params![id, file.size, file.mtime],
                )?;
                id
            }
            None => {
                let Some(owner) = owner else {
                    tracing::info!(path = %file.rel, "плейлист из файла ждёт первого пользователя");
                    continue;
                };
                let taken = |id: &str| -> Result<bool> {
                    Ok(tx
                        .query_row("SELECT 1 FROM playlists WHERE id = ?1", [id], |_| Ok(()))
                        .optional()?
                        .is_some())
                };
                let id = match navidrome.and_then(|n| n.get(&file.rel)) {
                    Some(nav) if !taken(nav)? => nav.clone(),
                    _ => own_id("playlist", &file.rel),
                };
                let file_name = Path::new(&file.rel)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file.rel);
                let name = Path::new(file_name)
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or(file_name);
                tx.execute(
                    "INSERT INTO playlists (id, owner_id, name, comment, public, path, file_size, file_mtime)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7)",
                    params![
                        id,
                        owner,
                        name,
                        format!("Auto-imported from '{file_name}'"),
                        file.rel,
                        file.size,
                        file.mtime
                    ],
                )?;
                id
            }
        };
        tx.execute("DELETE FROM playlist_tracks WHERE playlist_id = ?1", [&id])?;
        let mut insert = tx.prepare(
            "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (?1, ?2, ?3)",
        )?;
        for (position, track) in tracks.iter().enumerate() {
            insert.execute(params![id, position as i64, track])?;
        }
        tracing::info!(path = %file.rel, tracks = tracks.len(), "плейлист из файла обновлён");
        changed += 1;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_like_navidrome() {
        let text = "#EXTM3U\r\n#EXTINF:1,x\r\nA/b.mp3\r\n\r\n../Up/c.flac\r\n./d.m4a\r\nA/b.mp3\r\n\
                    /music/Root/e.flac\r\n/elsewhere/f.flac\r\nhttp://x/y.mp3\r\nWin\\g.flac\r\n../../out.mp3\r\n";
        assert_eq!(
            entries(text, "Яндекс/list.m3u", Path::new("/music")),
            [
                "Яндекс/A/b.mp3",
                "Up/c.flac",
                "Яндекс/d.m4a",
                "Яндекс/A/b.mp3",
                "Root/e.flac",
                "Яндекс/Win/g.flac",
            ]
        );
        assert_eq!(
            entries("\u{feff}a.mp3", "top.m3u", Path::new("/music/")),
            ["a.mp3"]
        );
    }

    #[test]
    fn playlist_extensions() {
        assert!(is_playlist(Path::new("a/b.M3U")));
        assert!(is_playlist(Path::new("a/b.m3u8")));
        assert!(!is_playlist(Path::new("a/b.nsp")));
    }
}
