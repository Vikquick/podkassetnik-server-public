//! `getScanStatus`: идёт ли сканирование, сколько треков и — сверх Subsonic — сколько места
//! осталось на диске с музыкой (`diskFree`, `diskTotal`, байты). По ним сайт предупреждает,
//! что место кончается: тогда новая музыка перестанет скачиваться.

use std::path::Path;

use axum::response::Response;
use serde_json::{Map, Value, json};

use super::{Failure, failed, ok};
use crate::app::App;

pub async fn scan_status(app: &App) -> Response {
    let app = app.clone();
    let answer = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        // Сканер держит замок библиотеки всё время прохода.
        let scanning = matches!(
            app.library.lock.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let count: i64 = app.db.with(|c| {
            Ok(
                c.query_row("SELECT count(*) FROM tracks WHERE NOT missing", [], |r| {
                    r.get(0)
                })?,
            )
        })?;
        let mut status = json!({ "scanning": scanning, "count": count });
        if let Some((free, total)) = disk_space(&app.library.music_dir) {
            status["diskFree"] = free.into();
            status["diskTotal"] = total.into();
        }
        Ok(status)
    })
    .await;
    match answer {
        Ok(Ok(status)) => {
            let mut body = Map::new();
            body.insert("scanStatus".into(), status);
            ok(body)
        }
        Ok(Err(error)) => {
            tracing::error!(error = %format!("{error:#}"), "getScanStatus не выполнился");
            failed(&Failure::internal())
        }
        Err(error) => {
            tracing::error!(%error, "getScanStatus упал");
            failed(&Failure::internal())
        }
    }
}

/// Свободно (доступно обычному процессу) и всего байт на диске, где лежит `path`.
#[cfg(unix)]
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: путь — строка C с нулём в конце, `stat` — место под ответ нужного типа.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let unit = stat.f_frsize as u64;
    Some((
        (stat.f_bavail as u64).saturating_mul(unit),
        (stat.f_blocks as u64).saturating_mul(unit),
    ))
}

#[cfg(not(unix))]
pub fn disk_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn disk_space_of_a_real_folder() {
        let (free, total) = super::disk_space(std::path::Path::new("/")).unwrap();
        assert!(total > 0 && free <= total, "{free} {total}");
        assert_eq!(
            super::disk_space(std::path::Path::new("/no/such/dir")),
            None
        );
    }
}
