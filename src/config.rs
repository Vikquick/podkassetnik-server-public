//! Настройки: значения по умолчанию ← файл TOML ← переменные окружения `PODKASSETNIK_*`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Префикс переменных окружения.
pub const ENV_PREFIX: &str = "PODKASSETNIK_";
/// Переменная с путём к файлу настроек.
pub const ENV_CONFIG: &str = "PODKASSETNIK_CONFIG";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Адрес и порт, на которых слушает сервер.
    pub listen: String,
    /// Папка с базой и ключом паролей; только сюда сервер пишет.
    pub data_dir: PathBuf,
    /// Папка с музыкой; сервер её только читает.
    pub music_dir: PathBuf,
    /// Файл ключа, которым зашифрованы пароли. По умолчанию — `password.key` в папке данных.
    pub password_key_file: Option<PathBuf>,
    /// Подробность журнала в виде фильтра `tracing` (`info`, `debug`, `podkassetnik_server=debug`).
    pub log: String,
    /// Как часто сканировать библиотеку, в минутах; 0 — только при запуске.
    pub scan_interval_minutes: u64,
    /// База Navidrome, откуда брать идентификаторы знакомых ему файлов; читается только копия.
    pub navidrome_db: Option<PathBuf>,
    /// Предел кэша сжатых для «экономии» треков, в мегабайтах.
    pub transcode_cache_mb: u64,
    /// Брать фото и похожих исполнителей с Deezer.
    pub artist_info: bool,
    /// Адрес API Deezer (в тестах — поддельный).
    pub deezer_url: String,
    /// Адрес AudioMuse, например `http://audiomuse:8000`.
    pub audiomuse_url: Option<String>,
    /// Файл с ключом API AudioMuse; без него AudioMuse не спрашивается.
    pub audiomuse_token_file: Option<PathBuf>,
    /// Папка собранного сайта «Подкассетник»; если задана, сервер сам отдаёт сайт.
    pub site_dir: Option<PathBuf>,
    /// Следить за папкой музыки и сканировать сразу после изменений.
    pub watch: bool,
    /// Сколько суточных копий базы хранить в `backups` папки данных; 0 — не копировать.
    pub backups: u32,
    /// Сколько прокси дописывают адрес в `X-Forwarded-For` перед сервером: 1 — только
    /// Traefik, 2 — Traefik и nginx сайта. По нему узнаётся адрес для предела подбора паролей.
    pub trusted_proxies: usize,
    /// Брать тексты песен из LRCLIB для треков без своего текста.
    pub online_lyrics: bool,
    /// Адрес LRCLIB (в тестах — поддельный).
    pub lrclib_url: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:4534".into(),
            data_dir: PathBuf::from("data"),
            music_dir: PathBuf::from("/music"),
            password_key_file: None,
            log: "info".into(),
            scan_interval_minutes: 15,
            navidrome_db: None,
            transcode_cache_mb: 1024,
            artist_info: true,
            deezer_url: "https://api.deezer.com".into(),
            audiomuse_url: None,
            audiomuse_token_file: None,
            site_dir: None,
            watch: true,
            backups: 7,
            trusted_proxies: 1,
            online_lyrics: true,
            lrclib_url: "https://lrclib.net".into(),
        }
    }
}

impl Config {
    /// Собирает настройки: файл (если задан) и окружение поверх него.
    /// `env` — откуда брать переменные; в программе это `std::env::var`, в тестах — словарь.
    pub fn load(file: Option<&Path>, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let mut config = match file {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("не читается файл настроек {}", path.display()))?;
                toml::from_str::<Config>(&text)
                    .with_context(|| format!("ошибка в файле настроек {}", path.display()))?
            }
            None => Config::default(),
        };

        let var = |name: &str| env(&format!("{ENV_PREFIX}{name}")).filter(|v| !v.is_empty());
        if let Some(v) = var("LISTEN") {
            config.listen = v;
        }
        if let Some(v) = var("DATA_DIR") {
            config.data_dir = v.into();
        }
        if let Some(v) = var("MUSIC_DIR") {
            config.music_dir = v.into();
        }
        if let Some(v) = var("PASSWORD_KEY_FILE") {
            config.password_key_file = Some(v.into());
        }
        if let Some(v) = var("LOG") {
            config.log = v;
        }
        if let Some(v) = var("SCAN_INTERVAL_MINUTES") {
            config.scan_interval_minutes = v
                .trim()
                .parse()
                .with_context(|| format!("PODKASSETNIK_SCAN_INTERVAL_MINUTES не число: {v}"))?;
        }
        if let Some(v) = var("NAVIDROME_DB") {
            config.navidrome_db = Some(v.into());
        }
        if let Some(v) = var("TRANSCODE_CACHE_MB") {
            config.transcode_cache_mb = v
                .trim()
                .parse()
                .with_context(|| format!("PODKASSETNIK_TRANSCODE_CACHE_MB не число: {v}"))?;
        }
        if let Some(v) = var("ARTIST_INFO") {
            config.artist_info = flag("ARTIST_INFO", &v)?;
        }
        if let Some(v) = var("WATCH") {
            config.watch = flag("WATCH", &v)?;
        }
        if let Some(v) = var("DEEZER_URL") {
            config.deezer_url = v;
        }
        if let Some(v) = var("AUDIOMUSE_URL") {
            config.audiomuse_url = Some(v);
        }
        if let Some(v) = var("AUDIOMUSE_TOKEN_FILE") {
            config.audiomuse_token_file = Some(v.into());
        }
        if let Some(v) = var("SITE_DIR") {
            config.site_dir = Some(v.into());
        }
        if let Some(v) = var("BACKUPS") {
            config.backups = v
                .trim()
                .parse()
                .with_context(|| format!("PODKASSETNIK_BACKUPS не число: {v}"))?;
        }

        if let Some(v) = var("ONLINE_LYRICS") {
            config.online_lyrics = flag("ONLINE_LYRICS", &v)?;
        }
        if let Some(v) = var("LRCLIB_URL") {
            config.lrclib_url = v;
        }
        if let Some(v) = var("TRUSTED_PROXIES") {
            config.trusted_proxies = v
                .trim()
                .parse()
                .with_context(|| format!("PODKASSETNIK_TRUSTED_PROXIES не число: {v}"))?;
        }

        if config.listen.trim().is_empty() {
            bail!("не задан адрес listen");
        }
        Ok(config)
    }

    /// Настройки этого процесса: файл из `--config` или `PODKASSETNIK_CONFIG`, затем окружение.
    pub fn from_process(file: Option<&Path>) -> Result<Self> {
        let from_env = std::env::var_os(ENV_CONFIG).map(PathBuf::from);
        let file = file.map(Path::to_path_buf).or(from_env);
        Self::load(file.as_deref(), |name| std::env::var(name).ok())
    }

    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("podkassetnik.db")
    }

    /// Папка суточных копий базы.
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn key_file(&self) -> PathBuf {
        self.password_key_file
            .clone()
            .unwrap_or_else(|| self.data_dir.join("password.key"))
    }

    /// Адрес, по которому до сервера достучится команда на той же машине.
    pub fn local_url(&self) -> String {
        let listen = self.listen.trim();
        let port = listen.rsplit_once(':').map(|(_, p)| p).unwrap_or("4534");
        let host = listen.rsplit_once(':').map(|(h, _)| h).unwrap_or("");
        let host = match host {
            "" | "0.0.0.0" | "[::]" | "::" => "127.0.0.1",
            other => other,
        };
        format!("http://{host}:{port}")
    }
}

/// Да или нет из переменной окружения.
fn flag(name: &str, value: &str) -> Result<bool> {
    Ok(match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => bail!("{ENV_PREFIX}{name} — true или false, а не {value}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn defaults_without_file_and_env() {
        let config = Config::load(None, env(&[])).unwrap();
        assert_eq!(config.listen, "0.0.0.0:4534");
        assert_eq!(config.data_dir, PathBuf::from("data"));
        assert_eq!(
            config.key_file(),
            PathBuf::from("data").join("password.key")
        );
        assert_eq!(config.local_url(), "http://127.0.0.1:4534");
    }

    #[test]
    fn env_overrides_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "listen = \"127.0.0.1:5000\"\ndata_dir = \"/srv/x\"\n",
        )
        .unwrap();

        let config = Config::load(Some(&file), env(&[])).unwrap();
        assert_eq!(config.listen, "127.0.0.1:5000");
        assert_eq!(config.data_dir, PathBuf::from("/srv/x"));

        let config = Config::load(
            Some(&file),
            env(&[("PODKASSETNIK_LISTEN", "127.0.0.1:6000")]),
        )
        .unwrap();
        assert_eq!(config.listen, "127.0.0.1:6000");
        assert_eq!(config.data_dir, PathBuf::from("/srv/x"));
    }

    #[test]
    fn scan_settings() {
        let config = Config::load(None, env(&[])).unwrap();
        assert_eq!(config.scan_interval_minutes, 15);
        assert_eq!(config.navidrome_db, None);
        let config = Config::load(
            None,
            env(&[
                ("PODKASSETNIK_SCAN_INTERVAL_MINUTES", "60"),
                ("PODKASSETNIK_NAVIDROME_DB", "/navidrome/navidrome.db"),
            ]),
        )
        .unwrap();
        assert_eq!(config.scan_interval_minutes, 60);
        assert_eq!(
            config.navidrome_db,
            Some(PathBuf::from("/navidrome/navidrome.db"))
        );
        assert!(Config::load(None, env(&[("PODKASSETNIK_SCAN_INTERVAL_MINUTES", "час")])).is_err());
    }

    #[test]
    fn transcode_cache_setting() {
        assert_eq!(
            Config::load(None, env(&[])).unwrap().transcode_cache_mb,
            1024
        );
        let config =
            Config::load(None, env(&[("PODKASSETNIK_TRANSCODE_CACHE_MB", "200")])).unwrap();
        assert_eq!(config.transcode_cache_mb, 200);
        assert!(Config::load(None, env(&[("PODKASSETNIK_TRANSCODE_CACHE_MB", "много")])).is_err());
    }

    #[test]
    fn artist_and_audiomuse_settings() {
        let config = Config::load(None, env(&[])).unwrap();
        assert!(config.artist_info);
        assert_eq!(config.deezer_url, "https://api.deezer.com");
        assert_eq!(config.audiomuse_url, None);
        let config = Config::load(
            None,
            env(&[
                ("PODKASSETNIK_ARTIST_INFO", "false"),
                ("PODKASSETNIK_AUDIOMUSE_URL", "http://audiomuse:8000"),
                ("PODKASSETNIK_AUDIOMUSE_TOKEN_FILE", "/data/audiomuse.token"),
            ]),
        )
        .unwrap();
        assert!(!config.artist_info);
        assert_eq!(
            config.audiomuse_url.as_deref(),
            Some("http://audiomuse:8000")
        );
        assert_eq!(
            config.audiomuse_token_file,
            Some(PathBuf::from("/data/audiomuse.token"))
        );
        assert!(Config::load(None, env(&[("PODKASSETNIK_ARTIST_INFO", "может")])).is_err());
        assert_eq!(config.site_dir, None);
        let config = Config::load(None, env(&[("PODKASSETNIK_SITE_DIR", "/site")])).unwrap();
        assert_eq!(config.site_dir, Some(PathBuf::from("/site")));
        assert!(config.watch);
        let config = Config::load(None, env(&[("PODKASSETNIK_WATCH", "off")])).unwrap();
        assert!(!config.watch);
        assert!(Config::load(None, env(&[("PODKASSETNIK_WATCH", "иногда")])).is_err());
    }

    #[test]
    fn unknown_setting_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "lisen = \"127.0.0.1:5000\"\n").unwrap();
        let error = format!("{:#}", Config::load(Some(&file), env(&[])).unwrap_err());
        assert!(error.contains("lisen"), "{error}");
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(Config::load(Some(Path::new("/no/such/config.toml")), env(&[])).is_err());
    }
}
