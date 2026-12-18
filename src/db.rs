//! Один файл SQLite, миграции по `PRAGMA user_version` и маленький пул соединений.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

/// Шаги миграций по порядку. Шаг N переводит базу из версии N в N+1.
/// Уже выпущенные шаги не меняются никогда — только дописываются новые.
const MIGRATIONS: &[&str] = &[
    // 1: пользователи. Пароль зашифрован ключом сервера (см. secret.rs).
    "CREATE TABLE users (
        id         INTEGER PRIMARY KEY,
        name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
        password   BLOB NOT NULL,
        created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ) STRICT;",
    // 2: библиотека. Путь трека — относительно папки музыки. Пропавшее не удаляется, а помечается.
    "CREATE TABLE artists (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
        missing    INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ) STRICT;
    CREATE TABLE albums (
        id             TEXT PRIMARY KEY,
        key            TEXT NOT NULL UNIQUE,
        name           TEXT NOT NULL,
        artist_id      TEXT NOT NULL REFERENCES artists (id),
        artist_name    TEXT NOT NULL,
        year           INTEGER,
        genre          TEXT,
        mbz_album_id   TEXT,
        cover_track_id TEXT,
        missing        INTEGER NOT NULL DEFAULT 0,
        created_at     TEXT NOT NULL,
        updated_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ) STRICT;
    CREATE INDEX albums_artist ON albums (artist_id);
    CREATE TABLE tracks (
        id            TEXT PRIMARY KEY,
        path          TEXT NOT NULL UNIQUE,
        size          INTEGER NOT NULL,
        mtime         INTEGER NOT NULL,
        title         TEXT NOT NULL,
        artist        TEXT NOT NULL,
        artist_id     TEXT NOT NULL REFERENCES artists (id),
        album         TEXT NOT NULL,
        album_id      TEXT NOT NULL REFERENCES albums (id),
        album_artist  TEXT NOT NULL,
        track_no      INTEGER,
        disc_no       INTEGER,
        disc_subtitle TEXT,
        year          INTEGER,
        genre         TEXT,
        mbz_album_id  TEXT,
        mbz_track_id  TEXT,
        duration      REAL NOT NULL,
        bit_rate      INTEGER,
        bit_depth     INTEGER,
        sample_rate   INTEGER,
        channels      INTEGER,
        suffix        TEXT NOT NULL,
        has_cover     INTEGER NOT NULL,
        missing       INTEGER NOT NULL DEFAULT 0,
        created_at    TEXT NOT NULL,
        updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ) STRICT;
    CREATE INDEX tracks_album ON tracks (album_id);
    CREATE INDEX tracks_artist ON tracks (artist_id);",
    // 3: поисковый указатель (см. library/search.rs). Регистр снимается для любых букв,
    // а «й» и «ё» остаются собой: remove_diacritics 0.
    "CREATE VIRTUAL TABLE tracks_fts USING fts5(
        id UNINDEXED, title, artist, album,
        tokenize = 'unicode61 remove_diacritics 0'
    );
    CREATE VIRTUAL TABLE albums_fts USING fts5(
        id UNINDEXED, name, artist,
        tokenize = 'unicode61 remove_diacritics 0'
    );
    CREATE VIRTUAL TABLE artists_fts USING fts5(
        id UNINDEXED, name,
        tokenize = 'unicode61 remove_diacritics 0'
    );",
    // 4: личное — отметки, оценки, прослушивания; плейлисты. Внешнего ключа на треки нет:
    // пропавший трек сохраняет отметки и место в плейлисте и получает их обратно, вернувшись.
    "CREATE TABLE annotations (
        user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        kind       TEXT NOT NULL CHECK (kind IN ('track', 'album', 'artist')),
        item_id    TEXT NOT NULL,
        starred_at TEXT,
        rating     INTEGER NOT NULL DEFAULT 0,
        play_count INTEGER NOT NULL DEFAULT 0,
        played_at  TEXT,
        PRIMARY KEY (user_id, kind, item_id)
    ) STRICT;
    CREATE TABLE playlists (
        id         TEXT PRIMARY KEY,
        owner_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        name       TEXT NOT NULL,
        comment    TEXT,
        public     INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        changed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ) STRICT;
    CREATE INDEX playlists_owner ON playlists (owner_id);
    CREATE TABLE playlist_tracks (
        playlist_id TEXT NOT NULL REFERENCES playlists (id) ON DELETE CASCADE,
        position    INTEGER NOT NULL,
        track_id    TEXT NOT NULL,
        PRIMARY KEY (playlist_id, position)
    ) STRICT;",
    // 5: ссылки «Поделиться». Срок — миллисекунды с 1970 года: так его ждёт и отдаёт API.
    "CREATE TABLE shares (
        id              TEXT PRIMARY KEY,
        owner_id        INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        description     TEXT NOT NULL DEFAULT '',
        created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        expires_ms      INTEGER NOT NULL,
        last_visited_at TEXT,
        visit_count     INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE INDEX shares_owner ON shares (owner_id);
    CREATE TABLE share_items (
        share_id TEXT NOT NULL REFERENCES shares (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        kind     TEXT NOT NULL CHECK (kind IN ('track', 'album')),
        item_id  TEXT NOT NULL,
        PRIMARY KEY (share_id, position)
    ) STRICT;",
    // 6: сведения об исполнителях с Deezer. `image` — адрес скачанного фото (NULL — фото нет),
    // `similar` — JSON-список имён похожих, `fetched_at` — секунды с 1970 года.
    "CREATE TABLE artist_info (
        artist_id  TEXT PRIMARY KEY,
        found      INTEGER NOT NULL,
        image      TEXT,
        similar    TEXT NOT NULL DEFAULT '[]',
        fetched_at INTEGER NOT NULL
    ) STRICT;",
    // 7: теги по правилам Navidrome. Несколько исполнителей у трека и альбома — отдельными строками
    // (первый — основной); жанры — списком JSON; ключ исполнителя без учёта регистра любых букв
    // (NOCASE снимает регистр только у латиницы). Все файлы перечитываются при следующем сканировании.
    "ALTER TABLE artists ADD COLUMN key TEXT;
    CREATE INDEX artists_key ON artists (key);
    ALTER TABLE tracks ADD COLUMN artists TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE tracks ADD COLUMN album_artists TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE tracks ADD COLUMN genres TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE tracks ADD COLUMN original_year INTEGER;
    ALTER TABLE albums ADD COLUMN genres TEXT NOT NULL DEFAULT '[]';
    CREATE TABLE track_artists (
        track_id  TEXT NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
        position  INTEGER NOT NULL,
        artist_id TEXT NOT NULL REFERENCES artists (id),
        PRIMARY KEY (track_id, position)
    ) STRICT;
    CREATE INDEX track_artists_artist ON track_artists (artist_id);
    CREATE TABLE album_artists (
        album_id  TEXT NOT NULL REFERENCES albums (id) ON DELETE CASCADE,
        position  INTEGER NOT NULL,
        artist_id TEXT NOT NULL REFERENCES artists (id),
        PRIMARY KEY (album_id, position)
    ) STRICT;
    CREATE INDEX album_artists_artist ON album_artists (artist_id);
    INSERT INTO track_artists (track_id, position, artist_id) SELECT id, 0, artist_id FROM tracks;
    INSERT INTO album_artists (album_id, position, artist_id) SELECT id, 0, artist_id FROM albums;
    UPDATE tracks SET mtime = -1;",
    // 8: плейлисты из файлов m3u в папке музыки: путь файла и его размер и время изменения
    // на момент последнего чтения (см. library/m3u.rs).
    "ALTER TABLE playlists ADD COLUMN path TEXT;
    ALTER TABLE playlists ADD COLUMN file_size INTEGER;
    ALTER TABLE playlists ADD COLUMN file_mtime INTEGER;
    CREATE UNIQUE INDEX playlists_path ON playlists (path) WHERE path IS NOT NULL;",
    // 9: поиск как у Navidrome (см. library/search.rs): у трека — сортировочные имена и участники
    // всех ролей; указатель треков — те же колонки и веса; «ё» ищется и как «е», «é» — как «e»
    // (remove_diacritics 2). Файлы перечитываются, указатели собираются заново.
    "ALTER TABLE tracks ADD COLUMN search_tags TEXT NOT NULL DEFAULT '{}';
    DROP TABLE tracks_fts;
    DROP TABLE albums_fts;
    DROP TABLE artists_fts;
    CREATE VIRTUAL TABLE tracks_fts USING fts5(
        id UNINDEXED, title, album, artist, album_artist, sort_title, sort_album, sort_artist,
        sort_album_artist, disc_subtitle, participants, normalized,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    CREATE VIRTUAL TABLE albums_fts USING fts5(
        id UNINDEXED, name, artist,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    CREATE VIRTUAL TABLE artists_fts USING fts5(
        id UNINDEXED, name,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    UPDATE tracks SET mtime = -1;",
    // 10: номер версии библиотеки: растёт при любом изменении треков (сканирование в сервере
    // или отдельной командой). По нему сервер держит готовые ответы, которые иначе читают
    // всю таблицу треков (`getGenres`).
    "CREATE TABLE library_version (
        id      INTEGER PRIMARY KEY CHECK (id = 1),
        version INTEGER NOT NULL
    ) STRICT;
    INSERT INTO library_version (id, version) VALUES (1, 0);
    CREATE TRIGGER library_version_insert AFTER INSERT ON tracks
    BEGIN UPDATE library_version SET version = version + 1; END;
    CREATE TRIGGER library_version_delete AFTER DELETE ON tracks
    BEGIN UPDATE library_version SET version = version + 1; END;
    CREATE TRIGGER library_version_update AFTER UPDATE ON tracks
    BEGIN UPDATE library_version SET version = version + 1; END;",
    // 11: выравнивание громкости (ReplayGain) из тегов — JSON с полями `replayGain` OpenSubsonic,
    // нет тегов — NULL. Его читают приложения вроде Amperfy. Файлы перечитываются.
    "ALTER TABLE tracks ADD COLUMN replay_gain TEXT;
    UPDATE tracks SET mtime = -1;",
    // 12: громкость ещё и из тегов R128 (как у Opus) — перечитать треки, у которых её не нашлось.
    "UPDATE tracks SET mtime = -1 WHERE replay_gain IS NULL;",
    // 13: очередь воспроизведения между устройствами (см. subsonic/queue.rs): по одной на
    // пользователя — идентификаторы треков JSON-списком, номер текущего, позиция в нём (мс).
    "CREATE TABLE play_queues (
        user_id    INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
        items      TEXT NOT NULL,
        current    INTEGER NOT NULL DEFAULT 0,
        position   INTEGER NOT NULL DEFAULT 0,
        changed_at TEXT NOT NULL,
        changed_by TEXT NOT NULL DEFAULT ''
    ) STRICT;",
    // 14: обложки альбомов без своей картинки — с Deezer (см. artists.rs), файлом `albums/<id>.jpg`.
    // found = 0 — искали и не нашли: спросим снова через неделю.
    "CREATE TABLE album_art (
        album_id   TEXT PRIMARY KEY,
        found      INTEGER NOT NULL,
        fetched_at INTEGER NOT NULL
    ) STRICT;",
    // 15: по какой версии библиотеки (миграция 10) собран поисковый указатель. Сканирование
    // пишет порциями, и прерванное оставило бы указатель старым: по этому номеру следующее
    // сканирование видит, что его надо пересобрать. -1 — пересобрать при первом запуске.
    "CREATE TABLE search_state (
        id              INTEGER PRIMARY KEY CHECK (id = 1),
        library_version INTEGER NOT NULL
    ) STRICT;
    INSERT INTO search_state (id, library_version) VALUES (1, -1);",
    // 16: тексты песен из LRCLIB (см. lrclib.rs) для треков без своего текста. text NULL —
    // LRCLIB текста не знает: спросим снова через месяц.
    "CREATE TABLE online_lyrics (
        track_id   TEXT PRIMARY KEY,
        text       TEXT,
        synced     INTEGER NOT NULL DEFAULT 0,
        fetched_at INTEGER NOT NULL
    ) STRICT;",
    // 17: исполнителей с тем же именем раньше не различали (у «RAM» было фото диджея, а не
    // рэпера): найденное спросить у Deezer заново, теперь со сверкой альбомов.
    "UPDATE artist_info SET fetched_at = 0 WHERE found;",
    // 18: то же ещё раз: альбом, названный именем исполнителя, больше не довод за тёзку
    // (у Placebo было фото малоизвестной группы), и тёзок сверяется до 10.
    "UPDATE artist_info SET fetched_at = 0 WHERE found;",
];

/// Номер версии библиотеки (миграция 10): меняется при любом изменении треков.
pub fn library_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT version FROM library_version", [], |r| r.get(0))
}

/// Сколько соединений держать про запас.
const POOL_SIZE: usize = 8;
/// Предел памяти SQLite на весь процесс, байт (см. `connect`).
const SQLITE_MEMORY_LIMIT: i64 = 16 * 1024 * 1024;

/// Версия базы, которую знает эта программа.
pub fn schema_version() -> u32 {
    MIGRATIONS.len() as u32
}

#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
}

impl Db {
    /// Открывает базу (создаёт, если её нет) и доводит до версии программы.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = connect(path)?;
        migrate(&mut conn, path)?;
        Ok(Self {
            inner: Arc::new(Inner {
                path: path.to_path_buf(),
                idle: Mutex::new(vec![conn]),
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Выполняет работу с базой на этом потоке.
    pub fn with<T>(&self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let taken = self.inner.idle.lock().expect("пул базы").pop();
        let mut conn = match taken {
            Some(conn) => conn,
            None => connect(&self.inner.path)?,
        };
        let result = work(&mut conn);
        let mut idle = self.inner.idle.lock().expect("пул базы");
        if idle.len() < POOL_SIZE {
            idle.push(conn);
        }
        result
    }

    /// То же из асинхронного кода: работа уходит в отдельный поток, чтобы не держать сервер.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.with(work))
            .await
            .context("задача базы упала")?
    }
}

fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("не открывается база {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // В образе нет папки для временных файлов: без этого пересборка таблиц и большие
    // сортировки падают с «disk I/O error» (SQLITE_IOERR_GETTEMPPATH).
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // Общий предел памяти SQLite на весь процесс: у каждого из соединений пула свой кэш
    // страниц и память сортировок, и под нагрузкой в 8 потоков они вместе держали ~80 МБ.
    // Сверх предела SQLite сам отдаёт кэш; база маленькая, файл и так в кэше системы.
    conn.pragma_update(None, "soft_heap_limit", SQLITE_MEMORY_LIMIT)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection, path: &Path) -> Result<()> {
    let current: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let known = schema_version();
    if current > known {
        bail!(
            "база версии {current} новее этой программы (знает до {known}): нужна более новая версия сервера"
        );
    }
    if current > 0 && current < known {
        let copy = copy_before_migration(conn, path, current)?;
        tracing::info!(path = %copy.display(), from = current, to = known, "копия базы перед обновлением");
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let version = index as u32 + 1;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Команда, запущенная рядом с сервером, могла уже сделать этот шаг.
        let now: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if now >= version {
            continue;
        }
        tx.execute_batch(sql)
            .with_context(|| format!("миграция {version} не применилась"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        tracing::info!(version, "база обновлена");
    }
    Ok(())
}

/// Сколько копий «перед обновлением» хранить.
const KEEP_MIGRATION_COPIES: usize = 3;

/// Целая копия базы в `backups/before-v<версия>.db` рядом с ней, до первой миграции:
/// если обновление испортит данные, к копии можно вернуться. Не снялась — не обновляем.
/// Копия той же версии переснимается: старая могла остаться от прежнего отката.
fn copy_before_migration(conn: &Connection, path: &Path, version: u32) -> Result<PathBuf> {
    let dir = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("backups");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("не создаётся папка копий {}", dir.display()))?;
    let target = dir.join(format!("before-v{version}.db"));
    let partial = dir.join(format!(".before-v{version}.db.part"));
    let _ = std::fs::remove_file(&partial);
    let partial_text = partial.to_str().context("путь копии не в UTF-8")?;
    conn.execute("VACUUM INTO ?1", [partial_text])
        .with_context(|| {
            format!(
                "копия перед обновлением базы не снялась в {}",
                partial.display()
            )
        })?;
    std::fs::rename(&partial, &target)
        .with_context(|| format!("копия не переименовалась в {}", target.display()))?;
    // Оставить несколько самых свежих.
    let mut copies: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("before-v") && n.ends_with(".db"))
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    copies.sort();
    let extra = copies.len().saturating_sub(KEEP_MIGRATION_COPIES);
    for (_, old) in &copies[..extra] {
        let _ = std::fs::remove_file(old);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_database_is_copied_before_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for sql in &MIGRATIONS[..2] {
                tx.execute_batch(sql).unwrap();
            }
            tx.pragma_update(None, "user_version", 2).unwrap();
            tx.execute("INSERT INTO users (name, password) VALUES ('a', x'00')", [])
                .unwrap();
            tx.commit().unwrap();
        }
        Db::open(&path).unwrap();
        let copy = dir.path().join("backups").join("before-v2.db");
        assert_eq!(version(&copy), 2);
        let users: i64 = Connection::open(&copy)
            .unwrap()
            .query_row("SELECT count(*) FROM users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(users, 1);
        assert_eq!(version(&path), schema_version());
        // Новая база и база без миграций копий не оставляют.
        let fresh = tempfile::tempdir().unwrap();
        Db::open(&fresh.path().join("new.db")).unwrap();
        Db::open(&fresh.path().join("new.db")).unwrap();
        assert!(!fresh.path().join("backups").exists());
    }

    fn version(path: &Path) -> u32 {
        Connection::open(path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn creates_and_migrates_empty_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        Db::open(&path).unwrap();
        assert_eq!(version(&path), schema_version());
    }

    #[test]
    fn reopening_keeps_data_and_does_not_migrate_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        Db::open(&path)
            .unwrap()
            .with(|c| Ok(c.execute("INSERT INTO users (name, password) VALUES ('a', x'00')", [])?))
            .unwrap();

        let db = Db::open(&path).unwrap();
        let count: i64 = db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(version(&path), schema_version());
    }

    #[test]
    fn refuses_newer_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", schema_version() + 1)
            .unwrap();
        let error = Db::open(&path)
            .err()
            .expect("новую базу открывать нельзя")
            .to_string();
        assert!(error.contains("новее"), "{error}");
    }

    #[test]
    fn pool_hands_out_working_connections() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        // Вложенный вызов забирает второе соединение из пула.
        let n: i64 = db
            .with(|_| db.with(|c| Ok(c.query_row("SELECT 1", [], |r| r.get(0))?)))
            .unwrap();
        assert_eq!(n, 1);
    }
}
