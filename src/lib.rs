#![forbid(unsafe_code)]
pub mod forwarding;
pub mod hilink;
mod memory;
mod outage;
mod secrets;
mod sms;
pub mod sms_codes;
pub mod telegram;
mod tls;
pub use secrets::{ProxyCredentials, SecretString, Secrets};

#[cfg(test)]
mod tests;

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(deserialize_with = "section")]
    pub modem: Modem,
    #[serde(deserialize_with = "section")]
    pub telegram: Telegram,
    #[serde(default, deserialize_with = "section")]
    pub formatting: Formatting,
    #[serde(default, deserialize_with = "section")]
    pub polling: Polling,
    #[serde(default, deserialize_with = "section")]
    pub filters: Filters,
    #[serde(default, deserialize_with = "section")]
    pub monitoring: Monitoring,
    #[serde(default, deserialize_with = "section")]
    pub logging: Logging,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Modem {
    pub base_url: String,
    pub sim_suffix: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    pub chat_id: i64,
    pub socks5_proxy: String,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Formatting {
    pub timezone: String,
}
impl Default for Formatting {
    fn default() -> Self {
        Self {
            timezone: "Europe/Moscow".into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Polling {
    pub fast_interval_secs: u32,
    pub full_sync_interval_secs: u32,
}
impl Default for Polling {
    fn default() -> Self {
        Self {
            fast_interval_secs: 1,
            full_sync_interval_secs: 300,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filters {
    pub excluded_senders: Vec<String>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Monitoring {
    pub memory_warn_percent: u8,
    pub memory_full_percent: u8,
    pub outage_alert_delay_secs: u32,
}
impl Default for Monitoring {
    fn default() -> Self {
        Self {
            memory_warn_percent: 90,
            memory_full_percent: 100,
            outage_alert_delay_secs: 120,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    pub level: String,
}
impl Default for Logging {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}

impl Logging {
    fn rank(level: &str) -> Option<usize> {
        ["error", "warn", "info", "debug", "trace"]
            .iter()
            .position(|&name| name == level)
    }

    pub fn allows(&self, level: &str) -> bool {
        matches!((Self::rank(level), Self::rank(&self.level)),
            (Some(event), Some(limit)) if event <= limit)
    }
}

impl Config {
    pub fn parse(input: &str) -> Result<Self, String> {
        let decoder = toml::Deserializer::parse(input).map_err(|e| syntax_error(input, &e))?;
        let config: Self = serde_path_to_error::deserialize(decoder).map_err(|e| {
            let msg = e.inner().message();
            let path = e.path().to_string();
            if let Some(field) = msg
                .strip_prefix("unknown field `")
                .and_then(|s| s.split('`').next())
            {
                let full_path = if path == "." { field } else { &path }.escape_debug();
                return format!(
                    "Неизвестный параметр {full_path}. {}",
                    syntax_error(input, e.inner())
                );
            }
            if let Some(field) = msg
                .strip_prefix("missing field `")
                .and_then(|s| s.strip_suffix('`'))
            {
                return format!(
                    "Отсутствует параметр {}{field}",
                    if path == "." {
                        String::new()
                    } else {
                        format!("{path}.")
                    }
                );
            }
            format!("Неверный тип параметра {path}")
        })?;
        config.validate()?;
        Ok(config)
    }
}

fn syntax_error(input: &str, error: &toml::de::Error) -> String {
    let line = error.span().map_or(1, |s| {
        input.as_bytes()[..s.start]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    });
    format!("Ошибка TOML в строке {line}")
}

impl Config {
    fn validate(&self) -> Result<(), String> {
        if !is_valid_modem_url(&self.modem.base_url) {
            return Err(
                "modem.base_url требует URL HTTP или HTTPS без реквизитов, запроса и фрагмента"
                    .into(),
            );
        }
        let suffix = &self.modem.sim_suffix;
        if suffix.len() != 4 || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return Err("modem.sim_suffix требует четыре цифры ASCII".into());
        }
        if self.telegram.chat_id <= 0 {
            return Err("telegram.chat_id должен быть положительным".into());
        }
        if !is_valid_socks5_proxy_url(&self.telegram.socks5_proxy) {
            return Err("telegram.socks5_proxy требует socks5h://хост:порт без реквизитов".into());
        }
        if jiff_tzdb::get(&self.formatting.timezone).is_none() {
            return Err("formatting.timezone требует часовой пояс IANA".into());
        }
        let p = &self.polling;
        if !(1..=60).contains(&p.fast_interval_secs) {
            return Err("polling.fast_interval_secs вне диапазона 1..60".into());
        }
        if !(1..=86400).contains(&p.full_sync_interval_secs) {
            return Err("polling.full_sync_interval_secs вне диапазона 1..86400".into());
        }
        if p.fast_interval_secs > p.full_sync_interval_secs {
            return Err(
                "polling.fast_interval_secs превышает polling.full_sync_interval_secs".into(),
            );
        }
        let mut seen = std::collections::HashSet::new();
        for sender in &self.filters.excluded_senders {
            if sender.is_empty()
                || sender != sender.trim()
                || sender.chars().any(char::is_control)
                || !seen.insert(sender.to_lowercase())
            {
                return Err(
                    "filters.excluded_senders содержит пустое имя, пробелы по краям, управляющий символ или повтор"
                        .into(),
                );
            }
        }
        let m = &self.monitoring;
        if !(1..=100).contains(&m.memory_warn_percent)
            || !(1..=100).contains(&m.memory_full_percent)
            || m.memory_warn_percent >= m.memory_full_percent
        {
            return Err("Требуется 1 ≤ monitoring.memory_warn_percent < monitoring.memory_full_percent ≤ 100".into());
        }
        if !(1..=86400).contains(&m.outage_alert_delay_secs) {
            return Err("monitoring.outage_alert_delay_secs вне диапазона 1..86400".into());
        }
        if Logging::rank(&self.logging.level).is_none() {
            return Err("logging.level допускает error, warn, info, debug или trace".into());
        }
        Ok(())
    }
}

fn parse_endpoint(raw: &str) -> Option<url::Url> {
    let (_, rest) = raw.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.ends_with(':')
        || raw.contains(['?', '#', '\\'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    url::Url::parse(raw)
        .ok()
        .filter(|url| url.has_host() && url.port() != Some(0))
}

fn is_valid_modem_url(raw: &str) -> bool {
    (raw.starts_with("http://") || raw.starts_with("https://")) && parse_endpoint(raw).is_some()
}

fn is_valid_socks5_proxy_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("socks5h://") else {
        return false;
    };
    !rest.strip_suffix('/').unwrap_or(rest).contains('/')
        && parse_endpoint(raw).is_some_and(|url| {
            url.port().is_some()
                && url
                    .host_str()
                    .is_some_and(|host| url::Host::parse(host).is_ok())
        })
}

// Стандартный Deserialize для структур допускает также позиционные массивы.
fn section<'de, D, T>(decoder: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Table<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Table<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("таблица TOML")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    decoder.deserialize_map(Table(std::marker::PhantomData))
}
