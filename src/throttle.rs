//! Предел подбора паролей. Считаем пару «адрес + имя»: после [`FREE`] неверных входов
//! вход этим именем с этого адреса закрывается на минуту, каждая следующая пауза вдвое
//! длиннее, до [`LONGEST`]. Удачный вход прощает пару, а через [`FORGET`] без ошибок
//! она забывается сама.
//!
//! Почему пара, а не адрес или имя по отдельности:
//! - только по имени чужой мог бы нарочно закрыть вход владельцу;
//! - только по адресу свой удачный вход сбрасывал бы счёт подбора чужого пароля,
//!   а устройство со старым паролем закрывало бы вход всем в доме.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

/// Сколько неверных входов прощается без паузы.
pub const FREE: u32 = 10;
/// Первая пауза.
pub const FIRST: Duration = Duration::from_secs(60);
/// Самая долгая пауза.
pub const LONGEST: Duration = Duration::from_secs(15 * 60);
/// Через сколько после последней ошибки пара забывается.
pub const FORGET: Duration = Duration::from_secs(60 * 60);
/// Больше пар не помним: при переполнении выбрасываем забытые, затем всех.
const MOST: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    /// Сколько пауз уже было: от этого длина следующей.
    pauses: u32,
    last: Instant,
    until: Option<Instant>,
}

impl Entry {
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            pauses: 0,
            last: now,
            until: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Throttle {
    entries: Mutex<HashMap<(String, String), Entry>>,
    /// Сколько прокси стоит перед сервером (см. [`client`]).
    pub proxies: usize,
}

fn key(client: &str, user: &str) -> (String, String) {
    (client.to_owned(), user.to_lowercase())
}

impl Throttle {
    pub fn new(proxies: usize) -> Self {
        Self {
            proxies,
            ..Self::default()
        }
    }

    /// Закрыт ли сейчас вход этим именем с этого адреса.
    pub fn blocked(&self, client: &str, user: &str, now: Instant) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&key(client, user))
            .and_then(|e| e.until)
            .is_some_and(|until| now < until)
    }

    /// Неверный вход; возвращает, закрыт ли теперь вход.
    pub fn failed(&self, client: &str, user: &str, now: Instant) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let key = key(client, user);
        if entries.len() >= MOST && !entries.contains_key(&key) {
            entries.retain(|_, e| now.saturating_duration_since(e.last) < FORGET);
            if entries.len() >= MOST {
                entries.clear();
            }
        }
        let entry = entries.entry(key).or_insert_with(|| Entry::new(now));
        if now.saturating_duration_since(entry.last) >= FORGET {
            *entry = Entry::new(now);
        }
        // Запросы, ушедшие пачкой до начала паузы, паузу не удлиняют.
        if entry.until.is_some_and(|until| now < until) {
            return true;
        }
        entry.failures += 1;
        entry.last = now;
        if entry.failures <= FREE {
            tracing::info!(client, failures = entry.failures, "неверный вход");
            return false;
        }
        // После паузы следующая ошибка сразу даёт новую, вдвое длиннее.
        entry.failures = FREE;
        let pause = FIRST.saturating_mul(1 << entry.pauses.min(10)).min(LONGEST);
        entry.pauses += 1;
        entry.until = Some(now + pause);
        tracing::warn!(
            client,
            pause_s = pause.as_secs(),
            "много неверных входов — вход этим именем с адреса закрыт"
        );
        true
    }

    /// Удачный вход прощает ошибки этой пары.
    pub fn succeeded(&self, client: &str, user: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !entries.is_empty() {
            entries.remove(&key(client, user));
        }
    }
}

/// Адрес того, кто входит, из `X-Forwarded-For`. Каждый прокси дописывает в конец адрес,
/// от которого получил запрос, поэтому верить можно только `proxies` последним записям:
/// адрес клиента — `proxies`-я запись с конца. Сейчас путь такой: Traefik → nginx сайта →
/// сервер, то есть два прокси. Traefik выбрасывает присланное клиентом, так что запись
/// короче ожидаемого — значит, прокси было меньше, и берётся первая.
///
/// IPv6 считается по сети /64: у одного абонента их тысячи адресов. Без заголовка
/// (вызовы изнутри) и с мусором в нём — общий адрес `-`.
pub fn client(headers: &HeaderMap, proxies: usize) -> String {
    let entries: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let Some(chosen) = entries
        .len()
        .checked_sub(proxies.max(1))
        .and_then(|i| entries.get(i))
        .or(entries.first())
    else {
        return "-".into();
    };
    match chosen.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
        Err(_) => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_failures_are_free_then_pause_doubles_up_to_limit() {
        let throttle = Throttle::default();
        let start = Instant::now();
        for _ in 0..FREE {
            assert!(!throttle.failed("1.2.3.4", "vik", start));
        }
        assert!(!throttle.blocked("1.2.3.4", "vik", start));
        assert!(throttle.failed("1.2.3.4", "vik", start));
        assert!(throttle.blocked("1.2.3.4", "Vik", start + Duration::from_secs(59)));
        assert!(!throttle.blocked("1.2.3.4", "vik", start + FIRST));
        assert!(
            !throttle.blocked("5.6.7.8", "vik", start),
            "другой адрес не страдает"
        );
        assert!(
            !throttle.blocked("1.2.3.4", "anna", start),
            "другое имя с того же адреса не страдает"
        );

        let mut now = start + FIRST;
        let mut pauses = Vec::new();
        for _ in 0..6 {
            throttle.failed("1.2.3.4", "vik", now);
            let mut pause = Duration::ZERO;
            while throttle.blocked("1.2.3.4", "vik", now + pause) {
                pause += Duration::from_secs(1);
            }
            pauses.push(pause.as_secs() / 60);
            now += pause;
        }
        assert_eq!(pauses, [2, 4, 8, 15, 15, 15]);
    }

    #[test]
    fn burst_during_pause_does_not_lengthen_it() {
        // Страница с 30 обложками и старым паролем: одна пауза в минуту, а не 15 минут.
        let throttle = Throttle::default();
        let now = Instant::now();
        for _ in 0..30 {
            throttle.failed("1.2.3.4", "vik", now);
        }
        assert!(throttle.blocked("1.2.3.4", "vik", now + FIRST - Duration::from_secs(1)));
        assert!(!throttle.blocked("1.2.3.4", "vik", now + FIRST));
    }

    #[test]
    fn success_and_time_forgive() {
        let throttle = Throttle::default();
        let now = Instant::now();
        for _ in 0..=FREE {
            throttle.failed("a", "vik", now);
            throttle.failed("b", "vik", now);
        }
        throttle.succeeded("a", "VIK");
        assert!(!throttle.blocked("a", "vik", now));
        assert!(throttle.blocked("b", "vik", now));
        let later = now + FORGET;
        assert!(!throttle.failed("b", "vik", later), "через час счёт с нуля");
    }

    #[test]
    fn own_success_does_not_reset_guessing_of_another_name() {
        let throttle = Throttle::default();
        let now = Instant::now();
        for _ in 0..FREE {
            throttle.failed("a", "owner", now);
            throttle.succeeded("a", "guest");
        }
        assert!(throttle.failed("a", "owner", now));
    }

    #[test]
    fn client_counts_trusted_proxies_from_the_right() {
        let headers = |xff: &str| {
            let mut h = HeaderMap::new();
            if !xff.is_empty() {
                h.insert("x-forwarded-for", xff.parse().unwrap());
            }
            h
        };
        assert_eq!(client(&headers(""), 2), "-");
        // Traefik → nginx → сервер: клиент, затем адрес Traefik.
        assert_eq!(client(&headers("1.2.3.4, 172.18.0.5"), 2), "1.2.3.4");
        assert_eq!(client(&headers("1.2.3.4, 172.18.0.5"), 1), "172.18.0.5");
        // Прокси было меньше — берётся первая запись.
        assert_eq!(client(&headers("1.2.3.4"), 2), "1.2.3.4");
        assert_eq!(client(&headers("garbage, 172.18.0.5"), 2), "-");
        assert_eq!(
            client(&headers("2a00:1450:4010:c0e::64, 172.18.0.5"), 2),
            "2a00:1450:4010:c0e::/64"
        );
        assert_eq!(client(&headers("::ffff:1.2.3.4"), 1), "1.2.3.4");
    }
}
