# Подкассетник — музыкальный сервер

Rust-сервер с API Subsonic для собственной музыкальной коллекции. В этой копии только сервер: веб-клиент, готовые сборки и файлы конкретного развёртывания не включены.

## Сборка и тесты

На Linux с Rust (edition 2024), Cargo и системными инструментами сборки:

```sh
cargo build --locked
cargo test --locked
```

## Локальный запуск

Создайте файл `local.toml`, указав путь к своей фонотеке:

```toml
listen = "127.0.0.1:4534"
data_dir = "./data"
music_dir = "/path/to/music"
```

```sh
cargo run --locked -- --config local.toml user add listener
cargo run --locked -- --config local.toml serve
```

Подключите совместимый клиент Subsonic к `http://127.0.0.1:4534`. Справка по командам: `cargo run --locked -- --help`.

Лицензия на исходники не добавлена.