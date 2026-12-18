//! Команды настоящего исполняемого файла: пользователи, сервер, healthcheck, ping.

mod support;

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_podkassetnik-server");

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .env_clear()
            .env("PODKASSETNIK_DATA_DIR", self.data())
            .env("PODKASSETNIK_MUSIC_DIR", self.dir.path().join("music"));
        command
    }

    /// Запуск с паролем в стандартном вводе.
    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Команда может отказать, не читая пароля (пользователь уже есть), и закрыться раньше,
        // чем мы допишем: «сломанная труба» здесь не ошибка теста.
        match child.stdin.take().unwrap().write_all(stdin.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(e) => panic!("не записать во ввод команды: {e}"),
        }
        child.wait_with_output().unwrap()
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Сервер в отдельном процессе; останавливается при выходе из теста.
struct Running {
    child: Child,
    url: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(env: &Env, music: Option<&Path>) -> Running {
    let port = free_port();
    let mut command = env.command();
    command.env("PODKASSETNIK_LISTEN", format!("127.0.0.1:{port}"));
    if let Some(music) = music {
        command.env("PODKASSETNIK_MUSIC_DIR", music);
    }
    let child = command
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let running = Running {
        child,
        url: format!("http://127.0.0.1:{port}"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if healthcheck(env, &running.url).status.success() {
            return running;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("сервер не поднялся");
}

fn healthcheck(env: &Env, url: &str) -> Output {
    env.command()
        .args(["healthcheck", "--url", url])
        .output()
        .unwrap()
}

#[test]
fn add_list_and_reject_duplicate() {
    let env = Env::new();
    let out = env.run(&["user", "add", "vik", "--password-stdin"], "пароль-1\n");
    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains("пароль-1"));

    let out = env.run(
        &["user", "add", "audiomuse", "--password-stdin"],
        "пароль-2\n",
    );
    assert!(out.status.success(), "{}", text(&out));

    let out = env.run(&["user", "list"], "");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "audiomuse\nvik\n");

    let out = env.run(&["user", "add", "Vik", "--password-stdin"], "другой\n");
    assert!(!out.status.success());
    assert!(text(&out).contains("уже есть"), "{}", text(&out));
}

#[test]
fn empty_password_is_refused() {
    let env = Env::new();
    let out = env.run(&["user", "add", "vik", "--password-stdin"], "\n");
    assert!(!out.status.success());
    let out = env.run(&["user", "list"], "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn remove_asks_for_the_name_and_keeps_the_last_user() {
    let env = Env::new();
    for (name, password) in [("vik", "п1\n"), ("test", "п2\n")] {
        let out = env.run(&["user", "add", name, "--password-stdin"], password);
        assert!(out.status.success(), "{}", text(&out));
    }
    let out = env.run(&["user", "remove", "test"], "другое\n");
    assert!(!out.status.success());
    assert!(text(&out).contains("не удалён"), "{}", text(&out));

    let out = env.run(&["user", "remove", "TEST"], "test\n");
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("«test» удалён"), "{}", text(&out));
    let out = env.run(&["user", "list"], "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "vik\n");

    let out = env.run(&["user", "remove", "vik", "--yes"], "");
    assert!(!out.status.success());
    assert!(text(&out).contains("последний"), "{}", text(&out));
}

#[test]
fn passwd_for_missing_user_fails() {
    let env = Env::new();
    let out = env.run(&["user", "passwd", "nobody", "--password-stdin"], "x\n");
    assert!(!out.status.success());
    assert!(text(&out).contains("нет"), "{}", text(&out));
}

#[test]
fn server_ping_and_password_change() {
    let env = Env::new();
    assert!(
        env.run(&["user", "add", "vik", "--password-stdin"], "старый\n")
            .status
            .success()
    );
    let server = start(&env, None);

    let ok = env.run(
        &[
            "ping",
            "--user",
            "vik",
            "--url",
            &server.url,
            "--password-stdin",
        ],
        "старый\n",
    );
    assert!(ok.status.success(), "{}", text(&ok));
    assert!(text(&ok).contains("Вход принят"));

    let bad = env.run(
        &[
            "ping",
            "--user",
            "vik",
            "--url",
            &server.url,
            "--password-stdin",
        ],
        "чужой\n",
    );
    assert!(!bad.status.success());
    assert!(text(&bad).contains("код 40"), "{}", text(&bad));

    // Смена пароля, пока сервер работает.
    let out = env.run(&["user", "passwd", "vik", "--password-stdin"], "новый\n");
    assert!(out.status.success(), "{}", text(&out));
    let old = env.run(
        &[
            "ping",
            "--user",
            "vik",
            "--url",
            &server.url,
            "--password-stdin",
        ],
        "старый\n",
    );
    assert!(text(&old).contains("код 40"), "{}", text(&old));
    let new = env.run(
        &[
            "ping",
            "--user",
            "vik",
            "--url",
            &server.url,
            "--password-stdin",
        ],
        "новый\n",
    );
    assert!(new.status.success(), "{}", text(&new));
}

#[test]
fn healthcheck_fails_when_nobody_listens() {
    let env = Env::new();
    let out = healthcheck(&env, &format!("http://127.0.0.1:{}", free_port()));
    assert!(!out.status.success());
}

#[test]
fn first_start_creates_key_and_database() {
    let env = Env::new();
    let _server = start(&env, None);
    assert!(env.data().join("password.key").is_file());
    assert!(env.data().join("podkassetnik.db").is_file());
}

#[test]
fn lost_key_stops_the_server_and_no_new_key_appears() {
    let env = Env::new();
    assert!(
        env.run(&["user", "add", "vik", "--password-stdin"], "x\n")
            .status
            .success()
    );
    std::fs::remove_file(env.data().join("password.key")).unwrap();

    let out = env
        .command()
        .args(["serve"])
        .env("PODKASSETNIK_LISTEN", format!("127.0.0.1:{}", free_port()))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(text(&out).contains("пропал файл ключа"), "{}", text(&out));
    assert!(!env.data().join("password.key").exists());
}

#[test]
fn unknown_setting_in_config_file_stops_start() {
    let env = Env::new();
    let file = env.dir.path().join("config.toml");
    std::fs::write(&file, "lisen = \"127.0.0.1:1\"\n").unwrap();
    let out = env
        .command()
        .args(["--config"])
        .arg(&file)
        .arg("serve")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(text(&out).contains("lisen"), "{}", text(&out));
}

#[cfg(unix)]
#[test]
fn read_only_music_dir_is_fine() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let music = env.dir.path().join("music-ro");
    std::fs::create_dir(&music).unwrap();
    std::fs::write(music.join("song.flac"), b"not really").unwrap();
    std::fs::set_permissions(&music, std::fs::Permissions::from_mode(0o555)).unwrap();

    let server = start(&env, Some(&music));
    assert!(healthcheck(&env, &server.url).status.success());
    drop(server);

    let names: Vec<_> = std::fs::read_dir(&music)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["song.flac"]);
    std::fs::set_permissions(&music, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn library_scan_and_compare_from_command_line() {
    let env = Env::new();
    let music = env.dir.path().join("music");
    support::put(
        &music,
        "GUF/01.flac",
        &support::track("Раз", "GUF", "Город дорог", "GUF", 1),
    );
    support::put(
        &music,
        "GUF/02.flac",
        &support::track("Два", "GUF", "Город дорог", "GUF", 2),
    );

    let output = env.run(&["library", "scan"], "");
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("файлов 2, новых 2"),
        "{}",
        text(&output)
    );

    let output = env.run(&["library", "scan"], "");
    assert!(
        text(&output).contains("файлов 2, новых 0, изменённых 0"),
        "{}",
        text(&output)
    );

    let output = env.run(&["library", "compare"], "");
    assert!(output.status.success(), "{}", text(&output));

    std::fs::remove_dir_all(&music).unwrap();
    let output = env.run(&["library", "scan"], "");
    assert!(
        !output.status.success(),
        "без папки музыки — ошибка, а не пустая библиотека"
    );
}

#[test]
fn call_runs_a_method_without_login() {
    let env = Env::new();
    let music = env.dir.path().join("music");
    support::put(
        &music,
        "GUF/01.flac",
        &support::track("Раз", "GUF", "Город дорог", "GUF", 1),
    );
    assert!(env.run(&["library", "scan"], "").status.success());

    let output = env.run(&["call", "getAlbumList2", "type=newest", "size=5"], "");
    assert!(output.status.success(), "{}", text(&output));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value["subsonic-response"]["albumList2"]["album"][0]["name"],
        "Город дорог"
    );

    let output = env.run(&["call", "getAlbum.view"], "");
    assert!(
        !output.status.success(),
        "ошибка Subsonic — ненулевой код выхода"
    );
    assert!(text(&output).contains("\"code\":10"), "{}", text(&output));

    let output = env.run(&["call", "getCoverArt", "id=nope"], "");
    assert!(!output.status.success());
    assert!(text(&output).contains("HTTP 404"), "{}", text(&output));

    let output = env.run(&["call", "ping", "bad"], "");
    assert!(!output.status.success(), "параметр не вида имя=значение");
}

#[test]
fn call_stream_with_range_prints_digest() {
    use md5::{Digest, Md5};
    let env = Env::new();
    let music = env.dir.path().join("music");
    let bytes = support::track("Раз", "GUF", "Город дорог", "GUF", 1);
    support::put(&music, "GUF/01.flac", &bytes);
    assert!(env.run(&["library", "scan"], "").status.success());
    let id = podkassetnik_server::library::own_id("track", "GUF/01.flac");

    let output = env.run(
        &[
            "call",
            "stream",
            &format!("id={id}"),
            "--range",
            "bytes=0-99",
        ],
        "",
    );
    assert!(output.status.success(), "{}", text(&output));
    let expected = format!(
        "HTTP 206, audio/flac, 100 байт, bytes 0-99/{}, md5 {}",
        bytes.len(),
        hex::encode(Md5::digest(&bytes[..100]))
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
}

#[test]
fn call_as_a_user() {
    let env = Env::new();
    let music = env.dir.path().join("music");
    support::put(
        &music,
        "GUF/01.flac",
        &support::track("Раз", "GUF", "Город дорог", "GUF", 1),
    );
    assert!(env.run(&["library", "scan"], "").status.success());
    assert!(
        env.run(&["user", "add", "vik", "--password-stdin"], "pw\n")
            .status
            .success()
    );
    let id = podkassetnik_server::library::own_id("track", "GUF/01.flac");

    let output = env.run(&["call", "star", &format!("id={id}")], "");
    assert!(!output.status.success(), "запись без пользователя — ошибка");
    let output = env.run(&["call", "star", &format!("id={id}"), "--user", "vik"], "");
    assert!(output.status.success(), "{}", text(&output));
    let output = env.run(&["call", "getStarred2", "--user", "VIK"], "");
    assert!(
        text(&output).contains("\"title\":\"Раз\""),
        "{}",
        text(&output)
    );
    let output = env.run(&["call", "ping", "--user", "nobody"], "");
    assert!(!output.status.success());
}
