//! Крошечный HTTP-клиент для команд `healthcheck`, `ping` и `compare`: в образе нет ни оболочки,
//! ни curl, а ради простых GET тянуть клиентскую библиотеку незачем.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// GET по адресу вида `http://хост:порт/путь?запрос` с таймаутом 5 с.
pub fn get(url: &str) -> Result<Reply> {
    get_with_timeout(url, TIMEOUT)
}

/// То же с заданным таймаутом: Navidrome на больших ответах думает дольше.
pub fn get_with_timeout(url: &str, timeout: Duration) -> Result<Reply> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("адрес должен начинаться с http://"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let address = authority
        .to_socket_addrs()
        .with_context(|| format!("не разбирается адрес {authority}"))?
        .next()
        .ok_or_else(|| anyhow!("адрес {authority} никуда не ведёт"))?;

    let mut stream = TcpStream::connect_timeout(&address, timeout)
        .with_context(|| format!("сервер {authority} не отвечает"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse(&raw)
}

fn parse(raw: &[u8]) -> Result<Reply> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("ответ без заголовков"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body = &raw[split + 4..];
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow!("непонятная строка ответа"))?;
    let chunked = head.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    });
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    Ok(Reply {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Тело `Transfer-Encoding: chunked`: размер в шестнадцатеричном виде, кусок, и так до нуля.
fn dechunk(mut raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("оборван размер куска"))?;
        let line = std::str::from_utf8(&raw[..line_end])?;
        let size = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16)
            .with_context(|| format!("непонятный размер куска «{size}»"))?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if raw.len() < size + 2 || &raw[size..size + 2] != b"\r\n" {
            bail!("оборван кусок ответа");
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_chunked_bodies() {
        let mut plain = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n".to_vec();
        plain.extend_from_slice("пр".as_bytes());
        let plain = parse(&plain).unwrap();
        assert_eq!((plain.status, plain.body.as_str()), (200, "пр"));

        // «привет» разрезан посреди буквы: склеивать нужно байты, а не строки.
        let word = "привет".as_bytes();
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        raw.extend_from_slice(b"3;ext=1\r\n");
        raw.extend_from_slice(&word[..3]);
        raw.extend_from_slice(format!("\r\n{:X}\r\n", word.len() - 3).as_bytes());
        raw.extend_from_slice(&word[3..]);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_eq!(parse(&raw).unwrap().body, "привет");

        let cut = &raw[..raw.len() - 9];
        assert!(
            parse(cut).is_err(),
            "оборванный ответ — ошибка, а не полтела"
        );
    }
}
