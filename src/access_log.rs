//! Журнал вызовов. Пишет только способ, путь, код и время: в строке запроса Subsonic
//! лежат ключи входа (`t`, `s`), поэтому её в журнал не пускаем никогда. У ссылок
//! «Поделиться» ключ — сам путь: его в журнале тоже нет.

use std::time::Instant;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

pub async fn record(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = shown(request.uri().path());
    let started = Instant::now();
    let response = next.run(request).await;
    tracing::info!(
        target: "access",
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        ms = started.elapsed().as_millis() as u64,
    );
    response
}

/// Путь для журнала: у `/share/…` без номера ссылки и ключа — они сами дают доступ.
fn shown(path: &str) -> String {
    let Some(rest) = path.strip_prefix("/share/") else {
        return path.to_owned();
    };
    if rest.starts_with("s/") {
        "/share/s/…".into()
    } else if rest.starts_with("img/") {
        "/share/img/…".into()
    } else if rest.ends_with("/feed") {
        "/share/…/feed".into()
    } else {
        "/share/…".into()
    }
}

#[cfg(test)]
mod tests {
    use super::shown;

    #[test]
    fn share_paths_hide_keys() {
        assert_eq!(shown("/rest/ping.view"), "/rest/ping.view");
        assert_eq!(shown("/share/s/eyJh.eyJz.0/abc-1"), "/share/s/…");
        assert_eq!(shown("/share/img/eyJh.eyJz.0"), "/share/img/…");
        assert_eq!(shown("/share/AbC123"), "/share/…");
        assert_eq!(shown("/share/AbC123/feed"), "/share/…/feed");
    }
}
