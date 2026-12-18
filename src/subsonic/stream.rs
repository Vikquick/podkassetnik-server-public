//! `stream` и `download`: файл трека целиком или одним диапазоном (RFC 9110),
//! а в «экономии» — сжатый в MP3 (см. `transcode`).

use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::OptionalExtension;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::{Failure, Params, catalog, failed, queue};
use crate::app::App;
use crate::transcode::{self, Job, Outcome, State};

const CHUNK: usize = 64 * 1024;
const MPEG: &str = "audio/mpeg";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Весь файл: заголовка нет, он непонятен или диапазонов несколько.
    Full,
    /// Байты с `start` по `end` включительно.
    Part(u64, u64),
    /// Начало за концом файла.
    Unsatisfiable,
}

pub fn parse_range(header: Option<&str>, size: u64) -> Range {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return Range::Full;
    };
    if spec.contains(',') {
        return Range::Full;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Range::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    let parse = |s: &str| -> Option<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    if first.is_empty() {
        // Последние n байт.
        let Some(n) = parse(last) else {
            return Range::Full;
        };
        if n == 0 {
            return Range::Full;
        }
        if size == 0 {
            return Range::Unsatisfiable;
        }
        return Range::Part(size.saturating_sub(n), size - 1);
    }
    let Some(start) = parse(first) else {
        return Range::Full;
    };
    let end = if last.is_empty() {
        None
    } else {
        match parse(last) {
            Some(end) if end >= start => Some(end),
            _ => return Range::Full,
        }
    };
    if start >= size {
        return Range::Unsatisfiable;
    }
    Range::Part(start, end.unwrap_or(size - 1).min(size - 1))
}

/// Путь трека в библиотеке, расширение и битрейт; `None` — трека нет или он пропал.
fn track_file(
    conn: &rusqlite::Connection,
    id: &str,
) -> anyhow::Result<Option<(String, String, Option<i64>)>> {
    Ok(conn
        .query_row(
            "SELECT path, suffix, bit_rate FROM tracks WHERE id = ?1 AND NOT missing",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

/// `user` — кто слушает; `None` у гостя по ссылке «Поделиться».
pub async fn stream(
    app: &App,
    user: Option<i64>,
    params: &Params,
    headers: &HeaderMap,
    download: bool,
) -> Response {
    let Some(id) = params.get("id").map(str::to_owned) else {
        return failed(&Failure::missing("Нет параметра id"));
    };
    let key = id.clone();
    let found = app.db.run(move |c| track_file(c, &key)).await;
    let (rel, suffix, bit_rate) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return failed(&Failure::not_found("Трек не найден")),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "поток: трек не нашёлся в базе");
            return failed(&Failure::internal());
        }
    };
    let path = app.library.music_dir.join(rel);
    let original = catalog::content_type(&suffix);
    if !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
        return failed(&Failure::not_found("Файла трека нет на диске"));
    }
    let max_bit_rate = params
        .get("maxBitRate")
        .and_then(|v| v.trim().parse::<u32>().ok());
    let bit_rate = bit_rate.and_then(|b| u32::try_from(b).ok());
    if let Some(user) = user.filter(|_| !download) {
        prepare_next(app, user, &id, params.get("format"), max_bit_rate);
    }
    match transcode::target(
        params.get("format"),
        max_bit_rate,
        download,
        &suffix,
        bit_rate,
    ) {
        None => serve_file(&path, original, headers).await,
        Some(kbps) => compressed(app, &id, &path, original, kbps, headers).await,
    }
}

/// Пока играет этот трек, сжать в фоне следующий из сохранённой очереди: тогда и он начнётся,
/// и перемотка в нём пойдут из готового файла, без ожидания сжатия. Если «экономия» не нужна
/// (оригинал или уже тонкий MP3), ничего не делается.
fn prepare_next(app: &App, user: i64, id: &str, format: Option<&str>, max_bit_rate: Option<u32>) {
    let (app, id, format) = (app.clone(), id.to_owned(), format.map(str::to_owned));
    tokio::spawn(async move {
        let found = app
            .db
            .run(move |c| {
                let Some(next) = queue::next_after(c, user, &id)? else {
                    return Ok(None);
                };
                Ok(track_file(c, &next)?.map(|file| (next, file)))
            })
            .await;
        let (next, (rel, suffix, bit_rate)) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "следующий трек очереди не нашёлся");
                return;
            }
        };
        let bit_rate = bit_rate.and_then(|b| u32::try_from(b).ok());
        let Some(kbps) =
            transcode::target(format.as_deref(), max_bit_rate, false, &suffix, bit_rate)
        else {
            return;
        };
        let path = app.library.music_dir.join(rel);
        if tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file())
            && let Outcome::Running(_) = app.transcoder.get(&next, &path, kbps)
        {
            tracing::debug!(track = %next, kbps, "следующий трек очереди сжимается заранее");
        }
    });
}

/// Сжатый трек: из кэша, по мере сжатия или, если файл не декодируется, оригинал.
async fn compressed(
    app: &App,
    id: &str,
    path: &Path,
    original: &'static str,
    kbps: u32,
    headers: &HeaderMap,
) -> Response {
    let job = match app.transcoder.get(id, path, kbps) {
        Outcome::Ready(done) => return serve_file(&done, MPEG, headers).await,
        Outcome::Running(job) => job,
    };
    match job.wait(|s| s != State::Starting).await {
        State::Unreadable => {
            tracing::warn!(track = %id, "файл не декодируется — отдаётся оригинал");
            return serve_file(path, original, headers).await;
        }
        State::Done(_) => return serve_file(&job.done, MPEG, headers).await,
        State::Running(_) => {}
        State::Starting | State::Failed => return failed(&Failure::internal()),
    }
    // Размер известен заранее (оригинал без потерь): отвечаем как от готового файла, а байты
    // идут из растущего по мере сжатия — перемотка не ждёт конца сжатия.
    if let Some(total) = job.expected_len() {
        return growing(job, total, headers).await;
    }
    if range_start(headers) > 0 {
        // Перемотка вперёд: ждём конца сжатия и отвечаем как от готового файла.
        return match job
            .wait(|s| !matches!(s, State::Starting | State::Running(_)))
            .await
        {
            State::Done(_) => serve_file(&job.done, MPEG, headers).await,
            _ => failed(&Failure::internal()),
        };
    }
    progressive(job).await
}

/// Начало диапазона из заголовка `Range`, пока размер ещё не известен: без заголовка или
/// непонятный — 0, «последние n байт» — дальше нуля (это тоже перемотка).
fn range_start(headers: &HeaderMap) -> u64 {
    match parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        u64::MAX,
    ) {
        Range::Part(start, _) => start,
        Range::Full | Range::Unsatisfiable => 0,
    }
}

/// Тело, которое идёт за файлом задания по мере сжатия: байты с `start` до `limit`.
async fn follow(job: &Job, start: u64, limit: u64) -> Option<Body> {
    let mut file = match tokio::fs::File::open(&job.part).await {
        Ok(file) => file,
        // Задание успело закончиться и переименовать файл.
        Err(_) => tokio::fs::File::open(&job.done).await.ok()?,
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await.ok()?;
    }
    let follow = Follow {
        file,
        sent: start,
        limit,
        state: job.subscribe(),
        closed: false,
        over: false,
    };
    let body = futures_util::stream::unfold(follow, |mut f| async move {
        let item = f.next().await?;
        Some((item, f))
    });
    Some(Body::from_stream(body))
}

/// 200 без длины: размер заранее не известен, тело идёт по мере сжатия.
async fn progressive(job: Arc<Job>) -> Response {
    let Some(body) = follow(&job, 0, u64::MAX).await else {
        return failed(&Failure::internal());
    };
    let mut response = Response::new(body);
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(MPEG));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

/// Размер готового файла известен: ответ с длиной и диапазонами, как у готового файла.
async fn growing(job: Arc<Job>, total: u64, headers: &HeaderMap) -> Response {
    let range = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        total,
    );
    let (status, start, end) = match range {
        Range::Full => (StatusCode::OK, 0, total.saturating_sub(1)),
        Range::Part(start, end) => (StatusCode::PARTIAL_CONTENT, start, end),
        Range::Unsatisfiable => return unsatisfiable(total),
    };
    let Some(body) = follow(&job, start, end + 1).await else {
        return failed(&Failure::internal());
    };
    respond(body, status, MPEG, start, end + 1 - start, total)
}

fn unsatisfiable(size: u64) -> Response {
    (
        StatusCode::RANGE_NOT_SATISFIABLE,
        [
            (header::CONTENT_RANGE, format!("bytes */{size}")),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
        ],
    )
        .into_response()
}

/// Ответ с длиной: 200 целиком или 206 с `Content-Range`.
fn respond(
    body: Body,
    status: StatusCode,
    kind: &'static str,
    start: u64,
    len: u64,
    size: u64,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == StatusCode::PARTIAL_CONTENT {
        let value = format!("bytes {start}-{}/{size}", start + len - 1);
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&value).expect("цифры и пробелы"),
        );
    }
    response
}

struct Follow {
    file: tokio::fs::File,
    sent: u64,
    /// Дальше этого байта не отдавать.
    limit: u64,
    state: tokio::sync::watch::Receiver<State>,
    /// Задание закончилось: новых состояний не будет.
    closed: bool,
    over: bool,
}

impl Follow {
    async fn next(&mut self) -> Option<std::io::Result<Vec<u8>>> {
        if self.over || self.sent >= self.limit {
            return None;
        }
        loop {
            let state = *self.state.borrow_and_update();
            let ready = match state {
                State::Running(n) | State::Done(n) => n,
                State::Starting => 0,
                State::Failed | State::Unreadable => {
                    self.over = true;
                    return Some(Err(std::io::Error::other("сжатие оборвалось")));
                }
            };
            if self.sent < ready {
                let want = (ready - self.sent)
                    .min(CHUNK as u64)
                    .min(self.limit - self.sent) as usize;
                let mut buf = vec![0u8; want];
                return match self.file.read(&mut buf).await {
                    Ok(0) => {
                        self.over = true;
                        Some(Err(std::io::Error::other("файл сжатия короче ожидаемого")))
                    }
                    Ok(n) => {
                        buf.truncate(n);
                        self.sent += n as u64;
                        Some(Ok(buf))
                    }
                    Err(error) => {
                        self.over = true;
                        Some(Err(error))
                    }
                };
            }
            if matches!(state, State::Done(_)) {
                return None;
            }
            if self.closed {
                self.over = true;
                return Some(Err(std::io::Error::other("сжатие оборвалось")));
            }
            if self.state.changed().await.is_err() {
                self.closed = true;
            }
        }
    }
}

/// Файл целиком или одним диапазоном.
pub(crate) async fn serve_file(path: &Path, kind: &'static str, headers: &HeaderMap) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return failed(&Failure::not_found("Файла трека нет на диске")),
    };
    let size = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(_) => return failed(&Failure::not_found("Файла трека нет на диске")),
    };
    let range = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        size,
    );

    let (status, start, len) = match range {
        Range::Full => (StatusCode::OK, 0, size),
        Range::Part(start, end) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        Range::Unsatisfiable => return unsatisfiable(size),
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return failed(&Failure::internal());
    }
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(len), CHUNK));
    respond(body, status, kind, start, len, size)
}

#[cfg(test)]
mod tests {
    use super::{Range, parse_range};

    #[test]
    fn ranges() {
        let r = |h: &str| parse_range(Some(h), 1000);
        assert_eq!(parse_range(None, 1000), Range::Full);
        assert_eq!(r("bytes=0-524287"), Range::Part(0, 999));
        assert_eq!(r("bytes=100-199"), Range::Part(100, 199));
        assert_eq!(r("bytes=100-"), Range::Part(100, 999));
        assert_eq!(r("bytes=0-1"), Range::Part(0, 1));
        assert_eq!(r("bytes=-500"), Range::Part(500, 999));
        assert_eq!(r("bytes=-5000"), Range::Part(0, 999));
        assert_eq!(r("bytes=999-999"), Range::Part(999, 999));
        assert_eq!(r("bytes=1000-"), Range::Unsatisfiable);
        assert_eq!(r("bytes=2000-3000"), Range::Unsatisfiable);
        assert_eq!(r("bytes=0-1,5-6"), Range::Full);
        assert_eq!(r("bytes=abc"), Range::Full);
        assert_eq!(r("bytes=5-1"), Range::Full);
        assert_eq!(r("bytes=-0"), Range::Full);
        assert_eq!(r("bytes=+1-2"), Range::Full);
        assert_eq!(r("items=0-1"), Range::Full);
        assert_eq!(parse_range(Some("bytes=0-"), 0), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-5"), 0), Range::Unsatisfiable);
    }
}
