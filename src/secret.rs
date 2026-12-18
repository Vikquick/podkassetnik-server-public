//! Ключ сервера и шифрование паролей.
//!
//! Сайт присылает `md5(пароль + соль)` с новой солью на каждый вход, поэтому серверу нужен
//! сам пароль. В базе он лежит зашифрованным AES-256-GCM: `nonce (12 байт) || шифротекст`.
//! Ключ — 32 случайных байта, записанные шестнадцатеричными цифрами в отдельный файл.

use std::fmt;
use std::io::Write;
use std::path::Path;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, anyhow, bail};

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

pub struct PasswordKey {
    cipher: Aes256Gcm,
}

impl fmt::Debug for PasswordKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordKey(..)")
    }
}

/// Что делать, если файла ключа нет.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfMissing {
    /// Создать новый: так бывает при первом запуске, когда паролей ещё нет.
    Create,
    /// Отказать: в базе уже есть пароли, и новый ключ их не прочтёт.
    Refuse,
}

impl PasswordKey {
    pub fn load(path: &Path, if_missing: IfMissing) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let bytes = hex::decode(text.trim())
                    .map_err(|_| anyhow!("файл ключа {} испорчен", path.display()))?;
                Self::from_bytes(&bytes)
                    .with_context(|| format!("файл ключа {} испорчен", path.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match if_missing {
                IfMissing::Create => Self::create(path),
                IfMissing::Refuse => bail!(
                    "пропал файл ключа паролей {}: без него пароли пользователей не прочесть. \
                     Верните файл из копии; новый ключ не создаётся, чтобы не потерять пароли",
                    path.display()
                ),
            },
            Err(error) => {
                Err(error).with_context(|| format!("не читается файл ключа {}", path.display()))
            }
        }
    }

    fn create(path: &Path) -> Result<Self> {
        let mut bytes = [0u8; KEY_LEN];
        getrandom::fill(&mut bytes).map_err(|e| anyhow!("нет случайных чисел: {e}"))?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .with_context(|| format!("не создаётся файл ключа {}", path.display()))?;
        writeln!(file, "{}", hex::encode(bytes))?;
        file.sync_all()?;
        tracing::info!(path = %path.display(), "создан ключ паролей");
        Self::from_bytes(&bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != KEY_LEN {
            bail!("ключ должен быть {KEY_LEN} байта");
        }
        let cipher =
            Aes256Gcm::new_from_slice(bytes).map_err(|_| anyhow!("неверная длина ключа"))?;
        Ok(Self { cipher })
    }

    pub fn encrypt(&self, password: &str) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| anyhow!("нет случайных чисел: {e}"))?;
        let sealed = self
            .cipher
            .encrypt(&Nonce::from(nonce), password.as_bytes())
            .map_err(|_| anyhow!("пароль не зашифровался"))?;
        let mut out = Vec::with_capacity(NONCE_LEN + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    pub fn decrypt(&self, stored: &[u8]) -> Result<String> {
        if stored.len() <= NONCE_LEN {
            bail!("запись пароля испорчена");
        }
        let (nonce, sealed) = stored.split_at(NONCE_LEN);
        let nonce: [u8; NONCE_LEN] = nonce.try_into().expect("длина проверена");
        let plain = self
            .cipher
            .decrypt(&Nonce::from(nonce), sealed)
            .map_err(|_| anyhow!("пароль не расшифровывается этим ключом"))?;
        String::from_utf8(plain).context("пароль не в UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_random_nonce() {
        let key = PasswordKey::from_bytes(&[7u8; KEY_LEN]).unwrap();
        let a = key.encrypt("секрет").unwrap();
        let b = key.encrypt("секрет").unwrap();
        assert_ne!(a, b, "у каждой записи своё случайное число");
        assert_eq!(key.decrypt(&a).unwrap(), "секрет");
        assert_eq!(key.decrypt(&b).unwrap(), "секрет");
        assert!(!a.windows("секрет".len()).any(|w| w == "секрет".as_bytes()));
    }

    #[test]
    fn other_key_cannot_decrypt() {
        let sealed = PasswordKey::from_bytes(&[1u8; KEY_LEN])
            .unwrap()
            .encrypt("x")
            .unwrap();
        assert!(
            PasswordKey::from_bytes(&[2u8; KEY_LEN])
                .unwrap()
                .decrypt(&sealed)
                .is_err()
        );
    }

    #[test]
    fn creates_key_file_once_and_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("password.key");
        let first = PasswordKey::load(&path, IfMissing::Create).unwrap();
        let sealed = first.encrypt("пароль").unwrap();
        let second = PasswordKey::load(&path, IfMissing::Refuse).unwrap();
        assert_eq!(second.decrypt(&sealed).unwrap(), "пароль");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn refuses_to_invent_a_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("password.key");
        let error = PasswordKey::load(&path, IfMissing::Refuse)
            .unwrap_err()
            .to_string();
        assert!(error.contains("пропал"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn broken_key_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("password.key");
        std::fs::write(&path, "не ключ").unwrap();
        assert!(PasswordKey::load(&path, IfMissing::Create).is_err());
    }
}
