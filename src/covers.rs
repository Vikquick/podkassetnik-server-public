//! Обложки: какой файл несёт картинку, уменьшение до запрошенного размера и кэш уменьшенных.
//!
//! Картинок рядом с музыкой нет — только встроенные в файлы (разведка этапа 2).

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use image::imageops::FilterType;
use rusqlite::{Connection, OptionalExtension};

use crate::library::tags;

/// Сколько байт уменьшенных картинок держать в памяти.
const CACHE_LIMIT: usize = 64 * 1024 * 1024;
const JPEG_QUALITY: u8 = 85;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Track(String),
    Album(String),
    Artist(String),
    /// Мозаика плейлиста (`pl-…`); её собирает `Covers::mosaic`.
    Playlist(String),
    /// Голый идентификатор: может быть чем угодно из трёх.
    Any(String),
}

/// Разбор `coverArt`: `al-…`, `mf-…`, `ar-…`, `pl-…`, у Navidrome ещё с хвостом `_…`;
/// обложка диска `dc-альбом:диск` — обложка альбома (своих картинок у дисков нет).
pub fn parse_id(id: &str) -> Source {
    let strip = |rest: &str| rest.split('_').next().unwrap_or(rest).to_owned();
    if let Some(rest) = id.strip_prefix("dc-") {
        Source::Album(strip(rest).split(':').next().unwrap_or_default().to_owned())
    } else if let Some(rest) = id.strip_prefix("pl-") {
        Source::Playlist(strip(rest))
    } else if let Some(rest) = id.strip_prefix("mf-") {
        Source::Track(strip(rest))
    } else if let Some(rest) = id.strip_prefix("al-") {
        Source::Album(strip(rest))
    } else if let Some(rest) = id.strip_prefix("ar-") {
        Source::Artist(strip(rest))
    } else {
        Source::Any(id.to_owned())
    }
}

/// Трек, из файла которого берётся картинка: (идентификатор, путь относительно папки музыки).
pub fn resolve(conn: &Connection, source: &Source) -> Result<Option<(String, String)>> {
    let track = |id: &str| -> Result<Option<(String, String)>> {
        Ok(conn
            .query_row(
                "SELECT t.id, t.path FROM tracks t WHERE t.id = ?1 AND t.has_cover AND NOT t.missing",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    };
    let album = |id: &str| -> Result<Option<(String, String)>> {
        Ok(conn
            .query_row(
                "SELECT t.id, t.path FROM albums a JOIN tracks t ON t.id = a.cover_track_id
                 WHERE a.id = ?1 AND NOT a.missing AND NOT t.missing",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    };
    let artist = |id: &str| -> Result<Option<(String, String)>> {
        Ok(conn
            .query_row(
                "SELECT t.id, t.path FROM albums a JOIN tracks t ON t.id = a.cover_track_id
                 WHERE a.id IN (SELECT album_id FROM album_artists WHERE artist_id = ?1)
                   AND NOT a.missing AND NOT t.missing
                 ORDER BY a.created_at DESC, a.id LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    };
    // Трек без своей картинки показывает обложку альбома: так и у Navidrome.
    let track_or_album = |id: &str| -> Result<Option<(String, String)>> {
        if let Some(found) = track(id)? {
            return Ok(Some(found));
        }
        let album_id: Option<String> = conn
            .query_row(
                "SELECT album_id FROM tracks WHERE id = ?1 AND NOT missing",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        match album_id {
            Some(album_id) => album(&album_id),
            None => Ok(None),
        }
    };
    match source {
        Source::Track(id) => track_or_album(id),
        Source::Album(id) => album(id),
        Source::Artist(id) => artist(id),
        Source::Playlist(_) => Ok(None),
        Source::Any(id) => {
            if let Some(found) = track_or_album(id)? {
                return Ok(Some(found));
            }
            if let Some(found) = album(id)? {
                return Ok(Some(found));
            }
            artist(id)
        }
    }
}

/// Альбом, чья обложка с Deezer подойдёт источнику, когда своей картинки в файлах нет.
pub fn deezer_album(conn: &Connection, source: &Source) -> Result<Option<String>> {
    let album_of_track = |id: &str| -> Result<Option<String>> {
        Ok(conn
            .query_row(
                "SELECT album_id FROM tracks WHERE id = ?1 AND NOT missing",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    };
    let candidate = match source {
        Source::Album(id) => Some(id.clone()),
        Source::Track(id) => album_of_track(id)?,
        Source::Any(id) => Some(album_of_track(id)?.unwrap_or_else(|| id.clone())),
        Source::Artist(_) | Source::Playlist(_) => None,
    };
    let Some(album) = candidate else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT album_id FROM album_art WHERE album_id = ?1 AND found",
            [&album],
            |r| r.get(0),
        )
        .optional()?)
}

/// Число из строки (FNV-1a): хвост идентификатора обложки и «случайный», но постоянный порядок.
pub fn version(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Мозаика плейлиста: до четырёх разных альбомов с обложкой — (трек с картинкой, путь).
/// Выбор «случайный», но один и тот же, пока плейлист не изменится; так и у Navidrome.
/// Первое значение — ключ версии для кэша.
pub type Tiles = (String, Vec<(String, String)>);

pub fn playlist_tiles(conn: &Connection, id: &str) -> Result<Option<Tiles>> {
    let Some(changed) = conn
        .query_row(
            "SELECT changed_at FROM playlists WHERE id = ?1",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut statement = conn.prepare(
        "SELECT DISTINCT a.id, c.id, c.path FROM playlist_tracks pt
         JOIN tracks t ON t.id = pt.track_id AND NOT t.missing
         JOIN albums a ON a.id = t.album_id
         JOIN tracks c ON c.id = a.cover_track_id AND NOT c.missing
         WHERE pt.playlist_id = ?1",
    )?;
    let rows = statement.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut albums = Vec::new();
    for row in rows {
        let (album, track, path) = row?;
        albums.push((version(&format!("{id}\n{changed}\n{album}")), track, path));
    }
    albums.sort();
    let tiles = albums.into_iter().take(4).map(|(_, t, p)| (t, p)).collect();
    Ok(Some((format!("pl-{id}-{changed}"), tiles)))
}

#[derive(Debug)]
pub struct Picture {
    pub mime: String,
    pub data: Vec<u8>,
}

/// Уменьшить так, чтобы большая сторона была не больше `size`. `None` — оставить как есть:
/// картинка и так не больше или не разбирается.
pub fn shrink(data: &[u8], size: u32) -> Option<Vec<u8>> {
    let image = image::load_from_memory(data).ok()?;
    if size == 0 || image.width().max(image.height()) <= size {
        return None;
    }
    let small = image.resize(size, size, FilterType::Triangle).into_rgb8();
    let mut out = Cursor::new(Vec::new());
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    small.write_with_encoder(encoder).ok()?;
    Some(out.into_inner())
}

#[derive(Default)]
struct Cache {
    map: HashMap<(String, u32), Arc<Picture>>,
    order: VecDeque<(String, u32)>,
    bytes: usize,
}

/// Кэш уменьшенных картинок в памяти; вытесняются самые старые.
#[derive(Clone, Default)]
pub struct Covers {
    cache: Arc<Mutex<Cache>>,
}

impl Covers {
    /// Картинка трека `track_id` из файла `path` размером `size` (`None` — исходная).
    pub fn get(
        &self,
        track_id: &str,
        path: &Path,
        size: Option<u32>,
    ) -> Result<Option<Arc<Picture>>> {
        let key = size.map(|s| (track_id.to_owned(), s));
        if let Some(key) = &key
            && let Some(hit) = self.cache.lock().expect("кэш обложек").map.get(key)
        {
            return Ok(Some(hit.clone()));
        }
        let Some(cover) = tags::cover(path)? else {
            return Ok(None);
        };
        let picture = match size.and_then(|s| shrink(&cover.data, s)) {
            Some(data) => Picture {
                mime: "image/jpeg".to_owned(),
                data,
            },
            None => Picture {
                mime: cover.mime,
                data: cover.data,
            },
        };
        let picture = Arc::new(picture);
        if let Some(key) = key {
            self.remember(key, picture.clone());
        }
        Ok(Some(picture))
    }

    /// Мозаика 2×2 из обложек четырёх альбомов; альбомов меньше — обложка первого.
    pub fn mosaic(
        &self,
        key: &str,
        tiles: &[(String, std::path::PathBuf)],
        size: Option<u32>,
    ) -> Result<Option<Arc<Picture>>> {
        let Some((first, first_path)) = tiles.first() else {
            return Ok(None);
        };
        if tiles.len() < 4 {
            return self.get(first, first_path, size);
        }
        let size = size.unwrap_or(600).clamp(2, 2400);
        let cache_key = (key.to_owned(), size);
        if let Some(hit) = self.cache.lock().expect("кэш обложек").map.get(&cache_key) {
            return Ok(Some(hit.clone()));
        }
        let half = size / 2;
        let mut canvas = image::RgbImage::new(half * 2, half * 2);
        for (i, (_, path)) in tiles.iter().enumerate() {
            let Some(cover) = tags::cover(path)? else {
                continue;
            };
            let Ok(picture) = image::load_from_memory(&cover.data) else {
                continue;
            };
            let tile = picture
                .resize_to_fill(half, half, FilterType::Triangle)
                .into_rgb8();
            let (x, y) = ((i as u32 % 2) * half, (i as u32 / 2) * half);
            image::imageops::replace(&mut canvas, &tile, i64::from(x), i64::from(y));
        }
        let mut out = Cursor::new(Vec::new());
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
        canvas.write_with_encoder(encoder)?;
        let picture = Arc::new(Picture {
            mime: "image/jpeg".to_owned(),
            data: out.into_inner(),
        });
        self.remember(cache_key, picture.clone());
        Ok(Some(picture))
    }

    fn remember(&self, key: (String, u32), picture: Arc<Picture>) {
        let len = picture.data.len();
        if len > CACHE_LIMIT / 4 {
            return;
        }
        let mut cache = self.cache.lock().expect("кэш обложек");
        if cache.map.insert(key.clone(), picture).is_some() {
            return;
        }
        cache.order.push_back(key);
        cache.bytes += len;
        while cache.bytes > CACHE_LIMIT {
            let Some(old) = cache.order.pop_front() else {
                break;
            };
            if let Some(gone) = cache.map.remove(&old) {
                cache.bytes -= gone.data.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(parse_id("al-abc_6650b5a1"), Source::Album("abc".into()));
        assert_eq!(parse_id("mf-xyz"), Source::Track("xyz".into()));
        assert_eq!(parse_id("ar-q_0"), Source::Artist("q".into()));
        assert_eq!(parse_id("plain"), Source::Any("plain".into()));
        assert_eq!(parse_id("pl-p1_9f"), Source::Playlist("p1".into()));
        assert_eq!(parse_id("dc-a1:2"), Source::Album("a1".into()));
        assert_eq!(parse_id("dc-a1:2_77"), Source::Album("a1".into()));
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn shrinks_keeping_proportions() {
        let small = shrink(&png(1000, 800), 300).unwrap();
        let image = image::load_from_memory(&small).unwrap();
        assert_eq!((image.width(), image.height()), (300, 240));
        assert_eq!(
            image::guess_format(&small).unwrap(),
            image::ImageFormat::Jpeg
        );
        assert!(
            shrink(&png(200, 100), 300).is_none(),
            "меньше запрошенного — как есть"
        );
        assert!(shrink(b"not an image", 300).is_none());
    }
}
