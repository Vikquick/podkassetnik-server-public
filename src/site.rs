//! Сайт «Подкассетник» из папки сборки и сжатие ответов: то, что раньше делал nginx сайта
//! (`music-web/deploy/nginx.conf.template`).

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::{CompressionLayer, DefaultPredicate};
use tower_http::services::{ServeDir, ServeFile};

/// Папка собранного сайта.
#[derive(Debug, Clone)]
pub struct Site {
    dir: PathBuf,
}

impl Site {
    /// Папка годится, только если в ней есть `index.html`.
    pub fn open(dir: &Path) -> Result<Self> {
        if !dir.join("index.html").is_file() {
            bail!("в папке сайта {} нет index.html", dir.display());
        }
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Файл сайта; на неизвестный адрес — `index.html`, кроме файлов сборки.
    pub async fn serve(&self, request: Request) -> Response {
        let path = request.uri().path().to_owned();
        // Файла прежней сборки нет: честный 404, а не страница вместо скрипта —
        // по нему открытая вкладка понимает, что вышла новая версия.
        let assets = path.starts_with("/assets/");
        let files = ServeDir::new(&self.dir);
        let response = if assets {
            files.oneshot(request).await.map(|r| r.map(Body::new))
        } else {
            files
                .fallback(ServeFile::new(self.dir.join("index.html")))
                .oneshot(request)
                .await
                .map(|r| r.map(Body::new))
        };
        let mut response = match response {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let ok = response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED;
        let headers = response.headers_mut();
        if ok {
            let cache = if assets {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        }
        if path == "/manifest.webmanifest" && ok {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/manifest+json"),
            );
        }
        response.into_response()
    }
}

/// Сжимать ли ответ: только текст, звук, картинки и шрифты сжаты сами.
fn textual(headers: &HeaderMap) -> bool {
    let Some(kind) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let kind = kind
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    kind.starts_with("text/")
        || matches!(
            kind.as_str(),
            "application/javascript"
                | "application/json"
                | "application/xml"
                | "application/rss+xml"
                | "application/manifest+json"
                | "image/svg+xml"
        )
}

/// gzip для ответов-текстов от 1 КБ.
pub fn compression() -> CompressionLayer<impl Predicate> {
    let text = |_: StatusCode, _: Version, headers: &HeaderMap, _: &axum::http::Extensions| {
        textual(headers)
    };
    // DefaultPredicate не сжимает уже сжатое и потоки событий; к нему — свой выбор по типу.
    CompressionLayer::new()
        .gzip(true)
        .compress_when(DefaultPredicate::new().and(SizeAbove::new(1024)).and(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_compressed() {
        let with = |kind: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(kind).unwrap());
            textual(&headers)
        };
        assert!(with("application/json"));
        assert!(with("text/html; charset=utf-8"));
        assert!(with("text/javascript"));
        assert!(with("application/manifest+json"));
        assert!(with("image/svg+xml"));
        assert!(!with("audio/flac"));
        assert!(!with("audio/mpeg"));
        assert!(!with("image/jpeg"));
        assert!(!with("font/woff2"));
        assert!(!textual(&HeaderMap::new()));
    }
}
