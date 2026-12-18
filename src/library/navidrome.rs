//! Идентификаторы Navidrome. Его база живая и в режиме WAL, а папка подключена только на чтение,
//! поэтому открываем не её, а копию `navidrome.db` + `navidrome.db-wal` во временной папке.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};

use super::normalize_navidrome_time;

#[derive(Debug, Clone)]
pub struct NavTrack {
    pub id: String,
    pub album_id: String,
    pub created_at: Option<String>,
    pub missing: bool,
}

/// Снимок того, что нужно от Navidrome.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// Путь относительно папки музыки → трек.
    pub tracks: HashMap<String, NavTrack>,
    /// Идентификатор альбома → дата добавления.
    pub album_created: HashMap<String, Option<String>>,
    /// Имя живого исполнителя в нижнем регистре → идентификатор.
    pub artists: HashMap<String, String>,
    /// Идентификатор исполнителя → имя, как его пишет Navidrome.
    pub artist_names: HashMap<String, String>,
    /// Плейлисты из файлов: путь файла относительно папки музыки → идентификатор.
    pub playlists: super::m3u::NavPlaylists,
}

/// Открыть копию базы Navidrome (с журналом) только на чтение, выполнить `work` и убрать копию.
pub fn with_copy<T>(
    db: &Path,
    work_dir: &Path,
    work: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    std::fs::create_dir_all(work_dir)?;
    let copy = work_dir.join("navidrome-copy.db");
    let copy_wal = work_dir.join("navidrome-copy.db-wal");
    let cleanup = || {
        for p in [&copy, &copy_wal, &work_dir.join("navidrome-copy.db-shm")] {
            let _ = std::fs::remove_file(p);
        }
    };
    cleanup();
    let result = (|| {
        std::fs::copy(db, &copy)
            .with_context(|| format!("не копируется база Navidrome {}", db.display()))?;
        let wal = db.with_file_name(format!(
            "{}-wal",
            db.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("navidrome.db")
        ));
        if wal.exists() {
            std::fs::copy(&wal, &copy_wal).context("не копируется журнал базы Navidrome")?;
        }
        let conn = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("копия базы Navidrome не открывается")?;
        work(&conn)
    })();
    cleanup();
    result
}

impl Snapshot {
    pub fn load(db: &Path, work_dir: &Path) -> Result<Self> {
        with_copy(db, work_dir, Self::read)
    }

    pub fn read(conn: &Connection) -> Result<Self> {
        let mut snapshot = Snapshot::default();
        let mut statement =
            conn.prepare("SELECT id, path, album_id, created_at, missing FROM media_file")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                NavTrack {
                    id: row.get(0)?,
                    album_id: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    created_at: row
                        .get::<_, Option<String>>(3)?
                        .as_deref()
                        .and_then(normalize_navidrome_time),
                    missing: row.get::<_, Option<bool>>(4)?.unwrap_or(false),
                },
            ))
        })?;
        for row in rows {
            let (path, track) = row?;
            // Если путь встретился дважды, живая запись важнее пропавшей.
            match snapshot.tracks.get(&path) {
                Some(existing) if !existing.missing && track.missing => {}
                _ => {
                    snapshot.tracks.insert(path, track);
                }
            }
        }

        let mut statement = conn.prepare("SELECT id, created_at FROM album")?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })? {
            let (id, created) = row?;
            snapshot
                .album_created
                .insert(id, created.as_deref().and_then(normalize_navidrome_time));
        }

        let mut statement = conn.prepare("SELECT id, name FROM artist WHERE NOT missing")?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, name) = row?;
            snapshot
                .artists
                .entry(super::artist_key(&name))
                .or_insert_with(|| id.clone());
            snapshot.artist_names.insert(id, name);
        }
        snapshot.playlists = file_playlists(conn).unwrap_or_default();
        Ok(snapshot)
    }
}

/// Плейлисты Navidrome из файлов: путь относительно папки музыки → идентификатор.
/// Путь у Navidrome полный (`/music/…`); папка музыки — из его таблицы библиотек.
pub fn file_playlists(conn: &Connection) -> Result<HashMap<String, String>> {
    let root: String = conn.query_row("SELECT path FROM library ORDER BY id LIMIT 1", [], |r| {
        r.get(0)
    })?;
    let root = format!("{}/", root.trim_end_matches('/'));
    let mut out = HashMap::new();
    let mut statement = conn.prepare(
        "SELECT id, path FROM playlist WHERE COALESCE(path, '') <> '' ORDER BY created_at",
    )?;
    for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, path) = row?;
        if let Some(rel) = path.strip_prefix(&root) {
            out.entry(rel.to_owned()).or_insert(id);
        }
    }
    Ok(out)
}
