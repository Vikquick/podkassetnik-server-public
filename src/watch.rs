//! Мгновенное слежение за папкой музыки: изменение в папке — сканирование через пару секунд тишины.
//! Обычное сканирование по расписанию остаётся страховкой: слежение может не запуститься
//! (нет папки, кончились места слежения ядра) или пропустить событие.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::event::{EventKind, EventKindMask};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::Notify;

/// Сколько ждать тишины после последнего события: файл ещё копируется.
pub const QUIET: Duration = Duration::from_secs(2);
/// Дольше этого не откладывать, даже если события идут без перерыва (копируют много).
pub const LONGEST: Duration = Duration::from_secs(60);

/// Событие, после которого стоит сканировать. Чтение файлов (своё же сканирование, обложки,
/// тексты) событием не считается — иначе сканирование будило бы само себя.
fn matters(kind: &EventKind) -> bool {
    !matches!(
        kind,
        EventKind::Access(notify::event::AccessKind::Open(_))
            | EventKind::Access(notify::event::AccessKind::Read)
            | EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Read | notify::event::AccessMode::Execute
            ))
    )
}

/// Следить за `dir` в отдельном потоке; после каждой пачки изменений будить `changed`.
/// Не вышло — предупреждение в журнал, сервер работает по расписанию.
pub fn spawn(dir: &Path, changed: Arc<Notify>) {
    let dir: PathBuf = dir.to_owned();
    let started = std::thread::Builder::new()
        .name("слежение".into())
        .spawn(move || {
            let (tx, rx) = mpsc::channel::<()>();
            let handler = move |result: notify::Result<notify::Event>| match result {
                Ok(event) if matters(&event.kind) => {
                    let _ = tx.send(());
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "слежение за папкой"),
            };
            // Конец записи файла (CLOSE_WRITE) нужен: по нему ясно, что копирование кончилось.
            let config = Config::default()
                .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
            let mut watcher = match RecommendedWatcher::new(handler, config) {
                Ok(watcher) => watcher,
                Err(error) => {
                    tracing::warn!(%error, "слежение за папкой не запустилось, только по расписанию");
                    return;
                }
            };
            if let Err(error) = watcher.watch(&dir, RecursiveMode::Recursive) {
                tracing::warn!(%error, path = %dir.display(), "слежение за папкой не запустилось, только по расписанию");
                return;
            }
            tracing::info!(path = %dir.display(), "слежу за папкой музыки");
            debounce(&rx, QUIET, LONGEST, || changed.notify_one());
            drop(watcher);
        });
    if let Err(error) = started {
        tracing::warn!(%error, "поток слежения не запустился");
    }
}

/// Пачки событий из `rx` в вызовы `fire`: после `quiet` тишины, но не позже `longest`
/// от первого события пачки. Кончается, когда закрыт канал.
pub fn debounce(
    rx: &mpsc::Receiver<()>,
    quiet: Duration,
    longest: Duration,
    mut fire: impl FnMut(),
) {
    while rx.recv().is_ok() {
        let first = Instant::now();
        loop {
            let left = longest.saturating_sub(first.elapsed());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(quiet.min(left)) {
                Ok(()) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    fire();
                    return;
                }
            }
        }
        fire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_become_one_scan() {
        let (tx, rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            for _ in 0..5 {
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(200));
            tx.send(()).unwrap();
        });
        let mut fired = 0;
        debounce(
            &rx,
            Duration::from_millis(80),
            Duration::from_secs(5),
            || fired += 1,
        );
        sender.join().unwrap();
        assert_eq!(
            fired, 2,
            "пачка из пяти — одно сканирование, ещё одно — второе"
        );
    }

    #[test]
    fn endless_events_still_fire() {
        let (tx, rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            for _ in 0..30 {
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let started = Instant::now();
        let mut fired = Vec::new();
        debounce(
            &rx,
            Duration::from_millis(100),
            Duration::from_millis(120),
            || fired.push(started.elapsed()),
        );
        sender.join().unwrap();
        assert!(fired.len() >= 2, "{fired:?}");
        assert!(fired[0] < Duration::from_millis(250), "{fired:?}");
    }

    #[test]
    fn reading_is_not_a_change() {
        use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
        assert!(!matters(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        assert!(!matters(&EventKind::Access(AccessKind::Close(
            AccessMode::Read
        ))));
        assert!(matters(&EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
        assert!(matters(&EventKind::Create(CreateKind::File)));
        assert!(matters(&EventKind::Modify(ModifyKind::Any)));
        assert!(matters(&EventKind::Remove(notify::event::RemoveKind::Any)));
    }
}
