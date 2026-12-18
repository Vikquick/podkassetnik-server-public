//! Состояние сервера: база и ключ паролей, и сборка HTTP-приложения.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::routing::{any, get};
use tokio::sync::Notify;

use crate::artists::Artists;
use crate::audiomuse::AudioMuse;
use crate::config::Config;
use crate::covers::Covers;
use crate::db::Db;
use crate::library::{self, Library};
use crate::lrclib::Lrclib;
use crate::secret::{IfMissing, PasswordKey};
use crate::site::Site;
use crate::throttle::Throttle;
use crate::transcode::Transcoder;
use crate::{access_log, sharing, site, subsonic, users};

#[derive(Clone)]
pub struct App {
    pub db: Db,
    pub key: Arc<PasswordKey>,
    pub library: Library,
    pub covers: Covers,
    pub transcoder: Transcoder,
    pub artists: Artists,
    pub audiomuse: Option<Arc<AudioMuse>>,
    /// Сайт, который сервер отдаёт сам; `None` — сайт стоит отдельно со своим nginx.
    pub site: Option<Arc<Site>>,
    /// Предел подбора паролей.
    pub throttle: Arc<Throttle>,
    /// Тексты песен из LRCLIB.
    pub lrclib: Arc<Lrclib>,
}

impl App {
    /// Открывает папку данных: база с миграциями и ключ паролей.
    /// Новый ключ создаётся, только если в базе ещё нет ни одного пользователя.
    pub fn open(config: &Config) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("не создаётся папка данных {}", config.data_dir.display()))?;
        let db = Db::open(&config.database_file())?;
        let has_users = db.with(|c| users::count(c))? > 0;
        let if_missing = if has_users {
            IfMissing::Refuse
        } else {
            IfMissing::Create
        };
        let key = PasswordKey::load(&config.key_file(), if_missing)?;
        let library = Library::new(
            &config.music_dir,
            config.navidrome_db.as_deref(),
            &config.data_dir,
        );
        let audiomuse = AudioMuse::from_settings(
            config.audiomuse_url.as_deref(),
            config.audiomuse_token_file.as_deref(),
        )?
        .map(Arc::new);
        if let Some(audiomuse) = &audiomuse {
            tracing::info!(?audiomuse, "AudioMuse подключён");
        }
        let artists = Artists::new(
            db.clone(),
            &config.data_dir,
            &config.deezer_url,
            config.artist_info,
        );
        let site = config
            .site_dir
            .as_deref()
            .map(Site::open)
            .transpose()?
            .map(Arc::new);
        Ok(Self {
            artists,
            site,
            audiomuse,
            db,
            key: Arc::new(key),
            library,
            covers: Covers::default(),
            throttle: Arc::new(Throttle::new(config.trusted_proxies)),
            lrclib: Arc::new(Lrclib::new(
                config.online_lyrics.then_some(config.lrclib_url.as_str()),
            )),
            transcoder: Transcoder::new(
                config.data_dir.join("transcode"),
                config.transcode_cache_mb.saturating_mul(1024 * 1024),
            ),
        })
    }

    /// Фоновое сканирование: сразу, затем через каждый `interval` и, если `watch`, после
    /// каждого изменения в папке музыки. Без расписания и слежения — один раз.
    pub fn spawn_scanner(
        &self,
        interval: Option<Duration>,
        watch: bool,
    ) -> tokio::task::JoinHandle<()> {
        let app = self.clone();
        let changed = Arc::new(Notify::new());
        if watch {
            crate::watch::spawn(&self.library.music_dir, changed.clone());
        }
        tokio::spawn(async move {
            loop {
                let job = app.clone();
                let result =
                    tokio::task::spawn_blocking(move || library::scan(&job.db, &job.library)).await;
                match result {
                    Ok(Ok(report)) => {
                        tracing::info!(%report, "библиотека просканирована");
                        match app.artists.request_missing() {
                            Ok(0) => {}
                            Ok(queued) => {
                                tracing::info!(queued, "сведения об исполнителях: в очереди")
                            }
                            Err(error) => {
                                tracing::warn!(error = %format!("{error:#}"), "очередь исполнителей")
                            }
                        }
                        match app.artists.request_missing_albums() {
                            Ok(0) => {}
                            Ok(queued) => {
                                tracing::info!(queued, "обложки альбомов с Deezer: в очереди")
                            }
                            Err(error) => {
                                tracing::warn!(error = %format!("{error:#}"), "очередь обложек")
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(error = %format!("{error:#}"), "сканирование не удалось")
                    }
                    Err(error) => tracing::error!(%error, "сканирование упало"),
                }
                match (interval, watch) {
                    (Some(interval), _) => tokio::select! {
                        _ = tokio::time::sleep(interval) => {}
                        _ = changed.notified() => {
                            tracing::info!("в папке музыки изменения — сканирую")
                        }
                    },
                    (None, true) => {
                        changed.notified().await;
                        tracing::info!("в папке музыки изменения — сканирую");
                    }
                    (None, false) => break,
                }
            }
        })
    }

    pub fn router(self) -> Router {
        let router = Router::new()
            .route("/rest/{method}", any(subsonic::handle))
            .route("/health", get(|| async { "ok" }))
            .route("/share/{id}", get(sharing::share_page))
            .route("/share/{id}/feed", get(sharing::share_feed))
            .route("/share/s/{token}", get(sharing::share_stream))
            .route("/share/s/{token}/{name}", get(sharing::share_stream))
            .route("/share/img/{token}", get(sharing::share_image));
        let router = match self.site.clone() {
            Some(site) => {
                router.fallback(move |request: Request| async move { site.serve(request).await })
            }
            None => router.fallback(|| async { StatusCode::NOT_FOUND }),
        };
        router
            .layer(axum::middleware::from_fn(access_log::record))
            .layer(site::compression())
            .with_state(self)
    }
}
