//! Клиент API AudioMuse: похожее по звучанию и похожие исполнители, без плагина Navidrome.
//! Ключ API читается из файла и никуда не выводится.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::artists::agent;

/// Сайт ждёт один шаг подбора не больше 10 с.
const TIMEOUT: Duration = Duration::from_secs(5);
/// После сбоя AudioMuse не спрашивается столько: иначе каждый шаг ждал бы таймаут.
const PAUSE: Duration = Duration::from_secs(60);
/// Поиск по описанию: первый запрос AudioMuse загружает модель, на сервере это 4 с.
const TEXT_TIMEOUT: Duration = Duration::from_secs(20);

pub struct AudioMuse {
    url: String,
    token: String,
    agent: ureq::Agent,
    text_agent: ureq::Agent,
    paused_until: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for AudioMuse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioMuse")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl AudioMuse {
    /// Нужны и адрес, и файл ключа; без одного из них AudioMuse выключен (`None`).
    /// Пропавший или пустой файл ключа сервер не роняет: он работает без AudioMuse и пишет об этом.
    pub fn from_settings(url: Option<&str>, token_file: Option<&Path>) -> Result<Option<Self>> {
        let (Some(url), Some(token_file)) = (url.filter(|u| !u.trim().is_empty()), token_file)
        else {
            return Ok(None);
        };
        let token = match std::fs::read_to_string(token_file) {
            Ok(text) => text.trim().to_owned(),
            Err(error) => {
                tracing::warn!(file = %token_file.display(), %error, "ключ AudioMuse не читается, работаю без него");
                return Ok(None);
            }
        };
        if token.is_empty() {
            tracing::warn!(file = %token_file.display(), "файл ключа AudioMuse пуст, работаю без него");
            return Ok(None);
        }
        Ok(Some(Self {
            url: url.trim().trim_end_matches('/').to_owned(),
            token,
            agent: agent(TIMEOUT),
            text_agent: agent(TEXT_TIMEOUT),
            paused_until: Mutex::new(None),
        }))
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Option<Value>> {
        if let Some(until) = *self.paused_until.lock().expect("пауза AudioMuse")
            && Instant::now() < until
        {
            bail!("AudioMuse недавно не отвечал: пауза");
        }
        let result = self.ask(path, query);
        if result.is_err() {
            *self.paused_until.lock().expect("пауза AudioMuse") = Some(Instant::now() + PAUSE);
        }
        result
    }

    fn ask(&self, path: &str, query: &[(&str, &str)]) -> Result<Option<Value>> {
        let mut request = self
            .agent
            .get(format!("{}{path}", self.url))
            .header("Authorization", format!("Bearer {}", self.token));
        for (k, v) in query {
            request = request.query(*k, *v);
        }
        let mut response = request.call().context("AudioMuse недоступен")?;
        match response.status().as_u16() {
            200 => {}
            // Трек или исполнитель AudioMuse не знает — это не сбой.
            404 => return Ok(None),
            code => bail!("AudioMuse ответил {code}"),
        }
        let text = response.body_mut().read_to_string()?;
        Ok(Some(
            serde_json::from_str(&text).context("AudioMuse ответил не JSON")?,
        ))
    }

    /// Похожие по звучанию: (идентификатор трека, похожесть от 0 до 1) по порядку.
    pub fn similar_tracks(&self, track_id: &str, count: usize) -> Result<Vec<(String, f64)>> {
        let n = count.to_string();
        let Some(value) = self.get("/api/similar_tracks", &[("item_id", track_id), ("n", &n)])?
        else {
            return Ok(Vec::new());
        };
        Ok(value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let id = t["item_id"].as_str()?.to_owned();
                let distance = t["distance"].as_f64().unwrap_or(1.0);
                Some((id, (1.0 - distance).clamp(0.0, 1.0)))
            })
            .collect())
    }

    /// Поиск по описанию словами (модель CLAP в AudioMuse): (идентификатор трека, похожесть) по порядку.
    /// Сбой здесь не ставит AudioMuse на паузу: похожее по звучанию от него не зависит.
    pub fn text_search(&self, query: &str, count: usize) -> Result<Vec<(String, f64)>> {
        let mut response = self
            .text_agent
            .post(format!("{}/api/clap/search", self.url))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "query": query, "limit": count }).to_string())
            .context("AudioMuse недоступен")?;
        match response.status().as_u16() {
            200 => {}
            code => bail!("AudioMuse ответил {code}"),
        }
        let text = response.body_mut().read_to_string()?;
        let value: Value = serde_json::from_str(&text).context("AudioMuse ответил не JSON")?;
        Ok(value["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let id = t["item_id"].as_str()?.to_owned();
                let similarity = t["similarity"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
                Some((id, similarity))
            })
            .collect())
    }

    /// Имена похожих исполнителей по порядку.
    pub fn similar_artists(&self, name: &str, count: usize) -> Result<Vec<String>> {
        let n = count.to_string();
        let Some(value) = self.get("/api/similar_artists", &[("artist", name), ("n", &n)])? else {
            return Ok(Vec::new());
        };
        Ok(value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["artist"].as_str().map(str::to_owned))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_both_url_and_token() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "секрет-ключ\n").unwrap();
        assert!(
            AudioMuse::from_settings(None, Some(&file))
                .unwrap()
                .is_none()
        );
        assert!(
            AudioMuse::from_settings(Some("http://a:8000"), None)
                .unwrap()
                .is_none()
        );
        let on = AudioMuse::from_settings(Some("http://a:8000/"), Some(&file))
            .unwrap()
            .unwrap();
        assert_eq!(on.url, "http://a:8000");
        assert!(!format!("{on:?}").contains("секрет"), "ключ не печатается");
        std::fs::write(&file, "  \n").unwrap();
        assert!(
            AudioMuse::from_settings(Some("http://a:8000"), Some(&file))
                .unwrap()
                .is_none(),
            "пустой ключ — без AudioMuse, но сервер работает"
        );
        assert!(
            AudioMuse::from_settings(Some("http://a:8000"), Some(&dir.path().join("нет")))
                .unwrap()
                .is_none(),
            "нет файла — без AudioMuse, но сервер работает"
        );
    }
}
