//! Копии базы: раз в сутки целая копия (`VACUUM INTO`) в папку `backups` рядом с базой,
//! хранятся последние несколько. Копия делается на ходу, сервер не останавливается.
//!
//! Восстановление: остановить сервер, положить копию на место `podkassetnik.db`, убрать
//! `podkassetnik.db-wal` и `podkassetnik.db-shm`, запустить (см. docs/deploy.md).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::db::Db;

const PREFIX: &str = "podkassetnik-";
const SUFFIX: &str = ".db";
/// Как часто проверять, есть ли уже копия за сегодня.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// Сделать копию за сегодня (UTC) в `dir`. Есть уже и `force` не задан — ничего не делать.
/// Затем оставить только `keep` самых новых копий. Ответ — файл копии и сделана ли она сейчас.
pub fn run(db: &Db, dir: &Path, keep: usize, force: bool) -> Result<(PathBuf, bool)> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("не создаётся папка копий {}", dir.display()))?;
    let day: String =
        db.with(|c| Ok(c.query_row("SELECT strftime('%Y-%m-%d', 'now')", [], |r| r.get(0))?))?;
    let target = dir.join(format!("{PREFIX}{day}{SUFFIX}"));
    if target.exists() && !force {
        return Ok((target, false));
    }
    // Сначала во временный файл: оборванная копия не займёт место настоящей.
    let partial = dir.join(format!(".{PREFIX}{day}{SUFFIX}.part"));
    let _ = std::fs::remove_file(&partial);
    let partial_text = partial
        .to_str()
        .context("путь копии не в UTF-8")?
        .to_owned();
    db.with(|c| {
        c.execute("VACUUM INTO ?1", [&partial_text])?;
        Ok(())
    })
    .with_context(|| format!("копия базы в {} не снялась", partial.display()))?;
    std::fs::rename(&partial, &target)
        .with_context(|| format!("копия не переименовалась в {}", target.display()))?;
    prune(dir, keep)?;
    Ok((target, true))
}

/// Оставить `keep` самых новых копий (имена с датой сортируются по времени).
fn prune(dir: &Path, keep: usize) -> Result<()> {
    let mut copies: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX))
        })
        .collect();
    copies.sort();
    let extra = copies.len().saturating_sub(keep.max(1));
    for old in &copies[..extra] {
        std::fs::remove_file(old)
            .with_context(|| format!("старая копия не удаляется {}", old.display()))?;
    }
    Ok(())
}

/// Фоновая задача: раз в час проверить, есть ли копия за сегодня, и сделать, если нет.
pub fn spawn(db: Db, dir: PathBuf, keep: usize) {
    tokio::spawn(async move {
        loop {
            let (db2, dir2) = (db.clone(), dir.clone());
            match tokio::task::spawn_blocking(move || run(&db2, &dir2, keep, false)).await {
                Ok(Ok((path, true))) => {
                    tracing::info!(path = %path.display(), "копия базы сделана")
                }
                Ok(Ok((_, false))) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = %format!("{error:#}"), "копия базы не сделана")
                }
                Err(error) => tracing::error!(%error, "копия базы упала"),
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_copy_and_pruning() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open(&temp.path().join("podkassetnik.db")).unwrap();
        let dir = temp.path().join("backups");
        for day in ["2026-11-01", "2026-11-02", "2026-11-03"] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{PREFIX}{day}{SUFFIX}")), b"old").unwrap();
        }
        std::fs::write(dir.join("other.txt"), b"keep").unwrap();

        let (path, made) = run(&db, &dir, 2, false).unwrap();
        assert!(made);
        // Копия — настоящая база той же версии.
        let copy = rusqlite::Connection::open(&path).unwrap();
        let version: u32 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, crate::db::schema_version());
        // Второй раз за день — не копирует; с force — копирует заново.
        assert!(!run(&db, &dir, 2, false).unwrap().1);
        assert!(run(&db, &dir, 2, true).unwrap().1);

        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 3, "{names:?}");
        // Чужой файл не тронут, из старых осталась самая новая, плюс сегодняшняя.
        assert_eq!(names[0], "other.txt");
        assert_eq!(names[1], format!("{PREFIX}2026-11-03{SUFFIX}"));
    }
}
