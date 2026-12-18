//! Subsonic: один обработчик на `/rest/{метод}`, проверка входа, вид ответа и ошибок.
//!
//! Как это читает сайт (`music-web/src/api/client.ts`): HTTP 501 — «сервер этого не умеет»;
//! любой другой не-2xx — «сервер недоступен»; ошибка в теле с кодом 40 сбрасывает вход.
//! Поэтому ошибки входа идут с HTTP 200, а 501 — только для неподдержанных методов.

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

use crate::app::App;
use crate::covers;
use crate::users::{self, User};

pub mod annotations;
pub mod catalog;
pub mod lyrics;
pub mod playlists;
pub mod queue;
pub mod shares;
pub mod similar;
pub mod status;
pub mod stream;
pub mod xml;

pub const API_VERSION: &str = "1.16.1";
pub const SERVER_TYPE: &str = "podkassetnik-server";

/// Коды ошибок Subsonic / OpenSubsonic, которыми пользуется сервер.
pub mod code {
    pub const GENERIC: u32 = 0;
    pub const MISSING_PARAMETER: u32 = 10;
    pub const WRONG_CREDENTIALS: u32 = 40;
    pub const AUTH_MECHANISM_NOT_SUPPORTED: u32 = 42;
    pub const NOT_AUTHORIZED: u32 = 50;
    pub const NOT_FOUND: u32 = 70;
}

/// Параметры вызова в порядке поступления. Повтор параметра — список значений.
#[derive(Debug, Default, Clone)]
pub struct Params(Vec<(String, String)>);

impl Params {
    pub fn parse(query: Option<&str>, form_body: Option<&[u8]>) -> Self {
        let mut pairs: Vec<(String, String)> = Vec::new();
        if let Some(query) = query {
            pairs.extend(form_urlencoded::parse(query.as_bytes()).into_owned());
        }
        if let Some(body) = form_body {
            pairs.extend(form_urlencoded::parse(body).into_owned());
        }
        Self(pairs)
    }

    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    /// Первое значение параметра.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Все значения повторённого параметра.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Ошибка, которую клиент получает в теле ответа с HTTP 200.
#[derive(Debug)]
pub struct Failure {
    pub code: u32,
    pub message: &'static str,
}

impl Failure {
    fn wrong_credentials() -> Self {
        Self {
            code: code::WRONG_CREDENTIALS,
            message: "Неверное имя пользователя или пароль",
        }
    }
    pub(crate) fn missing(message: &'static str) -> Self {
        Self {
            code: code::MISSING_PARAMETER,
            message,
        }
    }
    pub(crate) fn not_authorized() -> Self {
        Self {
            code: code::NOT_AUTHORIZED,
            message: "Это чужое: менять нельзя",
        }
    }
    pub(crate) fn not_found(message: &'static str) -> Self {
        Self {
            code: code::NOT_FOUND,
            message,
        }
    }
    /// Не код 40: на него сайт и приложения выходят из учётной записи и пишут «неверный пароль».
    fn too_many_attempts() -> Self {
        Self {
            code: code::GENERIC,
            message: "Слишком много неверных попыток входа — подождите несколько минут",
        }
    }
    pub(crate) fn internal() -> Self {
        Self {
            code: code::GENERIC,
            message: "Внутренняя ошибка сервера",
        }
    }
}

/// Общий конверт ответа.
fn envelope(status: &str, body: Map<String, Value>) -> Value {
    let mut response = Map::new();
    response.insert("status".into(), status.into());
    response.insert("version".into(), API_VERSION.into());
    response.insert("type".into(), SERVER_TYPE.into());
    response.insert("serverVersion".into(), env!("CARGO_PKG_VERSION").into());
    response.insert("openSubsonic".into(), true.into());
    response.extend(body);
    json!({ "subsonic-response": response })
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

pub fn ok(body: Map<String, Value>) -> Response {
    json_response(StatusCode::OK, envelope("ok", body))
}

pub fn failed(failure: &Failure) -> Response {
    let mut body = Map::new();
    body.insert(
        "error".into(),
        json!({ "code": failure.code, "message": failure.message }),
    );
    json_response(StatusCode::OK, envelope("failed", body))
}

pub(crate) fn not_implemented() -> Response {
    let mut body = Map::new();
    body.insert(
        "error".into(),
        json!({ "code": code::GENERIC, "message": "Этот метод сервер пока не умеет" }),
    );
    json_response(StatusCode::NOT_IMPLEMENTED, envelope("failed", body))
}

/// `md5(пароль + соль)` шестнадцатеричными цифрами — так считает сайт.
pub fn token(password: &str, salt: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(password.as_bytes());
    hasher.update(salt.as_bytes());
    hex::encode(hasher.finalize())
}

/// Проверка входа по `u`, `t`, `s`.
pub async fn authenticate(app: &App, params: &Params) -> Result<User, Failure> {
    if params.get("apiKey").is_some() {
        return Err(Failure {
            code: code::AUTH_MECHANISM_NOT_SUPPORTED,
            message: "Вход по ключу доступа пока не поддерживается",
        });
    }
    let Some(name) = params.get("u").filter(|u| !u.is_empty()) else {
        return Err(Failure::missing("Нет параметра u"));
    };
    // Отпечаток `t` с солью `s` (так входит сайт) или пароль `p`, открытый или `enc:<hex>` (AudioMuse).
    enum Given {
        Token(String, String),
        Password(Vec<u8>),
    }
    let given = match (params.get("t"), params.get("s"), params.get("p")) {
        (Some(t), Some(s), _) => Given::Token(t.to_ascii_lowercase(), s.to_owned()),
        (_, _, Some(p)) => match p.strip_prefix("enc:") {
            Some(hex) => match hex::decode(hex) {
                Ok(bytes) => Given::Password(bytes),
                Err(_) => return Err(Failure::wrong_credentials()),
            },
            None => Given::Password(p.as_bytes().to_vec()),
        },
        _ => return Err(Failure::missing("Нет параметров t и s")),
    };

    let name = name.to_owned();
    let found = {
        let key = app.key.clone();
        app.db
            .run(move |c| users::credentials(c, &key, &name))
            .await
    };
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "проверка входа не удалась");
            return Err(Failure::internal());
        }
    };

    // Неизвестному имени считаем отпечаток пустого пароля: ответ и время те же, что у неверного.
    let (user, password) = match found {
        Some((user, password)) => (Some(user), password),
        None => (None, String::new()),
    };
    let matches: bool = match &given {
        Given::Token(t, salt) => token(&password, salt).as_bytes().ct_eq(t.as_bytes()).into(),
        Given::Password(p) => password.as_bytes().ct_eq(p).into(),
    };
    match user {
        Some(user) if matches => Ok(user),
        _ => Err(Failure::wrong_credentials()),
    }
}

/// Все вызовы `/rest/<метод>[.view]`.
pub async fn handle(
    State(app): State<App>,
    method: Method,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
    let form = (method == Method::POST && is_form).then_some(body.as_ref());
    let params = Params::parse(query.as_deref(), form);
    // Без `f=json` Subsonic отвечает XML: так ждут приложения вроде Amperfy.
    let wants_xml = !matches!(params.get("f"), Some("json" | "jsonp"));

    let client = crate::throttle::client(&headers, app.throttle.proxies);
    let login_name = params.get("u").unwrap_or_default().to_owned();
    let now = std::time::Instant::now();
    let login = if app.throttle.blocked(&client, &login_name, now) {
        Err(Failure::too_many_attempts())
    } else {
        let login = authenticate(&app, &params).await;
        match &login {
            Ok(_) => app.throttle.succeeded(&client, &login_name),
            Err(failure) if failure.code == code::WRONG_CREDENTIALS => {
                app.throttle.failed(&client, &login_name, now);
            }
            Err(_) => {}
        }
        login
    };
    let response = match login {
        Ok(user) => {
            let name = name.strip_suffix(".view").unwrap_or(&name);
            dispatch(&app, Some(&user), name, params, &headers).await
        }
        Err(failure) => failed(&failure),
    };
    if wants_xml {
        as_xml(response).await
    } else {
        response
    }
}

/// JSON-ответ Subsonic в виде XML; звук, картинки и прочее — как есть.
async fn as_xml(response: Response) -> Response {
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    if !is_json {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/xml; charset=utf-8"),
    );
    Response::from_parts(parts, axum::body::Body::from(xml::document(&value)))
}

/// Метод после входа. `user` — `None` только у команды `call` (проверки администратора).
pub async fn dispatch(
    app: &App,
    user: Option<&User>,
    name: &str,
    params: Params,
    headers: &HeaderMap,
) -> Response {
    type Read = fn(&rusqlite::Connection, &Params, Option<i64>) -> catalog::Answer;
    type Write = fn(&mut rusqlite::Connection, &Params, Option<i64>) -> catalog::Answer;
    enum Kind {
        Read(Read),
        Write(Write),
    }
    let kind = match name {
        "ping" => return ok(Map::new()),
        "getCoverArt" => return cover_art(app, &params).await,
        "stream" | "download" => {
            let download = name == "download";
            return stream::stream(app, user.map(|u| u.id), &params, headers, download).await;
        }
        "getOpenSubsonicExtensions" => return similar::extensions(app),
        "getScanStatus" => return status::scan_status(app).await,
        "getLyricsBySongId" | "getLyrics" => return lyrics::handle(app, name, params).await,
        "getArtistInfo2"
        | "getSimilarSongs"
        | "getSimilarSongs2"
        | "getSonicSimilarTracks"
        | "getSonicTextSearch" => {
            return similar::handle(app, user, name, params).await;
        }
        "createShare" | "getShares" | "updateShare" | "deleteShare" => {
            return shares::handle(app, user, name, params, headers).await;
        }
        "getAlbumList2" => Kind::Read(catalog::album_list),
        "getAlbum" => Kind::Read(catalog::album),
        "getArtists" => Kind::Read(catalog::artists),
        "getArtist" => Kind::Read(catalog::artist),
        "getSong" => Kind::Read(catalog::song),
        "search3" => Kind::Read(catalog::search),
        "getGenres" => Kind::Read(catalog::genres),
        "getRandomSongs" => Kind::Read(catalog::random_songs),
        "getMusicFolders" => Kind::Read(catalog::music_folders),
        "getIndexes" => Kind::Read(catalog::indexes),
        "getMusicDirectory" => Kind::Read(catalog::music_directory),
        "getInternetRadioStations" => Kind::Read(catalog::radio_stations),
        "getPodcasts" => Kind::Read(catalog::podcasts),
        "getNewestPodcasts" => Kind::Read(catalog::newest_podcasts),
        "getStarred2" => Kind::Read(catalog::starred2),
        "getPlaylists" => Kind::Read(playlists::get_playlists),
        "getPlaylist" => Kind::Read(playlists::get_playlist),
        "getPlayQueue" => Kind::Read(queue::get),
        "getPlayQueueByIndex" => Kind::Read(queue::get_by_index),
        "savePlayQueue" => Kind::Write(queue::save),
        "savePlayQueueByIndex" => Kind::Write(queue::save_by_index),
        "star" => Kind::Write(annotations::star),
        "unstar" => Kind::Write(annotations::unstar),
        "setRating" => Kind::Write(annotations::set_rating),
        "scrobble" => Kind::Write(annotations::scrobble),
        "createPlaylist" => Kind::Write(playlists::create_playlist),
        "updatePlaylist" => Kind::Write(playlists::update_playlist),
        "deletePlaylist" => Kind::Write(playlists::delete_playlist),
        _ => return not_implemented(),
    };
    let user = user.map(|u| u.id);
    let answer = app
        .db
        .run(move |c| match kind {
            Kind::Read(method) => method(c, &params, user),
            Kind::Write(method) => method(c, &params, user),
        })
        .await;
    match answer {
        Ok(Ok(body)) => ok(body),
        Ok(Err(failure)) => failed(&failure),
        Err(error) => {
            tracing::error!(method = name, error = %format!("{error:#}"), "метод не выполнился");
            failed(&Failure::internal())
        }
    }
}

/// Обложка: картинка с её типом; нет картинки или неизвестный идентификатор — 404.
async fn cover_art(app: &App, params: &Params) -> Response {
    let Some(id) = params.get("id") else {
        return failed(&Failure::missing("Нет параметра id"));
    };
    let source = covers::parse_id(id);
    let size = params
        .get("size")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|s| *s > 0);
    if let covers::Source::Playlist(playlist) = &source {
        return playlist_mosaic(app, playlist.clone(), size).await;
    }
    if let covers::Source::Artist(artist) = &source
        && let Some(response) = artist_photo(app, artist.clone(), size).await
    {
        return response;
    }
    // У исполнителя без фото обложка альбома ненадолго: фото может прийти из фона.
    let cache = if matches!(source, covers::Source::Artist(_)) {
        "private, max-age=600"
    } else {
        "private, max-age=86400"
    };
    picture(app, source, size, cache).await
}

/// Обложка плейлиста — мозаика из обложек его альбомов; нет ни одной — 404.
async fn playlist_mosaic(app: &App, playlist: String, size: Option<u32>) -> Response {
    let found = app
        .db
        .run(move |c| covers::playlist_tiles(c, &playlist))
        .await;
    let (key, tiles) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "мозаика плейлиста не нашлась в базе");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let music_dir = app.library.music_dir.clone();
    let tiles: Vec<_> = tiles
        .into_iter()
        .map(|(track, rel)| (track, music_dir.join(rel)))
        .collect();
    let covers = app.covers.clone();
    let picture = tokio::task::spawn_blocking(move || covers.mosaic(&key, &tiles, size)).await;
    match picture {
        Ok(Ok(Some(picture))) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, picture.mime.clone()),
                (header::CACHE_CONTROL, "private, max-age=86400".to_owned()),
            ],
            picture.data.clone(),
        )
            .into_response(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(error)) => {
            tracing::warn!(error = %format!("{error:#}"), "мозаика плейлиста не собралась");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "мозаика плейлиста упала");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Фото исполнителя, если оно есть. Сведений нет или пора обновить — запрос в фон, а пока обложка альбома.
async fn artist_photo(app: &App, artist: String, size: Option<u32>) -> Option<Response> {
    let artists = app.artists.clone();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let info = artists.info_cached(&artist)?;
        if info.as_ref().is_none_or(|i| i.stale) {
            artists.request(&artist);
        }
        match info {
            Some(i) if i.photo => artists.photo(&artist, size),
            _ => Ok(None),
        }
    })
    .await;
    match found {
        Ok(Ok(Some((mime, data)))) => Some(
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, "private, max-age=86400".to_owned()),
                ],
                data,
            )
                .into_response(),
        ),
        Ok(Ok(None)) => None,
        Ok(Err(error)) => {
            tracing::warn!(error = %format!("{error:#}"), "фото исполнителя не читается");
            None
        }
        Err(error) => {
            tracing::error!(%error, "фото исполнителя упало");
            None
        }
    }
}

/// Картинка источника нужного размера; нет её — 404. Общая для `getCoverArt` и ссылок.
pub(crate) async fn picture(
    app: &App,
    source: covers::Source,
    size: Option<u32>,
    cache: &'static str,
) -> Response {
    let found = app
        .db
        .run(move |c| {
            Ok(match covers::resolve(c, &source)? {
                Some(found) => Ok(found),
                None => Err(covers::deezer_album(c, &source)?),
            })
        })
        .await;
    let (track_id, rel) = match found {
        Ok(Ok(found)) => found,
        Ok(Err(Some(album))) => return deezer_cover(app, album, size, cache).await,
        Ok(Err(None)) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "обложка не нашлась в базе");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let path = app.library.music_dir.join(rel);
    let covers = app.covers.clone();
    let picture = tokio::task::spawn_blocking(move || covers.get(&track_id, &path, size)).await;
    match picture {
        Ok(Ok(Some(picture))) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, picture.mime.clone()),
                (header::CACHE_CONTROL, cache.to_owned()),
            ],
            picture.data.clone(),
        )
            .into_response(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(error)) => {
            tracing::warn!(error = %format!("{error:#}"), "обложка не читается");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "обложка упала");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Обложка альбома, найденная на Deezer.
async fn deezer_cover(
    app: &App,
    album: String,
    size: Option<u32>,
    cache: &'static str,
) -> Response {
    let artists = app.artists.clone();
    match tokio::task::spawn_blocking(move || artists.album_cover(&album, size)).await {
        Ok(Ok(Some((mime, data)))) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, cache.to_owned()),
            ],
            data,
        )
            .into_response(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(error)) => {
            tracing::warn!(error = %format!("{error:#}"), "обложка с Deezer не читается");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "обложка с Deezer упала");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_matches_known_md5() {
        // md5("sesame" + "c19b2d") из документации Subsonic.
        assert_eq!(
            token("sesame", "c19b2d"),
            "26719a1196d2a940705a59634eb18eab"
        );
    }

    #[test]
    fn params_from_query_and_body_with_repeats() {
        let params = Params::parse(
            Some("u=vik&songId=1&songId=2"),
            Some(b"songId=3&name=%D0%AF"),
        );
        assert_eq!(params.get("u"), Some("vik"));
        assert_eq!(params.all("songId").collect::<Vec<_>>(), ["1", "2", "3"]);
        assert_eq!(params.get("name"), Some("Я"));
        assert_eq!(params.get("nope"), None);
    }
}
