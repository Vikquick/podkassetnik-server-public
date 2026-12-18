//! Сравнение ответов Navidrome и этого сервера: одни и те же запросы от имени одного
//! пользователя, сравниваются поля, которые читает сайт. Пароли и адреса с токенами
//! никуда не печатаются.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::{client, subsonic};

const TIMEOUT: Duration = Duration::from_secs(30);
const PAGE: usize = 500;
const EXAMPLES: usize = 20;

/// Сервер, с которым сравниваем.
pub struct Side {
    pub base: String,
    pub user: String,
    pub password: String,
}

impl Side {
    fn call(&self, method: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut salt = [0u8; 8];
        getrandom::fill(&mut salt).map_err(|e| anyhow!("нет случайных чисел: {e}"))?;
        let salt = hex::encode(salt);
        let mut query = form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("u", &self.user)
            .append_pair("t", &subsonic::token(&self.password, &salt))
            .append_pair("s", &salt)
            .append_pair("v", subsonic::API_VERSION)
            .append_pair("c", "podkassetnik-compare")
            .append_pair("f", "json");
        for (name, value) in params {
            query.append_pair(name, value);
        }
        // В ошибках — только метод: в адресе токен.
        let url = format!(
            "{}/rest/{method}?{}",
            self.base.trim_end_matches('/'),
            query.finish()
        );
        let reply = client::get_with_timeout(&url, TIMEOUT)
            .with_context(|| format!("{method}: нет ответа"))?;
        if reply.status != 200 {
            bail!("{method}: HTTP {}", reply.status);
        }
        let mut body: Value = serde_json::from_str(&reply.body)
            .with_context(|| format!("{method}: ответ не JSON"))?;
        let response = body["subsonic-response"].take();
        if response["status"] != "ok" {
            bail!(
                "{method}: ошибка {} — {}",
                response["error"]["code"],
                response["error"]["message"].as_str().unwrap_or("")
            );
        }
        Ok(response)
    }
}

fn items(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

fn id_of(value: &Value) -> String {
    match &value["id"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[derive(Default)]
struct Data {
    albums: BTreeMap<String, Value>,
    tracks: BTreeMap<String, Value>,
    artists: BTreeMap<String, Value>,
    starred: BTreeSet<String>,
    playlists: BTreeMap<String, Value>,
    genres: BTreeMap<String, Value>,
}

fn gather(side: &Side, label: &str, progress: bool) -> Result<Data> {
    let mut data = Data::default();
    let mut offset = 0;
    loop {
        let (size, from) = (PAGE.to_string(), offset.to_string());
        let page = side.call(
            "getAlbumList2",
            &[
                ("type", "alphabeticalByName"),
                ("size", &size),
                ("offset", &from),
            ],
        )?;
        let albums = items(&page["albumList2"]["album"]);
        let count = albums.len();
        for album in albums {
            data.albums.insert(id_of(&album), album);
        }
        if count < PAGE {
            break;
        }
        offset += count;
    }
    let total = data.albums.len();
    for (n, id) in data.albums.keys().enumerate() {
        if progress && n % 100 == 0 {
            eprintln!("{label}: альбомов {n} из {total}");
        }
        let album = side.call("getAlbum", &[("id", id)])?;
        for song in items(&album["album"]["song"]) {
            data.tracks.insert(id_of(&song), song);
        }
    }
    for index in items(&side.call("getArtists", &[])?["artists"]["index"]) {
        for artist in items(&index["artist"]) {
            data.artists.insert(id_of(&artist), artist);
        }
    }
    let starred = side.call("getStarred2", &[])?;
    for (kind, key) in [
        ("альбом", "album"),
        ("трек", "song"),
        ("исполнитель", "artist"),
    ] {
        for item in items(&starred["starred2"][key]) {
            data.starred.insert(format!("{kind} {}", id_of(&item)));
        }
    }
    for playlist in items(&side.call("getPlaylists", &[])?["playlists"]["playlist"]) {
        let id = id_of(&playlist);
        let full = side.call("getPlaylist", &[("id", &id)])?;
        let mut playlist = playlist;
        playlist["entries"] = Value::Array(
            items(&full["playlist"]["entry"])
                .iter()
                .map(|e| Value::String(id_of(e)))
                .collect(),
        );
        data.playlists.insert(id, playlist);
    }
    for genre in items(&side.call("getGenres", &[])?["genres"]["genre"]) {
        let name = genre["value"].as_str().unwrap_or("").to_owned();
        data.genres.insert(name, genre);
    }
    Ok(data)
}

#[derive(Clone, Copy)]
enum Kind {
    Exact,
    /// Длительность: допуск в 1 секунду.
    Seconds,
    /// Дата: до миллисекунд.
    Date,
    /// Есть ли значение вообще (обложка: идентификаторы у серверов свои).
    Present,
}

/// Пустое значение: сайт одинаково читает отсутствие поля, ноль, пустую строку и false.
fn blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(_) => false,
    }
}

/// `2026-09-16T09:15:31.809249719Z` и `2026-09-16T09:15:31.809Z` → `2026-09-16T09:15:31.809`.
fn date(value: &str) -> String {
    let Some(seconds) = value.get(..19) else {
        return value.to_owned();
    };
    let fraction: String = value[19..]
        .strip_prefix('.')
        .unwrap_or("")
        .chars()
        .take_while(char::is_ascii_digit)
        .chain(std::iter::repeat('0'))
        .take(3)
        .collect();
    format!("{seconds}.{fraction}")
}

fn same(a: &Value, b: &Value, kind: Kind) -> bool {
    if blank(a) || blank(b) {
        return blank(a) == blank(b);
    }
    match kind {
        Kind::Exact => a == b,
        Kind::Present => true,
        Kind::Seconds => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= 1.0,
            _ => a == b,
        },
        Kind::Date => match (a.as_str(), b.as_str()) {
            (Some(x), Some(y)) => date(x) == date(y),
            _ => a == b,
        },
    }
}

fn shown(value: &Value) -> String {
    match value {
        Value::Null => "—".to_owned(),
        Value::String(s) => format!("«{s}»"),
        Value::Array(a) => format!("[{} шт.]", a.len()),
        other => other.to_string(),
    }
}

#[derive(Default)]
struct Tally {
    same: usize,
    differ: usize,
    examples: Vec<String>,
}

#[derive(Default)]
struct Report {
    sets: Vec<String>,
    order: Vec<String>,
    fields: HashMap<String, Tally>,
}

impl Report {
    fn field(&mut self, key: &str, what: &str, a: &Value, b: &Value, kind: Kind) {
        if !self.fields.contains_key(key) {
            self.order.push(key.to_owned());
        }
        let tally = self.fields.entry(key.to_owned()).or_default();
        if same(a, b, kind) {
            tally.same += 1;
        } else {
            tally.differ += 1;
            if tally.examples.len() < EXAMPLES {
                tally.examples.push(format!(
                    "{what}: Navidrome {} | здесь {}",
                    shown(a),
                    shown(b)
                ));
            }
        }
    }

    fn set<T>(
        &mut self,
        name: &str,
        a: &BTreeMap<String, T>,
        b: &BTreeMap<String, T>,
        label: impl Fn(&str, &T) -> String,
    ) {
        let only_a: Vec<String> = a
            .iter()
            .filter(|(k, _)| !b.contains_key(*k))
            .map(|(k, v)| label(k, v))
            .collect();
        let only_b: Vec<String> = b
            .iter()
            .filter(|(k, _)| !a.contains_key(*k))
            .map(|(k, v)| label(k, v))
            .collect();
        let common = a.keys().filter(|k| b.contains_key(*k)).count();
        let mut line = format!(
            "  {name}: общих {common}, только в Navidrome {}, только здесь {}",
            only_a.len(),
            only_b.len()
        );
        for (side, list) in [("только в Navidrome", &only_a), ("только здесь", &only_b)]
        {
            for example in list.iter().take(EXAMPLES) {
                let _ = write!(line, "\n    {side}: {example}");
            }
        }
        self.sets.push(line);
    }

    fn compare(
        &mut self,
        prefix: &str,
        what: impl Fn(&Value) -> String,
        a: &BTreeMap<String, Value>,
        b: &BTreeMap<String, Value>,
        fields: &[(&str, Kind)],
    ) {
        for (id, left) in a {
            let Some(right) = b.get(id) else { continue };
            let what = what(left);
            for (field, kind) in fields {
                self.field(
                    &format!("{prefix}.{field}"),
                    &what,
                    &left[*field],
                    &right[*field],
                    *kind,
                );
            }
        }
    }

    fn text(&self) -> String {
        let mut out = String::from("Наборы:\n");
        for line in &self.sets {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("Поля:\n");
        for key in &self.order {
            let tally = &self.fields[key];
            let _ = writeln!(
                out,
                "  {key}: совпало {}, расходится {}",
                tally.same, tally.differ
            );
            for example in &tally.examples {
                let _ = writeln!(out, "    {example}");
            }
        }
        out
    }
}

/// Сделать одни и те же запросы к обоим серверам и вернуть отчёт.
pub fn compare(navidrome: &Side, ours: &Side, progress: bool) -> Result<String> {
    let a = gather(navidrome, "Navidrome", progress).context("Navidrome")?;
    let b = gather(ours, "этот сервер", progress).context("этот сервер")?;
    let mut report = Report::default();

    let album_label = |id: &str, v: &Value| {
        format!(
            "{id} «{} — {}»",
            v["name"].as_str().unwrap_or(""),
            v["artist"].as_str().unwrap_or("")
        )
    };
    let track_label = |id: &str, v: &Value| {
        format!(
            "{id} «{}» ({})",
            v["title"].as_str().unwrap_or(""),
            v["album"].as_str().unwrap_or("")
        )
    };
    let named = |id: &str, v: &Value| format!("{id} «{}»", v["name"].as_str().unwrap_or(""));
    report.set("альбомы", &a.albums, &b.albums, album_label);
    report.set("треки", &a.tracks, &b.tracks, track_label);
    report.set("исполнители", &a.artists, &b.artists, named);
    let starred = |s: &BTreeSet<String>| {
        s.iter()
            .map(|k| (k.clone(), ()))
            .collect::<BTreeMap<_, _>>()
    };
    report.set(
        "отмеченное",
        &starred(&a.starred),
        &starred(&b.starred),
        |k, _| k.to_owned(),
    );
    report.set("плейлисты", &a.playlists, &b.playlists, named);
    report.set("жанры", &a.genres, &b.genres, |k, _| format!("«{k}»"));

    use Kind::*;
    report.compare(
        "альбом",
        |v| album_label(&id_of(v), v),
        &a.albums,
        &b.albums,
        &[
            ("name", Exact),
            ("artist", Exact),
            ("artistId", Exact),
            ("year", Exact),
            ("genre", Exact),
            ("songCount", Exact),
            ("duration", Seconds),
            ("created", Date),
            ("starred", Date),
            ("playCount", Exact),
            ("played", Date),
            ("coverArt", Present),
        ],
    );
    report.compare(
        "трек",
        |v| track_label(&id_of(v), v),
        &a.tracks,
        &b.tracks,
        &[
            ("title", Exact),
            ("artist", Exact),
            ("artistId", Exact),
            ("album", Exact),
            ("albumId", Exact),
            ("track", Exact),
            ("discNumber", Exact),
            ("duration", Seconds),
            ("genre", Exact),
            ("suffix", Exact),
            ("starred", Date),
            ("userRating", Exact),
            ("played", Date),
        ],
    );
    report.compare(
        "исполнитель",
        |v| named(&id_of(v), v),
        &a.artists,
        &b.artists,
        &[("name", Exact), ("albumCount", Exact)],
    );
    report.compare(
        "плейлист",
        |v| named(&id_of(v), v),
        &a.playlists,
        &b.playlists,
        &[("name", Exact), ("songCount", Exact), ("entries", Exact)],
    );
    report.compare(
        "жанр",
        |v| format!("«{}»", v["value"].as_str().unwrap_or("")),
        &a.genres,
        &b.genres,
        &[("songCount", Exact), ("albumCount", Exact)],
    );
    Ok(report.text())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dates_to_milliseconds() {
        assert_eq!(
            date("2026-09-16T09:15:31.809249719Z"),
            "2026-09-16T09:15:31.809"
        );
        assert_eq!(date("2026-09-16T09:15:31Z"), "2026-09-16T09:15:31.000");
        assert_eq!(date("2026-09-16T09:15:31.8Z"), "2026-09-16T09:15:31.800");
    }

    #[test]
    fn blanks_and_tolerances() {
        assert!(same(&Value::Null, &json!(0), Kind::Exact));
        assert!(!same(&Value::Null, &json!(3), Kind::Exact));
        assert!(same(&json!(200.4), &json!(201), Kind::Seconds));
        assert!(!same(&json!(198), &json!(201), Kind::Seconds));
        assert!(same(&json!("al-1"), &json!("x-9"), Kind::Present));
        assert!(!same(&json!("al-1"), &Value::Null, Kind::Present));
    }
}
