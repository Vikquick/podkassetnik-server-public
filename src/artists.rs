//! Сведения с Deezer: фото и похожие исполнители, обложки альбомов без своей картинки.
//! Открытый API без ключа, как у Navidrome. Ответы запоминаются в базе (`artist_info`, `album_art`),
//! картинки — файлами в `<data_dir>/artists` и `<data_dir>/albums`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::covers;
use crate::db::Db;

/// Сколько помнить найденное и не найденное, в секундах.
const FOUND_FOR: i64 = 30 * 24 * 3600;
const MISSING_FOR: i64 = 7 * 24 * 3600;
/// Не чаще одного запроса за столько: у Deezer предел 50 запросов за 5 секунд.
const PACE: Duration = Duration::from_millis(150);
/// После сетевой ошибки Deezer не спрашивается столько.
const PAUSE: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(5);
const PICTURE_LIMIT: u64 = 10 * 1024 * 1024;

/// В фоновой очереди альбом отличается от исполнителя этой приставкой.
const ALBUM_JOB: &str = "album:";
/// Сколько одноимённых исполнителей Deezer сверять по альбомам: все из первой страницы
/// поиска (у «Jem» нужная певица была седьмой).
const CANDIDATES: usize = 10;

/// Что известно об исполнителе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub found: bool,
    /// Есть ли сохранённое фото.
    pub photo: bool,
    /// Имена похожих исполнителей по порядку похожести.
    pub similar: Vec<String>,
    /// Пора ли спросить заново.
    pub stale: bool,
}

/// HTTP-клиент для внешних служб: таймаут, без ошибок на коды ответа.
pub fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .user_agent(concat!("podkassetnik-server/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Имена сравниваются без учёта регистра и пробелов по краям.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

#[derive(Clone)]
pub struct Artists {
    inner: Arc<Inner>,
}

struct Inner {
    enabled: bool,
    deezer: String,
    dir: PathBuf,
    albums_dir: PathBuf,
    db: Db,
    agent: ureq::Agent,
    next: Mutex<Instant>,
    paused_until: Mutex<Option<Instant>>,
    pending: Mutex<HashSet<String>>,
    queue: Mutex<Option<Sender<String>>>,
}

impl Artists {
    /// `enabled = false` — Deezer не спрашивается, отдаётся только сохранённое.
    pub fn new(db: Db, data_dir: &Path, deezer: &str, enabled: bool) -> Self {
        let inner = Arc::new(Inner {
            enabled,
            deezer: deezer.trim_end_matches('/').to_owned(),
            dir: data_dir.join("artists"),
            albums_dir: data_dir.join("albums"),
            db,
            agent: agent(TIMEOUT),
            next: Mutex::new(Instant::now()),
            paused_until: Mutex::new(None),
            pending: Mutex::new(HashSet::new()),
            queue: Mutex::new(None),
        });
        Self { inner }
    }

    /// Что сохранено об исполнителе, без запросов наружу.
    pub fn cached(conn: &Connection, artist_id: &str) -> Result<Option<Info>> {
        Ok(conn
            .query_row(
                "SELECT found, image IS NOT NULL, similar, fetched_at FROM artist_info WHERE artist_id = ?1",
                [artist_id],
                |r| {
                    let found: bool = r.get(0)?;
                    let similar: String = r.get(2)?;
                    let fetched: i64 = r.get(3)?;
                    let keep = if found { FOUND_FOR } else { MISSING_FOR };
                    Ok(Info {
                        found,
                        photo: r.get(1)?,
                        similar: serde_json::from_str(&similar).unwrap_or_default(),
                        stale: now() - fetched >= keep,
                    })
                },
            )
            .optional()?)
    }

    /// То же из своей базы этого сервера.
    pub fn info_cached(&self, artist_id: &str) -> Result<Option<Info>> {
        self.inner.db.with(|c| Self::cached(c, artist_id))
    }

    /// Сведения об исполнителе; устаревшие или отсутствующие — спросить у Deezer (ждёт ответа).
    /// Deezer недоступен — то, что сохранено (или `None`).
    pub fn info(&self, artist_id: &str) -> Result<Option<Info>> {
        let cached = self.inner.db.with(|c| Self::cached(c, artist_id))?;
        if cached.as_ref().is_some_and(|i| !i.stale) || !self.inner.enabled {
            return Ok(cached);
        }
        match self.fetch(artist_id) {
            Ok(()) => self.inner.db.with(|c| Self::cached(c, artist_id)),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "Deezer не ответил");
                Ok(cached)
            }
        }
    }

    /// Поставить исполнителя в фоновую очередь, если о нём нечего сказать или пора обновить.
    pub fn request(&self, artist_id: &str) {
        if !self.inner.enabled {
            return;
        }
        if !self
            .inner
            .pending
            .lock()
            .expect("очередь")
            .insert(artist_id.to_owned())
        {
            return;
        }
        let mut queue = self.inner.queue.lock().expect("очередь");
        let sender = queue.get_or_insert_with(|| {
            let (sender, receiver) = channel::<String>();
            // Слабая ссылка: поток не держит сервер, и с его концом очередь закрывается.
            let weak = Arc::downgrade(&self.inner);
            std::thread::Builder::new()
                .name("artists".into())
                .spawn(move || {
                    while let Ok(id) = receiver.recv() {
                        let Some(inner) = weak.upgrade() else {
                            break;
                        };
                        let worker = Artists { inner };
                        let done = match id.strip_prefix(ALBUM_JOB) {
                            Some(album) => worker.fetch_album(album),
                            None => worker.fetch(&id),
                        };
                        if let Err(error) = done {
                            tracing::debug!(error = %format!("{error:#}"), "Deezer: фон");
                        }
                        worker.inner.pending.lock().expect("очередь").remove(&id);
                    }
                })
                .expect("поток сведений об исполнителях");
            sender
        });
        if sender.send(artist_id.to_owned()).is_err() {
            self.inner
                .pending
                .lock()
                .expect("очередь")
                .remove(artist_id);
        }
    }

    /// Поставить в фоновую очередь всех исполнителей библиотеки, о которых нечего сказать или пора обновить.
    /// Так фото и связи готовы до первого открытия. Возвращает, сколько поставлено.
    pub fn request_missing(&self) -> Result<usize> {
        if !self.inner.enabled {
            return Ok(0);
        }
        let ids: Vec<String> = self.inner.db.with(|c| {
            let mut statement = c.prepare(
                "SELECT ar.id FROM artists ar LEFT JOIN artist_info i ON i.artist_id = ar.id
                 WHERE NOT ar.missing
                   AND EXISTS (SELECT 1 FROM tracks t WHERE t.artist_id = ar.id AND NOT t.missing)
                   AND (i.artist_id IS NULL
                        OR ?1 - i.fetched_at >= CASE WHEN i.found THEN ?2 ELSE ?3 END)
                 ORDER BY ar.name",
            )?;
            let rows = statement.query_map(params![now(), FOUND_FOR, MISSING_FOR], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        for id in &ids {
            self.request(id);
        }
        Ok(ids.len())
    }

    /// Поставить в фоновую очередь альбомы без своей обложки, которые ещё не искали
    /// или не нашли давно. Найденная обложка второй раз не ищется. Возвращает, сколько поставлено.
    pub fn request_missing_albums(&self) -> Result<usize> {
        if !self.inner.enabled {
            return Ok(0);
        }
        let ids: Vec<String> = self.inner.db.with(|c| {
            let mut statement = c.prepare(
                "SELECT a.id FROM albums a LEFT JOIN album_art x ON x.album_id = a.id
                 WHERE NOT a.missing AND a.cover_track_id IS NULL
                   AND EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = a.id AND NOT t.missing)
                   AND (x.album_id IS NULL OR (NOT x.found AND ?1 - x.fetched_at >= ?2))
                 ORDER BY a.artist_name, a.name",
            )?;
            let rows = statement.query_map(params![now(), MISSING_FOR], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        for id in &ids {
            self.request(&format!("{ALBUM_JOB}{id}"));
        }
        Ok(ids.len())
    }

    /// Фото исполнителя размером `size` (`None` — исходное): тип и байты.
    pub fn photo(&self, artist_id: &str, size: Option<u32>) -> Result<Option<(String, Vec<u8>)>> {
        stored_picture(&self.inner.dir, artist_id, size)
    }

    /// Обложка альбома с Deezer размером `size` (`None` — исходная): тип и байты.
    pub fn album_cover(
        &self,
        album_id: &str,
        size: Option<u32>,
    ) -> Result<Option<(String, Vec<u8>)>> {
        stored_picture(&self.inner.albums_dir, album_id, size)
    }

    /// Найти обложку альбома на Deezer и сохранить. Совпасть должны и исполнитель, и название
    /// (без кавычек, дефисов, «the» и хвостов в скобках): чужая обложка хуже никакой.
    fn fetch_album(&self, album_id: &str) -> Result<()> {
        let found: Option<(String, String)> = self.inner.db.with(|c| {
            Ok(c.query_row(
                "SELECT name, artist_name FROM albums WHERE id = ?1",
                [album_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })?;
        let Some((name, artist)) = found else {
            return Ok(());
        };
        let names = artist_names(&artist);
        let shortest = names
            .iter()
            .min_by_key(|n| n.len())
            .cloned()
            .unwrap_or_default();
        let queries = [
            format!("artist:\"{artist}\" album:\"{name}\""),
            format!("{artist} {name}"),
            format!("{shortest} {}", bare_title(&name)),
        ];
        let mut cover = None;
        for query in &queries {
            let answer = self.get_json(
                &format!("{}/search/album", self.inner.deezer),
                &[("q", query), ("limit", "25")],
            )?;
            cover = pick_cover(&answer, &name, &names);
            if cover.is_some() {
                break;
            }
        }
        let path = self.inner.albums_dir.join(format!("{album_id}.jpg"));
        let saved = match &cover {
            Some(url) => match self.download(&self.inner.albums_dir, &path, url) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "обложка альбома не скачалась");
                    false
                }
            },
            None => false,
        };
        self.inner.db.with(|c| {
            c.execute(
                "INSERT INTO album_art (album_id, found, fetched_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (album_id) DO UPDATE SET found = ?2, fetched_at = ?3",
                params![album_id, saved, now()],
            )?;
            Ok(())
        })?;
        forget_sizes(&self.inner.albums_dir, album_id);
        if !saved {
            let _ = std::fs::remove_file(&path);
        }
        Ok(())
    }

    /// Спросить Deezer и сохранить ответ. Ошибка — сеть или Deezer; не найденный исполнитель — не ошибка.
    fn fetch(&self, artist_id: &str) -> Result<()> {
        let name: Option<String> = self.inner.db.with(|c| {
            Ok(
                c.query_row("SELECT name FROM artists WHERE id = ?1", [artist_id], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })?;
        let Some(name) = name else {
            return Ok(());
        };
        let found = self.get_json(
            &format!("{}/search/artist", self.inner.deezer),
            &[("q", &name), ("limit", "10")],
        )?;
        let candidates: Vec<&Value> = found["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["name"].as_str().is_some_and(|n| same_name(n, &name)))
            .collect();
        let hit = match candidates.len() {
            0 => None,
            1 => Some(candidates[0]),
            _ => Some(candidates[self.tell_apart(artist_id, &name, &candidates)?]),
        };

        let (image, similar) = match hit {
            None => (None, Vec::new()),
            Some(hit) => {
                let id = hit["id"].as_i64().context("у исполнителя Deezer нет id")?;
                let related = self.get_json(
                    &format!("{}/artist/{id}/related", self.inner.deezer),
                    &[("limit", "50")],
                )?;
                let similar: Vec<String> = related["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["name"].as_str().map(str::to_owned))
                    .collect();
                let picture = hit["picture_xl"]
                    .as_str()
                    .filter(|u| !u.is_empty() && !u.contains("/artist//"));
                let image = match picture {
                    Some(url) => match self.download(
                        &self.inner.dir,
                        &self.inner.dir.join(format!("{artist_id}.jpg")),
                        url,
                    ) {
                        Ok(()) => Some(url.to_owned()),
                        Err(error) => {
                            tracing::warn!(error = %format!("{error:#}"), "фото исполнителя не скачалось");
                            None
                        }
                    },
                    None => None,
                };
                (image, similar)
            }
        };
        let found = hit.is_some();
        self.inner.db.with(|c| {
            c.execute(
                "INSERT INTO artist_info (artist_id, found, image, similar, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (artist_id) DO UPDATE SET found = ?2, image = ?3, similar = ?4, fetched_at = ?5",
                params![artist_id, found, image, serde_json::to_string(&similar)?, now()],
            )?;
            Ok(())
        })?;
        forget_sizes(&self.inner.dir, artist_id);
        if image.is_none() {
            let _ = std::fs::remove_file(self.inner.dir.join(format!("{artist_id}.jpg")));
        }
        Ok(())
    }

    /// Несколько исполнителей Deezer с тем же именем (у «RAM» их четыре: рэпер, диджей,
    /// метал-группа…): берём того, у кого больше всего альбомов совпадает с нашими.
    /// Ничего не совпало — того, у кого больше слушателей. Возвращает номер в `candidates`.
    fn tell_apart(&self, artist_id: &str, name: &str, candidates: &[&Value]) -> Result<usize> {
        let titles: Vec<String> = self.inner.db.with(|c| {
            let mut statement = c.prepare(
                "SELECT DISTINCT al.name FROM albums al
                 WHERE NOT al.missing
                   AND (al.id IN (SELECT album_id FROM album_artists WHERE artist_id = ?1)
                        OR al.id IN (SELECT t.album_id FROM tracks t
                                     JOIN track_artists ta ON ta.track_id = t.id
                                     WHERE ta.artist_id = ?1 AND NOT t.missing))",
            )?;
            let rows = statement.query_map([artist_id], |r| r.get::<_, String>(0))?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })?;
        let ours = telling_titles(&titles, name);
        let mut scores = Vec::new();
        for candidate in candidates.iter().take(CANDIDATES) {
            let id = candidate["id"]
                .as_i64()
                .context("у исполнителя Deezer нет id")?;
            let albums = self.get_json(
                &format!("{}/artist/{id}/albums", self.inner.deezer),
                &[("limit", "100")],
            )?;
            let theirs: HashSet<String> = albums["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["title"].as_str().map(bare_title))
                .collect();
            let fans = candidate["nb_fan"].as_u64().unwrap_or(0);
            scores.push((ours.intersection(&theirs).count(), fans));
        }
        Ok(best(&scores))
    }

    /// Дождаться своей очереди к Deezer; во время паузы после ошибки — сразу отказ.
    fn wait_turn(&self) -> Result<()> {
        if let Some(until) = *self.inner.paused_until.lock().expect("пауза")
            && Instant::now() < until
        {
            bail!("Deezer недавно не отвечал: пауза");
        }
        let wait = {
            let mut next = self.inner.next.lock().expect("очередь Deezer");
            let start = (*next).max(Instant::now());
            *next = start + PACE;
            start.saturating_duration_since(Instant::now())
        };
        std::thread::sleep(wait);
        Ok(())
    }

    fn pause(&self) {
        *self.inner.paused_until.lock().expect("пауза") = Some(Instant::now() + PAUSE);
    }

    fn get_json(&self, url: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.wait_turn()?;
        let mut request = self.inner.agent.get(url);
        for (k, v) in query {
            request = request.query(*k, *v);
        }
        let result = (|| -> Result<Value> {
            let mut response = request.call().context("Deezer недоступен")?;
            if response.status() != 200 {
                bail!("Deezer ответил {}", response.status());
            }
            let text = response.body_mut().read_to_string()?;
            let value: Value = serde_json::from_str(&text).context("Deezer ответил не JSON")?;
            if value.get("error").is_some() {
                bail!("Deezer ответил ошибкой");
            }
            Ok(value)
        })();
        if result.is_err() {
            self.pause();
        }
        result
    }

    fn download(&self, dir: &Path, path: &Path, url: &str) -> Result<()> {
        self.wait_turn()?;
        let mut response = self
            .inner
            .agent
            .get(url)
            .call()
            .context("фото недоступно")?;
        if response.status() != 200 {
            bail!("фото: ответ {}", response.status());
        }
        let data = response
            .body_mut()
            .with_config()
            .limit(PICTURE_LIMIT)
            .read_to_vec()?;
        if image::guess_format(&data).is_err() {
            bail!("фото не картинка");
        }
        std::fs::create_dir_all(dir).with_context(|| format!("не создаётся {}", dir.display()))?;
        write_atomic(path, &data)
    }
}

/// Сохранённая картинка `<dir>/<id>.jpg` размером `size`; уменьшенная копия кладётся рядом.
fn stored_picture(dir: &Path, id: &str, size: Option<u32>) -> Result<Option<(String, Vec<u8>)>> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Ok(None);
    }
    let Ok(data) = std::fs::read(dir.join(format!("{id}.jpg"))) else {
        return Ok(None);
    };
    // Размер — из ряда: иначе на каждое число из адреса (`?size=N`) ложилась бы своя копия.
    let Some(size) = size.and_then(picture_step) else {
        return Ok(Some((mime(&data), data)));
    };
    let small = dir.join(format!("{id}-{size}.jpg"));
    if let Ok(data) = std::fs::read(&small) {
        return Ok(Some(("image/jpeg".into(), data)));
    }
    match covers::shrink(&data, size) {
        Some(shrunk) => {
            write_atomic(&small, &shrunk)?;
            Ok(Some(("image/jpeg".into(), shrunk)))
        }
        None => Ok(Some((mime(&data), data))),
    }
}

/// Размеры уменьшенных копий. Просьба округляется вверх до ближайшего; больше последнего —
/// отдаётся сама картинка.
const PICTURE_STEPS: [u32; 13] = [
    32, 64, 96, 128, 160, 192, 256, 300, 384, 512, 600, 768, 1024,
];

fn picture_step(size: u32) -> Option<u32> {
    PICTURE_STEPS.iter().copied().find(|&step| step >= size)
}

/// Старые уменьшенные копии больше не нужны.
fn forget_sizes(dir: &Path, id: &str) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        let prefix = format!("{id}-");
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Названия альбомов, по которым можно отличить тёзку. Альбом, названный именем
/// исполнителя («Placebo» у Placebo), есть и у тёзок, поэтому не считается.
fn telling_titles(titles: &[String], artist: &str) -> HashSet<String> {
    let own = bare_title(artist);
    titles
        .iter()
        .map(|t| bare_title(t))
        .filter(|t| !t.is_empty() && *t != own)
        .collect()
}

/// Номер лучшего: больше совпавших альбомов, при равенстве больше слушателей, затем первый.
fn best(scores: &[(usize, u64)]) -> usize {
    let mut chosen = 0;
    for (index, score) in scores.iter().enumerate() {
        if *score > scores[chosen] {
            chosen = index;
        }
    }
    chosen
}

/// Слова названия без знаков: «Voulez‐vous» и «Voulez-Vous», «The Pain» и «Pain» — одно и то же.
fn plain(text: &str) -> String {
    let lower = text.to_lowercase().replace('ё', "е");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let words = match words.split_first() {
        Some((&"the", rest)) if !rest.is_empty() => rest,
        _ => &words[..],
    };
    words.join(" ")
}

/// Название без хвостов в скобках («(Deluxe Edition)») и без «feat. …».
fn bare_title(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let lower = out.to_lowercase();
    let cut = [" feat. ", " feat ", " ft. "]
        .iter()
        .filter_map(|m| lower.find(m))
        .min()
        .unwrap_or(lower.len());
    plain(&lower[..cut])
}

/// Все имена исполнителя альбома: целиком и каждый из перечисленных («A • B», «A, B», «A & B», «A feat. B»).
fn artist_names(artist: &str) -> Vec<String> {
    let mut names = vec![plain(artist)];
    let unified = [" • ", ", ", " & ", " feat. ", " ft. "]
        .iter()
        .fold(artist.to_owned(), |text, sep| text.replace(sep, "\u{1}"));
    for part in unified.split('\u{1}') {
        let name = plain(part);
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Обложка подходящего альбома из ответа Deezer: сначала с тем же названием, потом без хвостов.
fn pick_cover(answer: &Value, name: &str, artists: &[String]) -> Option<String> {
    let albums: Vec<&Value> = answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| {
            a["artist"]["name"]
                .as_str()
                .is_some_and(|n| artists.contains(&plain(n)))
        })
        .collect();
    let title = |a: &&Value| a["title"].as_str().unwrap_or_default().to_owned();
    let exact = albums.iter().find(|a| plain(&title(a)) == plain(name));
    let loose = || {
        albums
            .iter()
            .find(|a| bare_title(&title(a)) == bare_title(name))
    };
    exact
        .or_else(loose)
        .and_then(|a| a["cover_xl"].as_str())
        // Заглушка Deezer вместо обложки: пустой хеш в адресе.
        .filter(|u| !u.is_empty() && !u.contains("/cover//"))
        .map(str::to_owned)
}

fn mime(data: &[u8]) -> String {
    match image::guess_format(data) {
        Ok(image::ImageFormat::Png) => "image/png",
        _ => "image/jpeg",
    }
    .into()
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let part = path.with_extension("part");
    std::fs::write(&part, data).with_context(|| format!("не пишется {}", part.display()))?;
    std::fs::rename(&part, path).with_context(|| format!("не пишется {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_sizes_snap_to_a_short_list() {
        assert_eq!(picture_step(1), Some(32));
        assert_eq!(picture_step(300), Some(300));
        assert_eq!(picture_step(301), Some(384));
        assert_eq!(picture_step(1024), Some(1024));
        assert_eq!(picture_step(1025), None, "больше ряда — сама картинка");
    }

    #[test]
    fn album_titles_and_artists_match_loosely_but_not_wrongly() {
        assert_eq!(plain("Voulez‐vous"), plain("Voulez-Vous"));
        assert_eq!(
            plain("Time to Say “Good Bye”"),
            plain("Time To Say Good Bye")
        );
        assert_eq!(plain("The Black Eyed Peas"), plain("Black Eyed Peas"));
        assert_eq!(plain("Ёлка"), plain("елка"));
        assert_eq!(bare_title("Blast Ya (feat. Barrington Levy)"), "blast ya");
        assert_eq!(
            bare_title("Masters of the Sun, Vol. 1 [Deluxe]"),
            "masters of the sun vol 1"
        );
        assert_eq!(bare_title("Song feat. Someone"), "song");
        assert!(
            artist_names("Cage the Elephant • Cage The Elephant")
                .contains(&plain("Cage The Elephant"))
        );
        assert!(artist_names("Borgore, Barrington Levy").contains(&"borgore".to_owned()));

        let answer = serde_json::json!({ "data": [
            { "title": "Album", "artist": { "name": "Someone Else" }, "cover_xl": "http://x/wrong.jpg" },
            { "title": "Album (Deluxe)", "artist": { "name": "THE BAND" }, "cover_xl": "http://x/deluxe.jpg" },
            { "title": "Album", "artist": { "name": "Band" }, "cover_xl": "http://x/right.jpg" },
            { "title": "Other", "artist": { "name": "Band" }, "cover_xl": "http://x/other.jpg" },
        ]});
        let band = artist_names("Band");
        assert_eq!(
            pick_cover(&answer, "Album", &band).as_deref(),
            Some("http://x/right.jpg")
        );
        assert_eq!(
            pick_cover(&answer, "Album [Remastered]", &band).as_deref(),
            Some("http://x/deluxe.jpg")
        );
        assert_eq!(pick_cover(&answer, "Unknown", &band), None);
        let placeholder = serde_json::json!({ "data": [
            { "title": "Album", "artist": { "name": "Band" }, "cover_xl": "https://e-cdns-images.dzcdn.net/images/cover//1000x1000-000000-80-0-0.jpg" },
        ]});
        assert_eq!(pick_cover(&placeholder, "Album", &band), None);
    }

    #[test]
    fn namesakes_are_told_apart_by_albums_then_fans() {
        assert_eq!(best(&[(0, 586), (0, 4806), (3, 5226), (0, 1)]), 2);
        assert_eq!(best(&[(0, 10), (0, 900)]), 1);
        assert_eq!(best(&[(1, 10), (1, 10)]), 0);
        let titles = [
            "Placebo".to_owned(),
            "Meds (Deluxe)".to_owned(),
            String::new(),
        ];
        assert_eq!(
            telling_titles(&titles, "PLACEBO"),
            HashSet::from(["meds".to_owned()])
        );
    }

    #[test]
    fn names_match_without_case() {
        assert!(same_name("Guf", "GUF "));
        assert!(same_name("каста", "Каста"));
        assert!(!same_name("Guf", "GUFI"));
    }
}
