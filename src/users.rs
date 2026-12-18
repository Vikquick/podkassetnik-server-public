//! Пользователи: имя (без учёта регистра) и пароль, зашифрованный ключом сервера.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::secret::PasswordKey;

/// Самое длинное имя пользователя.
const MAX_NAME: usize = 64;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UserError {
    #[error("пользователь «{0}» уже есть")]
    Exists(String),
    #[error("пользователя «{0}» нет")]
    NotFound(String),
    #[error("имя пользователя не подходит: {0}")]
    BadName(&'static str),
    #[error("пароль не может быть пустым")]
    EmptyPassword,
    #[error("«{0}» — последний пользователь: без него на сервер никто не войдёт")]
    LastUser(String),
}

/// Пользователь, которого узнал сервер, с именем в том виде, как оно записано в базе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub name: String,
}

pub fn validate_name(name: &str) -> Result<&str, UserError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(UserError::BadName("пустое"));
    }
    if name.chars().count() > MAX_NAME {
        return Err(UserError::BadName("длиннее 64 знаков"));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(UserError::BadName("есть служебные знаки"));
    }
    Ok(name)
}

pub fn count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT count(*) FROM users", [], |row| row.get(0))?)
}

pub fn create(conn: &Connection, key: &PasswordKey, name: &str, password: &str) -> Result<User> {
    let name = validate_name(name)?;
    if password.is_empty() {
        return Err(UserError::EmptyPassword.into());
    }
    if find(conn, name)?.is_some() {
        return Err(UserError::Exists(name.to_owned()).into());
    }
    conn.execute(
        "INSERT INTO users (name, password) VALUES (?1, ?2)",
        params![name, key.encrypt(password)?],
    )?;
    Ok(User {
        id: conn.last_insert_rowid(),
        name: name.to_owned(),
    })
}

pub fn set_password(
    conn: &Connection,
    key: &PasswordKey,
    name: &str,
    password: &str,
) -> Result<()> {
    if password.is_empty() {
        return Err(UserError::EmptyPassword.into());
    }
    let changed = conn.execute(
        "UPDATE users SET password = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE name = ?1",
        params![name.trim(), key.encrypt(password)?],
    )?;
    if changed == 0 {
        return Err(UserError::NotFound(name.trim().to_owned()).into());
    }
    Ok(())
}

/// Что пропало вместе с удалённым пользователем.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub name: String,
    pub notes: i64,
    pub playlists: i64,
    pub shares: i64,
}

/// Удалить пользователя вместе с его отметками, плейлистами и ссылками «Поделиться».
/// Последнего пользователя не удаляет: без него на сервер никто не войдёт.
pub fn remove(conn: &Connection, name: &str) -> Result<Removed> {
    let Some(user) = find(conn, name)? else {
        return Err(UserError::NotFound(name.trim().to_owned()).into());
    };
    if count(conn)? == 1 {
        return Err(UserError::LastUser(user.name).into());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let owned = |sql: &str| -> Result<i64> { Ok(tx.query_row(sql, [user.id], |row| row.get(0))?) };
    let removed = Removed {
        notes: owned("SELECT count(*) FROM annotations WHERE user_id = ?1")?,
        playlists: owned("SELECT count(*) FROM playlists WHERE owner_id = ?1")?,
        shares: owned("SELECT count(*) FROM shares WHERE owner_id = ?1")?,
        name: user.name,
    };
    tx.execute("DELETE FROM users WHERE id = ?1", [user.id])?;
    tx.commit()?;
    Ok(removed)
}

pub fn list(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT name FROM users ORDER BY name")?;
    let names = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(names)
}

pub fn find(conn: &Connection, name: &str) -> Result<Option<User>> {
    Ok(conn
        .query_row(
            "SELECT id, name FROM users WHERE name = ?1",
            [name.trim()],
            |row| {
                Ok(User {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            },
        )
        .optional()?)
}

/// Пользователь и его пароль — только для проверки входа, дальше не передавать.
pub fn credentials(
    conn: &Connection,
    key: &PasswordKey,
    name: &str,
) -> Result<Option<(User, String)>> {
    let row = conn
        .query_row(
            "SELECT id, name, password FROM users WHERE name = ?1",
            [name],
            |row| {
                Ok((
                    User {
                        id: row.get(0)?,
                        name: row.get(1)?,
                    },
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?;
    match row {
        Some((user, sealed)) => Ok(Some((user, key.decrypt(&sealed)?))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn setup() -> (tempfile::TempDir, Db, PasswordKey) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        (dir, db, PasswordKey::from_bytes(&[3u8; 32]).unwrap())
    }

    fn user_error(error: anyhow::Error) -> UserError {
        error.downcast::<UserError>().expect("ошибка пользователя")
    }

    #[test]
    fn create_find_and_read_password() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            create(c, &key, "  vik ", "секрет")?;
            let (user, password) = credentials(c, &key, "VIK")?.expect("найден без учёта регистра");
            assert_eq!(user.name, "vik");
            assert_eq!(password, "секрет");
            assert_eq!(count(c)?, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn name_is_unique_regardless_of_case() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            create(c, &key, "vik", "a")?;
            let error = user_error(create(c, &key, "Vik", "b").unwrap_err());
            assert_eq!(error, UserError::Exists("Vik".into()));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn bad_names_and_empty_password() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            assert!(matches!(
                user_error(create(c, &key, " ", "a").unwrap_err()),
                UserError::BadName(_)
            ));
            assert!(matches!(
                user_error(create(c, &key, "a\nb", "a").unwrap_err()),
                UserError::BadName(_)
            ));
            assert!(matches!(
                user_error(create(c, &key, &"я".repeat(65), "a").unwrap_err()),
                UserError::BadName(_)
            ));
            assert_eq!(
                user_error(create(c, &key, "x", "").unwrap_err()),
                UserError::EmptyPassword
            );
            assert_eq!(count(c)?, 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn change_password() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            create(c, &key, "vik", "старый")?;
            set_password(c, &key, "Vik", "новый")?;
            assert_eq!(credentials(c, &key, "vik")?.unwrap().1, "новый");
            let error = user_error(set_password(c, &key, "nobody", "x").unwrap_err());
            assert_eq!(error, UserError::NotFound("nobody".into()));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn remove_takes_everything_of_the_user_and_nothing_else() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            let gone = create(c, &key, "test", "p1")?;
            let kept = create(c, &key, "vik", "p2")?;
            for user in [gone.id, kept.id] {
                c.execute(
                    "INSERT INTO annotations (user_id, kind, item_id, rating) VALUES (?1, 'track', 't1', 4)",
                    [user],
                )?;
                c.execute(
                    "INSERT INTO playlists (id, owner_id, name) VALUES ('p' || ?1, ?1, 'Плейлист')",
                    [user],
                )?;
                c.execute(
                    "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES ('p' || ?1, 0, 't1')",
                    [user],
                )?;
                c.execute(
                    "INSERT INTO shares (id, owner_id, expires_ms) VALUES ('s' || ?1, ?1, 0)",
                    [user],
                )?;
                c.execute(
                    "INSERT INTO share_items (share_id, position, kind, item_id) VALUES ('s' || ?1, 0, 'track', 't1')",
                    [user],
                )?;
            }
            let removed = remove(c, " TEST ")?;
            assert_eq!(
                removed,
                Removed {
                    name: "test".into(),
                    notes: 1,
                    playlists: 1,
                    shares: 1
                }
            );
            assert_eq!(list(c)?, vec!["vik".to_string()]);
            for table in ["annotations", "playlists", "playlist_tracks", "shares", "share_items"] {
                let left: i64 = c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
                assert_eq!(left, 1, "в {table} осталось только чужое");
            }
            assert!(credentials(c, &key, "test")?.is_none(), "войти больше нельзя");
            assert_eq!(
                user_error(remove(c, "test").unwrap_err()),
                UserError::NotFound("test".into())
            );
            assert_eq!(
                user_error(remove(c, "vik").unwrap_err()),
                UserError::LastUser("vik".into())
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn list_is_sorted_names_only() {
        let (_dir, db, key) = setup();
        db.with(|c| {
            create(c, &key, "vik", "p1")?;
            create(c, &key, "audiomuse", "p2")?;
            assert_eq!(list(c)?, vec!["audiomuse".to_string(), "vik".to_string()]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn database_file_has_no_plain_password_or_its_md5() {
        use md5::{Digest, Md5};
        let (dir, db, key) = setup();
        let password = "очень-секретный-пароль";
        db.with(|c| create(c, &key, "vik", password).map(|_| ()))
            .unwrap();
        db.with(|c| Ok(c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?))
            .unwrap();
        drop(db);

        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            bytes.extend(std::fs::read(entry.unwrap().path()).unwrap());
        }
        let md5_hex = hex::encode(Md5::digest(password.as_bytes()));
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(!has(password.as_bytes()));
        assert!(!has(md5_hex.as_bytes()));
    }
}
