//! Чтение тегов, свойств звука и встроенной обложки. Файлы только читаются.

use std::path::Path;

use anyhow::{Context, Result};
use lofty::config::ParseOptions;
use lofty::file::{FileType, TaggedFile};
use lofty::flac::FlacFile;
use lofty::mp4::Mp4File;
use lofty::mpeg::MpegFile;
use lofty::picture::PictureType;
use lofty::prelude::*;
use lofty::probe::Probe;

use super::raw::{ARTIST_JOINER, Raw};
use super::search::SearchTags;
use super::{UNKNOWN_ALBUM, UNKNOWN_ARTIST, VARIOUS_ARTISTS};

/// Всё, что сканер берёт из одного файла.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackTags {
    /// Название с подзаголовком в скобках, как у Navidrome.
    pub title: String,
    /// Исполнитель трека для подписи: несколько — через « • ».
    pub artist: String,
    /// Исполнители трека по отдельности; первый — основной.
    pub artists: Vec<String>,
    /// Название альбома с версией в скобках.
    pub album: String,
    /// Исполнитель альбома для подписи; без тега — исполнитель трека («Various Artists» у сборника).
    pub album_artist: String,
    pub album_artists: Vec<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub disc_subtitle: Option<String>,
    pub year: Option<i32>,
    pub original_year: Option<i32>,
    /// Жанры по отдельности (тег разрезан по «;», «/», «,»).
    pub genres: Vec<String>,
    pub mbz_album_id: Option<String>,
    pub mbz_track_id: Option<String>,
    pub duration: f64,
    /// Кбит/с.
    pub bit_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub has_cover: bool,
    /// Что ещё кладётся в поисковый указатель.
    pub search: SearchTags,
    /// Выравнивание громкости из тегов `REPLAYGAIN_*`.
    pub replay_gain: ReplayGain,
}

/// Выравнивание громкости: усиление в дБ и пик. Поля — как `replayGain` OpenSubsonic.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayGain {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_gain: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_peak: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_gain: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_peak: Option<f64>,
}

impl ReplayGain {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Число из тега вида «-7.23 dB» или «0,988»; не число или не конечное — нет значения.
pub(crate) fn gain_number(text: &str) -> Option<f64> {
    let text = text.trim().replace(',', ".");
    let end = text
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || *c == '.' || ((*c == '-' || *c == '+') && *i == 0)))
        .map_or(text.len(), |(i, _)| i);
    text[..end].parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Усиление из тега `R128_*_GAIN` (целое Q7.8 к −23 LUFS) в шкале ReplayGain (−18 LUFS):
/// делится на 256 и плюс 5 дБ — так же считает Navidrome.
pub(crate) fn r128_gain(text: &str) -> Option<f64> {
    let value: i32 = text.trim().parse().ok()?;
    Some(f64::from(value) / 256.0 + 5.0)
}

/// Тег `R128_*` (во FLAC — комментарий, в MP3 — кадр TXXX).
fn r128(raw: &Raw, key: &str) -> Option<f64> {
    raw.first(&[key, &format!("txxx:{key}")])
        .and_then(|v| r128_gain(&v))
}

impl TrackTags {
    pub fn genre(&self) -> Option<&str> {
        self.genres.first().map(String::as_str)
    }
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Сырые теги и сам файл. Сырые поля читаются из «родного» тега формата: общий слой lofty
/// теряет повторы и поля вроде `ARTISTS` и `AUTHOR`.
fn open(path: &Path) -> Result<(Raw, TaggedFile)> {
    let options = ParseOptions::new().read_cover_art(true);
    let probe = Probe::open(path)
        .with_context(|| format!("не открывается {}", path.display()))?
        .options(options)
        .guess_file_type()
        .with_context(|| format!("не читается {}", path.display()))?;
    let file_type = probe.file_type();
    let mut reader = probe.into_inner();
    let failed = || format!("не читается {}", path.display());
    let (raw, tagged): (Raw, TaggedFile) = match file_type {
        Some(FileType::Flac) => {
            let file = FlacFile::read_from(&mut reader, options).with_context(failed)?;
            let raw = file
                .vorbis_comments()
                .map(Raw::from_vorbis)
                .unwrap_or_default();
            (raw, file.into())
        }
        Some(FileType::Mpeg) => {
            let file = MpegFile::read_from(&mut reader, options).with_context(failed)?;
            let raw = file.id3v2().map(Raw::from_id3v2).unwrap_or_default();
            (raw, file.into())
        }
        Some(FileType::Mp4) => {
            let file = Mp4File::read_from(&mut reader, options).with_context(failed)?;
            let raw = file.ilst().map(Raw::from_ilst).unwrap_or_default();
            (raw, file.into())
        }
        _ => {
            let tagged = Probe::open(path)
                .with_context(failed)?
                .options(options)
                .read()
                .with_context(failed)?;
            (Raw::default(), tagged)
        }
    };
    if raw.is_empty() {
        let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
        return Ok((tag.map(Raw::from_generic).unwrap_or_default(), tagged));
    }
    Ok((raw, tagged))
}

pub fn read(path: &Path) -> Result<TrackTags> {
    let (raw, tagged) = open(path)?;
    let properties = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let meaning = raw.meaning();

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let get = |key: ItemKey| tag.and_then(|t| clean(t.get_string(key)));

    let (artist, artists) = if meaning.artists.is_empty() {
        (UNKNOWN_ARTIST.to_owned(), vec![UNKNOWN_ARTIST.to_owned()])
    } else if meaning.artists_shown.is_empty() {
        (meaning.artists.join(ARTIST_JOINER), meaning.artists.clone())
    } else {
        (
            meaning.artists_shown.join(ARTIST_JOINER),
            meaning.artists.clone(),
        )
    };
    let (album_artist, album_artists) = if !meaning.album_artists.is_empty() {
        let shown = if meaning.album_artists_shown.is_empty() {
            &meaning.album_artists
        } else {
            &meaning.album_artists_shown
        };
        (shown.join(ARTIST_JOINER), meaning.album_artists.clone())
    } else if meaning.compilation {
        (VARIOUS_ARTISTS.to_owned(), vec![VARIOUS_ARTISTS.to_owned()])
    } else {
        (artist.clone(), artists.clone())
    };

    Ok(TrackTags {
        title: meaning.title.unwrap_or(stem),
        artist,
        artists,
        album: meaning.album.unwrap_or_else(|| UNKNOWN_ALBUM.to_owned()),
        album_artist,
        album_artists,
        track_no: tag.and_then(|t| t.track()),
        disc_no: tag.and_then(|t| t.disk()),
        disc_subtitle: meaning
            .disc_subtitle
            .clone()
            .or_else(|| get(ItemKey::SetSubtitle)),
        year: meaning.year,
        original_year: meaning.original_year,
        genres: meaning.genres,
        mbz_album_id: get(ItemKey::MusicBrainzReleaseId),
        mbz_track_id: get(ItemKey::MusicBrainzRecordingId),
        // Как у Navidrome: до сотых секунды (209,159 → 209,16), иначе 220,995 показывается как 3:40, а не 3:41.
        duration: (properties.duration().as_secs_f64() * 100.0).round() / 100.0,
        bit_rate: (tagged.file_type() == FileType::Flac)
            .then(|| flac_bit_rate(path))
            .flatten()
            .or(properties.audio_bitrate())
            .or(properties.overall_bitrate()),
        bit_depth: properties.bit_depth(),
        sample_rate: properties.sample_rate(),
        channels: properties.channels(),
        has_cover: tag.is_some_and(|t| !t.pictures().is_empty()),
        search: SearchTags {
            plain_title: meaning.plain_title,
            plain_album: meaning.plain_album,
            sort_title: meaning.sort_title,
            sort_artist: meaning.sort_artist,
            sort_album: meaning.sort_album,
            sort_album_artist: meaning.sort_album_artist,
            contributors: meaning.contributors,
            sort_names: meaning.sort_names,
        },
        replay_gain: ReplayGain {
            track_gain: get(ItemKey::ReplayGainTrackGain)
                .and_then(|v| gain_number(&v))
                .or_else(|| r128(&raw, "r128_track_gain")),
            track_peak: get(ItemKey::ReplayGainTrackPeak).and_then(|v| gain_number(&v)),
            album_gain: get(ItemKey::ReplayGainAlbumGain)
                .and_then(|v| gain_number(&v))
                .or_else(|| r128(&raw, "r128_album_gain")),
            album_peak: get(ItemKey::ReplayGainAlbumPeak).and_then(|v| gain_number(&v)),
        },
    })
}

/// Битрейт FLAC, как его считает Navidrome (TagLib): звуковой поток — файл без тега ID3 в начале
/// и без блоков метаданных — в битах на длительность в миллисекундах, с округлением.
fn flac_bit_rate(path: &Path) -> Option<u32> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut head = [0u8; 10];
    file.read_exact(&mut head).ok()?;
    let mut start = 0u64;
    if &head[..3] == b"ID3" {
        let tag = head[6..10]
            .iter()
            .fold(0u64, |a, &b| (a << 7) | u64::from(b & 0x7f));
        start = 10 + tag;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    let mut stream = start + 4;
    let (mut rate, mut samples) = (0u64, 0u64);
    loop {
        let mut block = [0u8; 4];
        file.read_exact(&mut block).ok()?;
        let len = u64::from(u32::from_be_bytes([0, block[1], block[2], block[3]]));
        let mut skip = len;
        if block[0] & 0x7f == 0 && len >= 18 {
            let mut info = [0u8; 18];
            file.read_exact(&mut info).ok()?;
            let packed = u64::from_be_bytes(info[10..18].try_into().ok()?);
            rate = packed >> 44;
            samples = packed & ((1 << 36) - 1);
            skip -= 18;
        }
        file.seek(SeekFrom::Current(i64::try_from(skip).ok()?))
            .ok()?;
        stream += 4 + len;
        if block[0] & 0x80 != 0 {
            break;
        }
    }
    if rate == 0 || samples == 0 || stream >= size {
        return None;
    }
    let millis = samples as f64 * 1000.0 / rate as f64;
    Some(((size - stream) as f64 * 8.0 / millis + 0.5) as u32)
}

/// Встроенная картинка: сначала передняя обложка, иначе первая попавшаяся.
pub struct Cover {
    pub mime: String,
    pub data: Vec<u8>,
}

pub fn cover(path: &Path) -> Result<Option<Cover>> {
    let tagged = Probe::open(path)?
        .options(ParseOptions::new().read_properties(false))
        .read()?;
    let pictures: Vec<_> = tagged.tags().iter().flat_map(|t| t.pictures()).collect();
    let picture = pictures
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures.first());
    Ok(picture.map(|p| Cover {
        mime: p
            .mime_type()
            .map(|m| m.as_str().to_owned())
            .unwrap_or_else(|| "image/jpeg".to_owned()),
        data: p.data().to_vec(),
    }))
}
