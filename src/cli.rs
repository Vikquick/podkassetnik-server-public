//! Команды: сервер, пользователи, библиотека, перенос из Navidrome, сравнение с ним,
//! проверка живости, проверка входа и вызов метода.

use std::future::IntoFuture;
use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::library::{self, Library};
use crate::secret::{IfMissing, PasswordKey};
use crate::{App, client, db::Db, subsonic, users};

#[derive(Debug, Parser)]
#[command(
    name = "podkassetnik-server",
    version,
    about = "Музыкальный сервер для «Подкассетника»"
)]
pub struct Cli {
    /// Файл настроек TOML (иначе — переменная PODKASSETNIK_CONFIG, иначе без файла).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Запустить сервер (то же, что без команды).
    Serve,
    /// Пользователи.
    #[command(subcommand)]
    User(UserCommand),
    /// Библиотека музыки.
    #[command(subcommand)]
    Library(LibraryCommand),
    /// Перенос накопленного из Navidrome.
    #[command(subcommand)]
    Navidrome(NavidromeCommand),
    /// Снять копию базы сейчас (в папку backups данных; копия за сегодня заменяется).
    Backup,
    /// Проверить, что сервер жив: код выхода 0, если ответил.
    Healthcheck {
        /// Адрес сервера; по умолчанию — из настроек.
        #[arg(long)]
        url: Option<String>,
    },
    /// Проверить вход: спросить пароль и сделать настоящий вызов ping.
    Ping {
        #[arg(long)]
        user: String,
        #[arg(long)]
        url: Option<String>,
        /// Взять пароль одной строкой из стандартного ввода.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Сравнить ответы Navidrome и этого сервера от имени одного пользователя.
    Compare {
        /// Имя пользователя (одно на обоих серверах).
        #[arg(long)]
        user: String,
        /// Адрес Navidrome.
        #[arg(long, default_value = "http://navidrome:4533")]
        navidrome_url: String,
        /// Адрес этого сервера; по умолчанию — из настроек.
        #[arg(long)]
        url: Option<String>,
        /// Взять пароли из стандартного ввода: первая строка — Navidrome, вторая — этот сервер
        /// (пустая или отсутствующая — тот же).
        #[arg(long)]
        password_stdin: bool,
    },
    /// Вызвать метод API без входа и напечатать ответ: проверка изнутри контейнера.
    Call {
        /// Метод Subsonic, например getAlbumList2.
        method: String,
        /// Параметры вида имя=значение; повтор имени — список.
        params: Vec<String>,
        /// Заголовок Range, например bytes=0-524287 (для stream).
        #[arg(long)]
        range: Option<String>,
        /// От имени этого пользователя (для личного: отметки, плейлисты).
        #[arg(long)]
        user: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum LibraryCommand {
    /// Просканировать папку музыки сейчас.
    Scan,
    /// Показать расхождения библиотеки с диском и с Navidrome.
    Compare,
}

#[derive(Debug, Subcommand)]
pub enum NavidromeCommand {
    /// Перенести отметки, оценки, прослушивания и обычные плейлисты пользователям с тем же именем.
    Import {
        /// Только показать, что будет перенесено, ничего не записывая.
        #[arg(long)]
        dry_run: bool,
        /// Перенести только этого пользователя; накопленное на сервере у остальных не трогать.
        #[arg(long)]
        user: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// Создать пользователя; пароль вводится дважды без отображения.
    Add {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Задать пользователю новый пароль.
    Passwd {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Удалить пользователя вместе с его отметками, плейлистами и ссылками «Поделиться».
    Remove {
        name: String,
        /// Не спрашивать подтверждения.
        #[arg(long)]
        yes: bool,
    },
    /// Показать имена пользователей.
    List,
}

pub fn run(cli: Cli) -> Result<ExitCode> {
    let config = Config::from_process(cli.config.as_deref())?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            init_logging(&config.log);
            serve(config)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::User(command) => {
            init_logging("warn");
            user(&config, command)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Library(command) => {
            init_logging("warn");
            std::fs::create_dir_all(&config.data_dir)?;
            let db = Db::open(&config.database_file())?;
            let library = Library::new(
                &config.music_dir,
                config.navidrome_db.as_deref(),
                &config.data_dir,
            );
            match command {
                LibraryCommand::Scan => println!("{}", library::scan(&db, &library)?),
                LibraryCommand::Compare => print!("{}", library::compare::compare(&db, &library)?),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Navidrome(NavidromeCommand::Import { dry_run, user }) => {
            init_logging("warn");
            let navidrome = config
                .navidrome_db
                .as_deref()
                .context("не задан путь к базе Navidrome (navidrome_db)")?;
            std::fs::create_dir_all(&config.data_dir)?;
            let db = Db::open(&config.database_file())?;
            let report = crate::migrate::import(
                &db,
                navidrome,
                &config.data_dir.join("tmp"),
                dry_run,
                user.as_deref(),
            )?;
            print!("{report}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Backup => {
            init_logging("warn");
            let db = Db::open(&config.database_file())?;
            let keep = (config.backups as usize).max(1);
            let (path, _) = crate::backup::run(&db, &config.backup_dir(), keep, true)?;
            println!("копия базы: {}", path.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Healthcheck { url } => {
            let url = format!("{}/health", url.unwrap_or_else(|| config.local_url()));
            match client::get(&url) {
                Ok(reply) if reply.status == 200 => Ok(ExitCode::SUCCESS),
                Ok(reply) => {
                    eprintln!("сервер ответил кодом {}", reply.status);
                    Ok(ExitCode::FAILURE)
                }
                Err(error) => {
                    eprintln!("{error:#}");
                    Ok(ExitCode::FAILURE)
                }
            }
        }
        Command::Ping {
            user,
            url,
            password_stdin,
        } => {
            let password = read_password(password_stdin, false)?;
            ping(&url.unwrap_or_else(|| config.local_url()), &user, &password)
        }
        Command::Compare {
            user,
            navidrome_url,
            url,
            password_stdin,
        } => {
            init_logging("warn");
            let (navidrome_password, own_password) = compare_passwords(password_stdin)?;
            let navidrome = crate::compare::Side {
                base: navidrome_url,
                user: user.clone(),
                password: navidrome_password,
            };
            let ours = crate::compare::Side {
                base: url.unwrap_or_else(|| config.local_url()),
                user,
                password: own_password,
            };
            print!("{}", crate::compare::compare(&navidrome, &ours, true)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Call {
            method,
            params,
            range,
            user,
        } => {
            init_logging("warn");
            call(config, &method, &params, range.as_deref(), user.as_deref())
        }
    }
}

/// Метод API в обход входа: администратору контейнера пароль не нужен, он и так видит базу.
fn call(
    config: Config,
    method: &str,
    params: &[String],
    range: Option<&str>,
    user: Option<&str>,
) -> Result<ExitCode> {
    let mut pairs = Vec::new();
    for param in params {
        let Some((name, value)) = param.split_once('=') else {
            bail!("параметр «{param}» не вида имя=значение");
        };
        pairs.push((name.to_owned(), value.to_owned()));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let app = App::open(&config)?;
        let user = match user {
            Some(name) => {
                let name = name.to_owned();
                let found = app.db.run(move |c| users::find(c, &name)).await?;
                Some(found.context("такого пользователя нет")?)
            }
            None => None,
        };
        let method = method.strip_suffix(".view").unwrap_or(method);
        let mut headers = axum::http::HeaderMap::new();
        if let Some(range) = range {
            headers.insert(axum::http::header::RANGE, range.parse()?);
        }
        let response = subsonic::dispatch(
            &app,
            user.as_ref(),
            method,
            subsonic::Params::from_pairs(pairs),
            &headers,
        )
        .await;
        let status = response.status();
        let kind = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let content_range = response
            .headers()
            .get(axum::http::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(|v| format!(", {v}"))
            .unwrap_or_default();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        if kind.starts_with("application/json") {
            println!("{}", String::from_utf8_lossy(&body));
            let failed = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["subsonic-response"]["status"].as_str().map(|s| s != "ok"))
                .unwrap_or(true);
            Ok(if status.is_success() && !failed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        } else {
            use md5::{Digest, Md5};
            println!(
                "HTTP {}, {}, {} байт{content_range}, md5 {}",
                status.as_u16(),
                kind,
                body.len(),
                hex::encode(Md5::digest(&body))
            );
            Ok(if status.is_success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    })
}

fn init_logging(filter: &str) {
    // lofty предупреждает о каждом FLAC с лишним тегом ID3v2 — на полной библиотеке это сотни строк.
    let filter = if filter.contains("lofty") {
        filter.to_owned()
    } else {
        format!("{filter},lofty=error")
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&filter)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Цвета — только в терминале: в журнале контейнера они превращаются в мусор.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .try_init();
}

/// Сколько после сигнала остановки ждать, пока договорят открытые соединения (слушатели,
/// долгие загрузки). Docker ждёт 10 секунд и затем убивает процесс.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// Сколько затем ждать фоновые работы (сканирование, сжатие): база переживёт обрыв.
const SHUTDOWN_TASKS: std::time::Duration = std::time::Duration::from_secs(2);

fn serve(config: Config) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async move {
        let app = App::open(&config)?;
        if !config.music_dir.is_dir() {
            tracing::warn!(path = %config.music_dir.display(), "папки музыки нет");
        }
        let listener = tokio::net::TcpListener::bind(&config.listen)
            .await
            .with_context(|| format!("не занять адрес {}", config.listen))?;
        tracing::info!(
            address = %listener.local_addr()?,
            version = env!("CARGO_PKG_VERSION"),
            "сервер слушает"
        );
        let interval = match config.scan_interval_minutes {
            0 => None,
            minutes => Some(std::time::Duration::from_secs(minutes * 60)),
        };
        app.spawn_scanner(interval, config.watch);
        if config.backups > 0 {
            crate::backup::spawn(app.db.clone(), config.backup_dir(), config.backups as usize);
        }
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = axum::serve(listener, app.router())
            .with_graceful_shutdown(async move {
                shutdown_signal().await;
                tracing::info!("остановка: жду открытые соединения");
                let _ = stop.send(true);
            })
            .into_future();
        let deadline = async move {
            let mut stopping = stopping;
            let _ = stopping.wait_for(|s| *s).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        tokio::select! {
            result = server => result?,
            _ = deadline => tracing::warn!(
                seconds = SHUTDOWN_GRACE.as_secs(),
                "соединения не закрылись вовремя — останавливаюсь без них"
            ),
        }
        tracing::info!("сервер остановлен");
        Ok(())
    });
    runtime.shutdown_timeout(SHUTDOWN_TASKS);
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn user(config: &Config, command: UserCommand) -> Result<()> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("не создаётся папка данных {}", config.data_dir.display()))?;
    let db = Db::open(&config.database_file())?;
    let has_users = db.with(|c| users::count(c))? > 0;
    let key = || {
        PasswordKey::load(
            &config.key_file(),
            if has_users {
                IfMissing::Refuse
            } else {
                IfMissing::Create
            },
        )
    };
    match command {
        UserCommand::Add {
            name,
            password_stdin,
        } => {
            let name = users::validate_name(&name)?.to_owned();
            if db.with(|c| users::find(c, &name))?.is_some() {
                return Err(users::UserError::Exists(name).into());
            }
            let password = read_password(password_stdin, true)?;
            let key = key()?;
            db.with(|c| users::create(c, &key, &name, &password))?;
            println!("Пользователь «{name}» создан");
        }
        UserCommand::Passwd {
            name,
            password_stdin,
        } => {
            let Some(found) = db.with(|c| users::find(c, &name))? else {
                return Err(users::UserError::NotFound(name.trim().to_owned()).into());
            };
            let password = read_password(password_stdin, true)?;
            let key = key()?;
            db.with(|c| users::set_password(c, &key, &found.name, &password))?;
            println!("Пароль пользователя «{}» изменён", found.name);
        }
        UserCommand::Remove { name, yes } => {
            let Some(found) = db.with(|c| users::find(c, &name))? else {
                return Err(users::UserError::NotFound(name.trim().to_owned()).into());
            };
            if !yes {
                eprint!(
                    "Удалить «{0}» вместе с отметками, плейлистами и ссылками? Назад не вернуть. Наберите имя ещё раз: ",
                    found.name
                );
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                if line.trim() != found.name {
                    anyhow::bail!("имя не совпало, «{}» не удалён", found.name);
                }
            }
            let removed = db.with(|c| users::remove(c, &found.name))?;
            println!(
                "Пользователь «{}» удалён: отметок и оценок {}, плейлистов {}, ссылок «Поделиться» {}",
                removed.name, removed.notes, removed.playlists, removed.shares
            );
        }
        UserCommand::List => {
            for name in db.with(|c| users::list(c))? {
                println!("{name}");
            }
        }
    }
    Ok(())
}

/// Пароль с клавиатуры без отображения (дважды, если `confirm`) или строкой из stdin.
fn read_password(from_stdin: bool, confirm: bool) -> Result<String> {
    let password = if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        let first = rpassword::prompt_password("Пароль: ").context("пароль не прочитан")?;
        if confirm {
            let second = rpassword::prompt_password("Ещё раз: ").context("пароль не прочитан")?;
            if first != second {
                bail!("пароли не совпали, ничего не изменено");
            }
        }
        first
    };
    if password.is_empty() {
        bail!("пароль не может быть пустым");
    }
    Ok(password)
}

/// Пароли для сравнения: Navidrome и этот сервер; пустой второй — тот же, что первый.
fn compare_passwords(from_stdin: bool) -> Result<(String, String)> {
    let (first, second) = if from_stdin {
        let mut lines = std::io::stdin().lock().lines();
        let first = lines.next().transpose()?.unwrap_or_default();
        let second = lines.next().transpose()?.unwrap_or_default();
        (first, second)
    } else {
        let first =
            rpassword::prompt_password("Пароль в Navidrome: ").context("пароль не прочитан")?;
        let second = rpassword::prompt_password("Пароль на этом сервере (Enter — тот же): ")
            .context("пароль не прочитан")?;
        (first, second)
    };
    let first = first.trim_end_matches(['\r', '\n']).to_owned();
    let second = second.trim_end_matches(['\r', '\n']).to_owned();
    if first.is_empty() {
        bail!("пароль не может быть пустым");
    }
    let second = if second.is_empty() {
        first.clone()
    } else {
        second
    };
    Ok((first, second))
}

fn ping(base: &str, user: &str, password: &str) -> Result<ExitCode> {
    let mut salt = [0u8; 8];
    getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("нет случайных чисел: {e}"))?;
    let salt = hex::encode(salt);
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("u", user)
        .append_pair("t", &subsonic::token(password, &salt))
        .append_pair("s", &salt)
        .append_pair("v", subsonic::API_VERSION)
        .append_pair("c", "podkassetnik-server-cli")
        .append_pair("f", "json")
        .finish();
    let reply = client::get(&format!(
        "{}/rest/ping.view?{query}",
        base.trim_end_matches('/')
    ))?;
    if reply.status != 200 {
        println!("Сервер ответил кодом {}", reply.status);
        return Ok(ExitCode::FAILURE);
    }
    let body: serde_json::Value = serde_json::from_str(&reply.body).context("ответ не JSON")?;
    let response = &body["subsonic-response"];
    if response["status"] == "ok" {
        println!("Вход принят");
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "Вход не принят: код {}, {}",
            response["error"]["code"],
            response["error"]["message"].as_str().unwrap_or("")
        );
        Ok(ExitCode::FAILURE)
    }
}
