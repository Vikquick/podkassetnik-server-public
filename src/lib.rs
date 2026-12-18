//! Музыкальный сервер для «Подкассетника». Этап 1 — каркас: настройки, база,
//! пользователи, вход Subsonic и `ping`.

pub mod access_log;
pub mod app;
pub mod artists;
pub mod audiomuse;
pub mod backup;
pub mod cli;
pub mod client;
pub mod compare;
pub mod config;
pub mod covers;
pub mod db;
pub mod library;
pub mod lrclib;
pub mod lyrics;
pub mod migrate;
pub mod secret;
pub mod sharing;
pub mod site;
pub mod subsonic;
pub mod throttle;
pub mod transcode;
pub mod users;
pub mod watch;

pub use app::App;
pub use config::Config;
