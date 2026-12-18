//! Сырые теги файла: имя поля в нижнем регистре → все его значения, как они записаны.
//! Какие имена что значат — таблица ниже, она повторяет соответствия, по которым читает теги
//! Navidrome 0.65 (его файл соответствий — данные, не код): так одни и те же файлы дают
//! одинаковые названия, исполнителей, жанры и годы.

use std::collections::HashMap;

use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::mp4::{AtomData, AtomIdent, Ilst};
use lofty::ogg::tag::VorbisComments;
use lofty::prelude::*;
use lofty::tag::Tag;

pub const TITLE: &[&str] = &["tit2", "title", "©nam", "inam"];
pub const SUBTITLE: &[&str] = &[
    "tit3",
    "subtitle",
    "----:com.apple.itunes:subtitle",
    "wm/subtitle",
];
pub const ARTIST: &[&str] = &["tpe1", "artist", "©art", "author", "iart"];
pub const ARTISTS: &[&str] = &[
    "txxx:artists",
    "artists",
    "----:com.apple.itunes:artists",
    "wm/artists",
];
pub const ALBUM_ARTIST: &[&str] = &[
    "tpe2",
    "albumartist",
    "album artist",
    "album_artist",
    "aart",
    "wm/albumartist",
];
pub const ALBUM_ARTISTS: &[&str] = &["txxx:album artists", "albumartists"];
pub const ALBUM: &[&str] = &["talb", "album", "©alb", "wm/albumtitle", "iprd"];
pub const ALBUM_VERSION: &[&str] = &[
    "albumversion",
    "musicbrainz_albumcomment",
    "musicbrainz album comment",
];
pub const GENRE: &[&str] = &["tcon", "genre", "©gen", "wm/genre", "ignr"];
pub const COMPILATION: &[&str] = &["tcmp", "compilation", "cpil", "wm/iscompilation"];
pub const ORIGINAL_DATE: &[&str] = &[
    "tdor",
    "originaldate",
    "----:com.apple.itunes:originaldate",
    "wm/originalreleasetime",
    "tory",
    "originalyear",
    "----:com.apple.itunes:originalyear",
    "wm/originalreleaseyear",
    "origyear",
    "----:com.apple.itunes:origyear",
];
/// `tyer` — на случай, если кадр ID3v2.3 не превратился в `TDRC` при чтении.
pub const RECORDING_DATE: &[&str] = &[
    "tdrc",
    "date",
    "recordingdate",
    "icrd",
    "record date",
    "tyer",
];
pub const RELEASE_DATE: &[&str] = &["tdrl", "releasedate", "©day", "wm/year", "year"];
pub const DISC_SUBTITLE: &[&str] = &[
    "tsst",
    "discsubtitle",
    "----:com.apple.itunes:discsubtitle",
    "setsubtitle",
    "wm/setsubtitle",
];
pub const TITLE_SORT: &[&str] = &["tsot", "titlesort", "sonm", "wm/titlesortorder"];
pub const ARTIST_SORT: &[&str] = &["tsop", "artistsort", "soar", "wm/artistsortorder"];
pub const ALBUM_SORT: &[&str] = &["tsoa", "albumsort", "soal", "wm/albumsortorder"];
pub const ALBUM_ARTIST_SORT: &[&str] = &[
    "tso2",
    "txxx:albumartistsort",
    "albumartistsort",
    "soaa",
    "wm/albumartistsortorder",
];
pub const ARTISTS_SORT: &[&str] = &["artistssort"];
pub const ALBUM_ARTISTS_SORT: &[&str] = &["albumartistssort"];
pub const COMPOSER_SORT: &[&str] = &[
    "tsoc",
    "txxx:composersort",
    "composersort",
    "soco",
    "wm/composersortorder",
];
pub const LYRICIST_SORT: &[&str] = &["lyricistsort"];
/// Остальные роли участников (композитор, автор слов и др.): по ним тоже ищут.
pub const ROLES: &[&[&str]] = &[
    &[
        "tcom",
        "composer",
        "©wrt",
        "wm/composer",
        "imus",
        "writer",
        "txxx:writer",
        "iwri",
    ],
    &[
        "text",
        "lyricist",
        "----:com.apple.itunes:lyricist",
        "wm/writer",
    ],
    &[
        "tpe3",
        "conductor",
        "----:com.apple.itunes:conductor",
        "wm/conductor",
    ],
    &["txxx:director", "director", "©dir", "wm/director"],
    &[
        "tipl:dj-mix",
        "ipls:dj-mix",
        "djmixer",
        "----:com.apple.itunes:djmixer",
        "wm/djmixer",
    ],
    &[
        "tipl:mix",
        "ipls:mix",
        "mixer",
        "----:com.apple.itunes:mixer",
        "wm/mixer",
    ],
    &[
        "tipl:engineer",
        "ipls:engineer",
        "engineer",
        "----:com.apple.itunes:engineer",
        "wm/engineer",
        "ieng",
    ],
    &[
        "tipl:producer",
        "ipls:producer",
        "producer",
        "----:com.apple.itunes:producer",
        "wm/producer",
        "ipro",
    ],
    &[
        "tpe4",
        "remixer",
        "mixartist",
        "----:com.apple.itunes:remixer",
        "wm/modifiedby",
    ],
    &["tipl:arranger", "ipls:arranger", "arranger"],
];
/// Исполнители-музыканты: «Имя (инструмент)».
pub const PERFORMER: &[&str] = &["performer"];

/// Чем разделены несколько исполнителей в одном значении.
pub const ARTIST_SEPARATORS: &[char] = &[';'];
/// Чем разделены несколько композиторов, продюсеров и т. п. в одном значении.
pub const ROLE_SEPARATORS: &[char] = &[';', '/'];
/// Чем разделены несколько жанров в одном значении.
pub const GENRE_SEPARATORS: &[char] = &[';', '/', ','];
/// Чем соединяются несколько исполнителей в подписи.
pub const ARTIST_JOINER: &str = " • ";

#[derive(Debug, Default, Clone)]
pub struct Raw(HashMap<String, Vec<String>>);

impl Raw {
    pub fn push(&mut self, key: &str, value: &str) {
        self.0
            .entry(key.trim().to_lowercase())
            .or_default()
            .push(value.to_owned());
    }

    /// Все значения всех имён по порядку таблицы, без пустых и повторов.
    pub fn all(&self, aliases: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for alias in aliases {
            for value in self.0.get(*alias).into_iter().flatten() {
                let value = value.trim();
                if !value.is_empty() && !out.iter().any(|v| v == value) {
                    out.push(value.to_owned());
                }
            }
        }
        out
    }

    pub fn first(&self, aliases: &[&str]) -> Option<String> {
        self.all(aliases).into_iter().next()
    }

    /// Значения, разрезанные по разделителям, без пустых и повторов.
    pub fn split(&self, aliases: &[&str], separators: &[char]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for value in self.all(aliases) {
            for part in value.split(separators) {
                let part = part.trim();
                if !part.is_empty() && !out.iter().any(|v| v == part) {
                    out.push(part.to_owned());
                }
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn from_vorbis(tag: &VorbisComments) -> Self {
        let mut raw = Self::default();
        for (key, value) in tag.items() {
            raw.push(key, value);
        }
        raw
    }

    pub fn from_id3v2(tag: &Id3v2Tag) -> Self {
        let mut raw = Self::default();
        for frame in tag {
            match frame {
                Frame::Text(text) => {
                    // Несколько значений ID3v2.4 разделены нулевым знаком.
                    for value in text.value.split('\0') {
                        raw.push(frame.id_str(), value);
                    }
                }
                Frame::UserText(text) => {
                    let name = text.description.to_lowercase();
                    for value in text.content.split('\0') {
                        raw.push(&format!("txxx:{name}"), value);
                        raw.push(&name, value);
                    }
                }
                Frame::Timestamp(stamp) => raw.push(frame.id_str(), &stamp.timestamp.to_string()),
                // Список участников: роль → имя.
                Frame::KeyValue(list) if frame.id_str() == "TIPL" => {
                    for (role, name) in list.key_value_pairs.iter() {
                        raw.push(&format!("tipl:{}", role.to_lowercase()), name);
                    }
                }
                _ => {}
            }
        }
        raw
    }

    pub fn from_ilst(tag: &Ilst) -> Self {
        let mut raw = Self::default();
        for atom in tag {
            let key = match atom.ident() {
                AtomIdent::Fourcc(code) => code
                    .iter()
                    .map(|&b| if b == 0xA9 { '©' } else { b as char })
                    .collect::<String>(),
                AtomIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
            };
            for data in atom.data() {
                match data {
                    AtomData::UTF8(text) | AtomData::UTF16(text) => raw.push(&key, text),
                    AtomData::Bool(true) => raw.push(&key, "1"),
                    _ => {}
                }
            }
        }
        raw
    }

    /// Запасной путь для форматов без своего разбора: общие поля lofty под именами таблицы.
    pub fn from_generic(tag: &Tag) -> Self {
        let mut raw = Self::default();
        let keys = [
            (ItemKey::TrackTitle, "title"),
            (ItemKey::TrackSubtitle, "subtitle"),
            (ItemKey::TrackArtist, "artist"),
            (ItemKey::TrackArtists, "artists"),
            (ItemKey::AlbumArtist, "albumartist"),
            (ItemKey::AlbumTitle, "album"),
            (ItemKey::Genre, "genre"),
            (ItemKey::RecordingDate, "date"),
            (ItemKey::Year, "year"),
            (ItemKey::OriginalReleaseDate, "originaldate"),
            (ItemKey::ReleaseDate, "releasedate"),
            (ItemKey::FlagCompilation, "compilation"),
            (ItemKey::SetSubtitle, "discsubtitle"),
            (ItemKey::TrackTitleSortOrder, "titlesort"),
            (ItemKey::TrackArtistSortOrder, "artistsort"),
            (ItemKey::AlbumTitleSortOrder, "albumsort"),
            (ItemKey::AlbumArtistSortOrder, "albumartistsort"),
            (ItemKey::Composer, "composer"),
            (ItemKey::Lyricist, "lyricist"),
            (ItemKey::Conductor, "conductor"),
            (ItemKey::Director, "director"),
            (ItemKey::MixDj, "djmixer"),
            (ItemKey::MixEngineer, "mixer"),
            (ItemKey::Engineer, "engineer"),
            (ItemKey::Producer, "producer"),
            (ItemKey::Remixer, "remixer"),
            (ItemKey::Arranger, "arranger"),
            (ItemKey::Performer, "performer"),
        ];
        for (key, name) in keys {
            for value in tag.get_strings(key) {
                raw.push(name, value);
            }
        }
        raw
    }
}

/// Год из начала даты: «2004», «2004-05-01», «2004/05». «0001-01-01» — пустая дата (так её
/// пишут некоторые программы), годы до 1000 года не считаются.
pub fn year_of(value: &str) -> Option<i32> {
    let digits: String = value.trim().chars().take(4).collect();
    if digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit()) {
        digits.parse().ok().filter(|y| *y >= 1000)
    } else {
        None
    }
}

/// Слова, после которых в поле «исполнитель» идут приглашённые участники.
const FEATURING: &[&str] = &[" feat. ", " ft. "];

/// «A feat. B» → «A», «B» (без учёта регистра «feat.»).
fn split_featuring(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let hit = FEATURING.iter().find(|word| {
            bytes.len() - i >= word.len()
                && bytes[i..i + word.len()].eq_ignore_ascii_case(word.as_bytes())
        });
        match hit {
            // Слова — только ASCII, значит, границы — границы знаков.
            Some(word) => {
                parts.push(value[start..i].trim().to_owned());
                i += word.len();
                start = i;
            }
            None => i += 1,
        }
    }
    parts.push(value[start..].trim().to_owned());
    parts.retain(|p| !p.is_empty());
    parts
}

/// Без повторов без учёта регистра; остаётся первое написание.
fn distinct_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let key = name.to_lowercase();
        if !out.iter().any(|n| n.to_lowercase() == key) {
            out.push(name);
        }
    }
    out
}

/// Жанр ID3v1 числом — «(17)» или «17» — словом.
pub fn genre_name(value: &str) -> String {
    let inner = value.trim().trim_start_matches('(').trim_end_matches(')');
    match inner.parse::<usize>() {
        Ok(n) if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) => {
            lofty::id3::v1::GENRES
                .get(n)
                .map(|g| (*g).to_owned())
                .unwrap_or_else(|| value.trim().to_owned())
        }
        _ => value.trim().to_owned(),
    }
}

/// Что сканер берёт из сырых тегов по правилам Navidrome.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Meaning {
    /// Название с подзаголовком в скобках.
    pub title: Option<String>,
    /// Название альбома с версией в скобках.
    pub album: Option<String>,
    /// Значения поля «исполнитель» как есть — из них складывается подпись.
    pub artists_shown: Vec<String>,
    /// Исполнители трека как участники: поле «исполнители», без него — поле «исполнитель»,
    /// разрезанное по «;» и «feat.».
    pub artists: Vec<String>,
    pub album_artists_shown: Vec<String>,
    pub album_artists: Vec<String>,
    pub compilation: bool,
    pub genres: Vec<String>,
    /// Год записи (после правила дат), год выпуска и исходный год.
    pub year: Option<i32>,
    pub original_year: Option<i32>,
    /// Название без подзаголовка — так его индексирует поиск.
    pub plain_title: Option<String>,
    /// Альбом без версии — так его индексирует поиск.
    pub plain_album: Option<String>,
    pub disc_subtitle: Option<String>,
    /// Сортировочные имена (теги вида TITLESORT); без тега — пусто.
    pub sort_title: Option<String>,
    pub sort_artist: Option<String>,
    pub sort_album: Option<String>,
    pub sort_album_artist: Option<String>,
    /// Участники остальных ролей: композиторы, авторы слов, продюсеры, музыканты…
    pub contributors: Vec<String>,
    /// Сортировочные имена участников («Grande, Ariana»): по ним тоже ищут.
    pub sort_names: Vec<String>,
}

/// «Имя (инструмент)» → «Имя».
fn performer_name(value: &str) -> &str {
    let value = value.trim();
    match (value.ends_with(')'), value.rfind(" (")) {
        (true, Some(at)) if at > 0 => value[..at].trim(),
        _ => value,
    }
}

impl Raw {
    fn joined(&self, aliases: &[&str]) -> Option<String> {
        let all = self.all(aliases);
        (!all.is_empty()).then(|| all.join(" "))
    }

    /// Сортировочные имена композиторов и авторов слов — по одному на имя, по порядку.
    fn role_sort_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (names, sorts) in [(ROLES[0], COMPOSER_SORT), (ROLES[1], LYRICIST_SORT)] {
            let count = self.split(names, ROLE_SEPARATORS).len();
            out.extend(self.split(sorts, ROLE_SEPARATORS).into_iter().take(count));
        }
        out
    }

    fn contributors(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |name: &str| {
            if !name.is_empty() && !out.iter().any(|n| n == name) {
                out.push(name.to_owned());
            }
        };
        for aliases in ROLES {
            for name in self.split(aliases, ROLE_SEPARATORS) {
                add(&name);
            }
        }
        for value in self.split(PERFORMER, ARTIST_SEPARATORS) {
            add(performer_name(&value));
        }
        out
    }

    pub fn meaning(&self) -> Meaning {
        let plain_title = self.first(TITLE);
        let plain_album = self.first(ALBUM);
        let title = plain_title.clone().map(|t| match self.first(SUBTITLE) {
            Some(sub) => format!("{t} ({sub})"),
            None => t,
        });
        let album = plain_album
            .clone()
            .map(|a| match self.first(ALBUM_VERSION) {
                Some(version) => format!("{a} ({version})"),
                None => a,
            });
        let split_people = |plural: &[&str], singular: &[&str]| -> Vec<String> {
            let many = self.split(plural, ARTIST_SEPARATORS);
            if many.is_empty() {
                self.split(singular, ARTIST_SEPARATORS)
                    .iter()
                    .flat_map(|v| split_featuring(v))
                    .collect()
            } else {
                many
            }
        };
        let participants =
            |plural: &[&str], singular: &[&str]| distinct_names(split_people(plural, singular));
        let artists_shown = self.all(ARTIST);
        let artists = participants(ARTISTS, ARTIST);
        let album_artists_shown = self.all(ALBUM_ARTIST);
        let album_artists = participants(ALBUM_ARTISTS, ALBUM_ARTIST);
        // Сортировочные имена режутся так же, как имена (и ещё по « / »), и идут парами с ними
        // по порядку.
        let sorts = |plural: &[&str], singular: &[&str], count: usize| -> Vec<String> {
            split_people(plural, singular)
                .iter()
                .flat_map(|v| v.split(" / ").map(str::trim).map(str::to_owned))
                .filter(|v| !v.is_empty())
                .take(count)
                .collect()
        };
        let artist_sorts = sorts(ARTISTS_SORT, ARTIST_SORT, artists.len());
        let album_artist_sorts = sorts(ALBUM_ARTISTS_SORT, ALBUM_ARTIST_SORT, album_artists.len());
        let compilation = self
            .first(COMPILATION)
            .is_some_and(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"));
        let mut genres: Vec<String> = Vec::new();
        for genre in self.split(GENRE, GENRE_SEPARATORS) {
            let genre = genre_name(&genre);
            if !genre.is_empty() && !genres.contains(&genre) {
                genres.push(genre);
            }
        }
        // Даты: есть исходная, а даты выпуска нет — значит, «дата» в файле — это выпуск
        // (так пишет Picard), а годом записи считается исходная.
        let mut recording = self.first(RECORDING_DATE).and_then(|d| year_of(&d));
        let original = self.first(ORIGINAL_DATE).and_then(|d| year_of(&d));
        let mut release = self.first(RELEASE_DATE).and_then(|d| year_of(&d));
        if release.is_none() && original.is_some() {
            release = recording;
            recording = original;
        }
        Meaning {
            title,
            album,
            artists_shown,
            artists,
            album_artists_shown,
            album_artists,
            compilation,
            genres,
            year: recording.or(release).or(original),
            original_year: original,
            plain_title,
            plain_album,
            disc_subtitle: self.first(DISC_SUBTITLE),
            sort_title: self.joined(TITLE_SORT),
            sort_artist: artist_sorts.first().cloned(),
            sort_album: self.joined(ALBUM_SORT),
            sort_album_artist: album_artist_sorts.first().cloned(),
            contributors: self.contributors(),
            sort_names: artist_sorts
                .into_iter()
                .chain(album_artist_sorts)
                .chain(self.role_sort_names())
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pairs: &[(&str, &str)]) -> Raw {
        let mut raw = Raw::default();
        for (k, v) in pairs {
            raw.push(k, v);
        }
        raw
    }

    #[test]
    fn artists_like_navidrome() {
        // Поле AUTHOR — тоже исполнитель; поле ARTISTS — участники.
        let m = raw(&[("ARTIST", "Pain"), ("ARTISTS", "Pain"), ("AUTHOR", "Peter")]).meaning();
        assert_eq!(m.artists_shown, ["Pain", "Peter"]);
        assert_eq!(m.artists, ["Pain"]);
        // Подпись — значения как есть, участники — разрезанные по «;» и «feat.».
        let m = raw(&[("ARTIST", "Rezz; 13")]).meaning();
        assert_eq!(m.artists_shown, ["Rezz; 13"]);
        assert_eq!(m.artists, ["Rezz", "13"]);
        let m = raw(&[("ARTIST", "Post Malone Feat. G-Eazy & YG")]).meaning();
        assert_eq!(m.artists, ["Post Malone", "G-Eazy & YG"]);
        let m = raw(&[("ARTIST", "Basic Boy feat. Tveth ft. Ёж")]).meaning();
        assert_eq!(m.artists, ["Basic Boy", "Tveth", "Ёж"]);
        // Разные написания одного имени — один участник.
        let m = raw(&[
            ("ALBUM ARTIST", "Cage The Elephant"),
            ("ALBUM_ARTIST", "Cage the Elephant"),
        ])
        .meaning();
        assert_eq!(m.album_artists_shown.len(), 2);
        assert_eq!(m.album_artists, ["Cage The Elephant"]);
        // «/» исполнителей не делит; значения поля ARTISTS не режутся по «feat.».
        let m = raw(&[
            ("TPE1", "DOPE D.O.D."),
            ("TXXX:ARTISTS", "DOPE D.O.D./Kwam.e"),
        ]);
        let m = m.meaning();
        assert_eq!(m.artists_shown, ["DOPE D.O.D."]);
        assert_eq!(m.artists, ["DOPE D.O.D./Kwam.e"]);
        let m = raw(&[
            ("ALBUMARTIST", "A"),
            ("ALBUMARTIST", "B"),
            ("ALBUMARTISTS", "A;C"),
        ])
        .meaning();
        assert_eq!(m.album_artists_shown, ["A", "B"]);
        assert_eq!(m.album_artists, ["A", "C"]);
    }

    #[test]
    fn genres_are_split() {
        let m = raw(&[("GENRE", "Punk/Rock"), ("GENRE", "Rap, Hip-Hop; Rock")]).meaning();
        assert_eq!(m.genres, ["Punk", "Rock", "Rap", "Hip-Hop"]);
        let m = raw(&[("TCON", "(17)")]).meaning();
        assert_eq!(m.genres, ["Rock"]);
        let m = raw(&[("GENRE", r"Abstract\Trip Hop")]).meaning();
        assert_eq!(m.genres, [r"Abstract\Trip Hop"]);
    }

    #[test]
    fn dates_like_navidrome() {
        // Picard: DATE — выпуск, ORIGINALDATE — исходная.
        let m = raw(&[("DATE", "2007-07-24"), ("ORIGINALDATE", "1990-10-09")]).meaning();
        assert_eq!((m.year, m.original_year), (Some(1990), Some(1990)));
        // Дата выпуска есть — DATE остаётся датой записи.
        let m = raw(&[
            ("DATE", "1992-01-01"),
            ("ORIGINALYEAR", "1991"),
            ("YEAR", "1992"),
        ])
        .meaning();
        assert_eq!((m.year, m.original_year), (Some(1992), Some(1991)));
        let m = raw(&[("YEAR", "2017")]).meaning();
        assert_eq!(m.year, Some(2017));
        assert_eq!(raw(&[]).meaning().year, None);
        // «0001-01-01» — пустая дата: правило дат не срабатывает.
        let m = raw(&[
            ("DATE", "2019-11-15"),
            ("ORIGINALDATE", "0001-01-01"),
            ("ORIGINALYEAR", "1"),
        ])
        .meaning();
        assert_eq!((m.year, m.original_year), (Some(2019), None));
        assert_eq!(year_of("2004-05-01"), Some(2004));
        assert_eq!(year_of(" 1999/1 "), Some(1999));
        assert_eq!(year_of("0000"), None);
        assert_eq!(year_of("abc"), None);
        assert_eq!(year_of("20"), None);
    }

    #[test]
    fn subtitle_and_version() {
        let m = raw(&[
            ("TITLE", "Odissi"),
            ("SUBTITLE", "album “Out of Time”"),
            ("ALBUM", "Out of Time"),
            ("MUSICBRAINZ_ALBUMCOMMENT", "Bandcamp"),
        ])
        .meaning();
        assert_eq!(m.title.as_deref(), Some("Odissi (album “Out of Time”)"));
        assert_eq!(m.album.as_deref(), Some("Out of Time (Bandcamp)"));
        assert_eq!(m.plain_title.as_deref(), Some("Odissi"));
    }

    #[test]
    fn roles_and_sort_names() {
        let m = raw(&[
            ("COMPOSER", "Aurora Aksnes"),
            ("COMPOSER", "Martin Sjolie/Aurora Aksnes"),
            ("LYRICIST", "Marian Gold, Martin Lister"),
            ("PERFORMER", "Jared Champion (drums)"),
            ("PERFORMER", "Cage the Elephant"),
            ("TIPL:PRODUCER", "Tony Hendrik"),
            ("ARTIST", "Aurora feat. Guest"),
            ("ARTISTSORT", "Aurora / Guest, A."),
            ("COMPOSERSORT", "Aksnes, Aurora"),
            ("DISCSUBTITLE", "Live"),
        ])
        .meaning();
        assert_eq!(
            m.contributors,
            [
                "Aurora Aksnes",
                "Martin Sjolie",
                "Marian Gold, Martin Lister",
                "Tony Hendrik",
                "Jared Champion",
                "Cage the Elephant"
            ]
        );
        assert_eq!(m.sort_artist.as_deref(), Some("Aurora"));
        assert_eq!(m.sort_names, ["Aurora", "Guest, A.", "Aksnes, Aurora"]);
        assert_eq!(m.sort_title, None);
        assert_eq!(m.disc_subtitle.as_deref(), Some("Live"));
    }
}
