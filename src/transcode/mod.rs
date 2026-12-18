//! Перекодирование для «экономии»: когда сжимать, задания сжатия и кэш на диске.

pub mod codec;

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use anyhow::{Context, Result};
use tokio::sync::{Semaphore, watch};

/// Сколько треков сжимается одновременно.
const PARALLEL: usize = 2;
/// Битрейт по умолчанию и наибольший.
pub const MAX_KBPS: u32 = 320;

/// Во что отдавать трек: `None` — оригинал, иначе MP3 с этим битрейтом (кбит/с).
pub fn target(
    format: Option<&str>,
    max_bit_rate: Option<u32>,
    download: bool,
    suffix: &str,
    bit_rate: Option<u32>,
) -> Option<u32> {
    if download {
        return None;
    }
    let format = format.map(str::trim).filter(|f| !f.is_empty());
    if format.is_some_and(|f| f.eq_ignore_ascii_case("raw")) {
        return None;
    }
    let max = max_bit_rate.filter(|&b| b > 0);
    if format.is_none() && max.is_none() {
        return None;
    }
    let kbps = codec::snap(max.unwrap_or(MAX_KBPS).min(MAX_KBPS));
    // MP3, который и так не толще запрошенного, пересжимать — только портить.
    if suffix.eq_ignore_ascii_case("mp3") && bit_rate.is_some_and(|b| b > 0 && b <= kbps) {
        return None;
    }
    // Сжатое не толще оригинала: AAC на 127 кбит/с станет MP3 на 128, а не на 320.
    let kbps = match bit_rate.filter(|&b| b > 0) {
        Some(b) if b < kbps => codec::snap_up(b).min(kbps),
        _ => kbps,
    };
    Some(kbps)
}

/// Состояние задания сжатия.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Ждёт очереди или открывает файл.
    Starting,
    /// Сжимает; столько байт уже в файле `part`.
    Running(u64),
    /// Готово: файл `done` такого размера.
    Done(u64),
    /// Файл не декодируется: ни одного байта не записано, отдавать оригинал.
    Unreadable,
    /// Сломалось посреди сжатия.
    Failed,
}

pub struct Job {
    pub part: PathBuf,
    pub done: PathBuf,
    state: watch::Receiver<State>,
    /// Размер готового файла, если он известен заранее; ставится до `Running(0)`.
    expected: OnceLock<Option<u64>>,
}

impl Job {
    pub fn state(&self) -> State {
        *self.state.borrow()
    }

    /// Ждать, пока состояние не станет подходящим (или задание не исчезнет).
    pub async fn wait(&self, until: impl Fn(State) -> bool) -> State {
        let mut rx = self.state.clone();
        let reached = rx.wait_for(|s| until(*s)).await.map(|state| *state);
        reached.unwrap_or_else(|_| *rx.borrow())
    }

    pub fn subscribe(&self) -> watch::Receiver<State> {
        self.state.clone()
    }

    /// Размер готового файла, известный заранее (оригинал без потерь). Уже после `Starting`.
    pub fn expected_len(&self) -> Option<u64> {
        self.expected.get().copied().flatten()
    }
}

/// Что делать с запросом.
pub enum Outcome {
    /// Сжатый файл уже в кэше.
    Ready(PathBuf),
    /// Сжимается сейчас.
    Running(Arc<Job>),
}

#[derive(Clone)]
pub struct Transcoder {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    limit: u64,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    slots: Semaphore,
}

impl Transcoder {
    /// Кэш в `dir`, не больше `limit` байт. Недожатые файлы прошлого запуска удаляются.
    pub fn new(dir: PathBuf, limit: u64) -> Self {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|e| e == "part") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Self {
            inner: Arc::new(Inner {
                dir,
                limit,
                jobs: Mutex::new(HashMap::new()),
                slots: Semaphore::new(PARALLEL),
            }),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Готовый файл из кэша или задание, которое его делает (новое или уже идущее).
    pub fn get(&self, track: &str, source: &Path, kbps: u32) -> Outcome {
        let key = format!("{track}-{kbps}");
        let done = self.inner.dir.join(format!("{key}.mp3"));
        let mut jobs = self.inner.jobs.lock().expect("таблица заданий");
        if let Some(job) = jobs.get(&key) {
            return Outcome::Running(job.clone());
        }
        if fresh(&done, source) {
            touch(&done);
            return Outcome::Ready(done);
        }
        let (tx, rx) = watch::channel(State::Starting);
        let job = Arc::new(Job {
            part: self.inner.dir.join(format!("{key}.part")),
            done,
            state: rx,
            expected: OnceLock::new(),
        });
        jobs.insert(key.clone(), job.clone());
        drop(jobs);

        let this = self.clone();
        let (source, part, done) = (source.to_owned(), job.part.clone(), job.done.clone());
        let shared = job.clone();
        tokio::spawn(async move {
            let permit = this.inner.slots.acquire().await;
            let worker = this.clone();
            let tx = Arc::new(tx);
            let sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                worker.work(&source, kbps, &part, &done, &sender, &shared.expected)
            })
            .await;
            drop(permit);
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(track = %key, error = %format!("{error:#}"), "сжатие не удалось");
                }
                Err(error) => {
                    tracing::error!(track = %key, error = %error, "сжатие упало");
                    tx.send_if_modified(|s| {
                        let running = !matches!(s, State::Done(_));
                        if running {
                            *s = State::Failed;
                        }
                        running
                    });
                }
            }
            this.inner
                .jobs
                .lock()
                .expect("таблица заданий")
                .remove(&key);
        });
        Outcome::Running(job)
    }

    fn work(
        &self,
        source: &Path,
        kbps: u32,
        part: &Path,
        done: &Path,
        state: &watch::Sender<State>,
        expected: &OnceLock<Option<u64>>,
    ) -> Result<()> {
        let prepared = match codec::Prepared::open(source, kbps) {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = expected.set(None);
                state.send_replace(State::Unreadable);
                return Err(error);
            }
        };
        let total = prepared.expected_len();
        let _ = expected.set(total);
        let original = fingerprint(source);
        let result = (|| -> Result<u64> {
            std::fs::create_dir_all(&self.inner.dir)?;
            let mut file = std::fs::File::create(part)
                .with_context(|| format!("не создаётся {}", part.display()))?;
            state.send_replace(State::Running(0));
            let mut written = 0u64;
            prepared.run(&mut |bytes| {
                file.write_all(bytes)?;
                written += bytes.len() as u64;
                state.send_replace(State::Running(written));
                Ok(())
            })?;
            // Размер обещан заранее: дополнить нулями до него (или, если звука вышло
            // больше обещанного, обрезать — такого не ждём, но обещание важнее).
            if let Some(total) = total {
                if written > total {
                    tracing::warn!(written, total, "сжатый файл длиннее обещанного — обрезан");
                } else if written.saturating_mul(10) < total.saturating_mul(9) {
                    // Например, оборванный FLAC: в заголовке звука больше, чем в файле.
                    tracing::warn!(
                        written,
                        total,
                        "звука меньше, чем обещал заголовок оригинала"
                    );
                }
                file.set_len(total)?;
                written = total;
            }
            file.flush()?;
            if fingerprint(source) != original {
                // Оригинал заменили, пока он сжимался. Кто уже слушает, дослушает, но копия
                // помечается старой: следующий запрос сожмёт новый звук заново.
                tracing::info!(path = %source.display(), "оригинал заменён во время сжатия");
                file.set_modified(SystemTime::UNIX_EPOCH)?;
            }
            drop(file);
            std::fs::rename(part, done)?;
            Ok(written)
        })();
        match result {
            Ok(size) => {
                // Сначала чистка, потом «готово»: кто дождался конца, видит уже вычищенный кэш.
                self.evict(done);
                state.send_replace(State::Done(size));
                Ok(())
            }
            Err(error) => {
                let _ = std::fs::remove_file(part);
                state.send_replace(State::Failed);
                Err(error)
            }
        }
    }

    /// Убрать давно не нужное, пока кэш больше предела; `keep` не трогать.
    fn evict(&self, keep: &Path) {
        let Ok(entries) = std::fs::read_dir(&self.inner.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "mp3"))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        files.sort();
        for (_, size, path) in files {
            if total <= self.inner.limit {
                break;
            }
            if path == keep {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
            }
        }
    }
}

/// Кэш годен, если сделан не раньше последнего изменения файла трека.
fn fresh(cached: &Path, source: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (modified(cached), modified(source)) {
        (Some(cached), Some(source)) => cached >= source,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Размер и дата файла: по ним видно, что его заменили.
fn fingerprint(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Отметить файл кэша свежим: вытесняется давно не запрашивавшееся.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::File::options().append(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::target;

    #[test]
    fn when_to_compress() {
        let flac = |f, m| target(f, m, false, "flac", Some(1000));
        assert_eq!(flac(Some("mp3"), Some(320)), Some(320));
        assert_eq!(flac(Some("mp3"), None), Some(320));
        assert_eq!(flac(None, Some(128)), Some(128));
        assert_eq!(flac(None, Some(500)), Some(320));
        assert_eq!(flac(Some("opus"), Some(96)), Some(96));
        assert_eq!(flac(None, None), None);
        assert_eq!(flac(None, Some(0)), None);
        assert_eq!(flac(Some("raw"), Some(320)), None);
        assert_eq!(target(Some("mp3"), Some(320), true, "flac", None), None);
        let mp3 = |b| target(Some("mp3"), Some(320), false, "mp3", b);
        assert_eq!(mp3(Some(256)), None);
        assert_eq!(mp3(Some(320)), None);
        assert_eq!(mp3(None), Some(320));
        assert_eq!(target(None, Some(128), false, "mp3", Some(320)), Some(128));
        let m4a = |m, b| target(Some("mp3"), m, false, "m4a", b);
        assert_eq!(m4a(Some(320), Some(127)), Some(128));
        assert_eq!(m4a(Some(96), Some(127)), Some(96));
        assert_eq!(m4a(Some(320), Some(256)), Some(256));
        assert_eq!(m4a(Some(320), None), Some(320));
    }
}
