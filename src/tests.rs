use super::*;

const VALID: &str = r#"
[modem]
base_url = "https://modem.invalid"
sim_suffix = "0012"
[telegram]
chat_id = 42
socks5_proxy = "socks5h://proxy.invalid:1080"
"#;

#[test]
fn defaults() {
    let c = Config::parse(VALID).unwrap();
    assert_eq!(c.formatting.timezone, "Europe/Moscow");
    assert_eq!(
        (
            c.polling.fast_interval_secs,
            c.polling.full_sync_interval_secs
        ),
        (1, 300)
    );
    assert!(c.filters.excluded_senders.is_empty());
    assert_eq!(
        (
            c.monitoring.memory_warn_percent,
            c.monitoring.memory_full_percent,
            c.monitoring.outage_alert_delay_secs
        ),
        (90, 100, 120)
    );
    assert_eq!(c.logging.level, "info");
}

#[test]
fn logging_includes_only_events_up_to_configured_level() {
    let levels = ["error", "warn", "info", "debug", "trace"];
    for (index, level) in levels.iter().enumerate() {
        let config = Config::parse(&format!("{VALID}\n[logging]\nlevel = '{level}'")).unwrap();
        let enabled: Vec<_> = levels
            .iter()
            .copied()
            .filter(|event| config.logging.allows(event))
            .collect();
        assert_eq!(enabled, levels[..=index]);
        assert!(!config.logging.allows("unknown"));
    }
}

#[test]
fn required_fields_and_addresses() {
    for (field, values) in [
        (
            "modem.base_url",
            &[
                "ftp://x",
                "http:///x",
                "https://u@x",
                "http://x?",
                "https://x#",
                "http://",
                "http://x:0",
                "http://x\\y",
            ][..],
        ),
        ("modem.sim_suffix", &["123", "12345", "１２３４", "12aa"]),
        (
            "telegram.socks5_proxy",
            &[
                "http://p:1",
                "socks5://p:1",
                "socks5h://:1",
                "socks5h://p",
                "socks5h://p:0",
                "socks5h://p:65536",
                "socks5h://@p:1",
                "socks5h://p:1/.",
                "socks5h://p:1?",
                "socks5h://p:1#",
                "socks5h://p:1/x",
                "socks5h://a b:1",
            ],
        ),
        (
            "telegram.chat_id",
            &["-1", "0", "[1]", "\"1\"", "1.0", "true"],
        ),
    ] {
        let key = field.split_once('.').unwrap().1;
        let line = VALID.lines().find(|line| line.starts_with(key)).unwrap();
        for value in values.iter().copied().chain([""]) {
            let replacement = if value.is_empty() {
                String::new()
            } else if key == "chat_id" {
                format!("{key} = {value}")
            } else {
                format!("{key} = '{value}'")
            };
            let err = Config::parse(&VALID.replace(line, &replacement))
                .err()
                .expect(field);
            assert!(err.contains(field), "{err}");
        }
    }
    for proxy in ["socks5h://[::1]:65535", "socks5h://p:1/"] {
        Config::parse(&VALID.replace("socks5h://proxy.invalid:1080", proxy)).unwrap();
    }
}

#[test]
fn optional_settings() {
    for (section, key, values) in [
        ("formatting", "timezone", &["'Invalid/Zone'"][..]),
        (
            "polling",
            "fast_interval_secs",
            &["0", "61", "-1", "2\nfull_sync_interval_secs=1"],
        ),
        ("polling", "full_sync_interval_secs", &["0", "86401"]),
        (
            "monitoring",
            "memory_warn_percent",
            &["0", "100", "101", "95\nmemory_full_percent=94"],
        ),
        ("monitoring", "memory_full_percent", &["0", "101"]),
        ("monitoring", "outage_alert_delay_secs", &["0", "86401"]),
        (
            "filters",
            "excluded_senders",
            &[
                "['  ']",
                "['A','a']",
                "[' Бот ','БОТ']",
                r#"["a\n"]"#,
                r#"["\u0000"]"#,
                "[2]",
            ],
        ),
        ("logging", "level", &["'fatal'"]),
    ] {
        for value in values {
            let err = Config::parse(&format!("{VALID}\n[{section}]\n{key}={value}"))
                .err()
                .expect(key);
            assert!(err.contains(&format!("{section}.{key}")), "{err}");
        }
    }
    for level in ["error", "warn", "info", "debug", "trace"] {
        Config::parse(&format!("{VALID}\n[logging]\nlevel='{level}'\n[polling]\nfast_interval_secs=60\nfull_sync_interval_secs=86400\n[monitoring]\nmemory_warn_percent=1\noutage_alert_delay_secs=86400\n[formatting]\ntimezone='UTC'")).unwrap();
    }
}

#[test]
fn secrets_contract() {
    let token = "TELEGRAM_BOT_TOKEN=123:marker_-";
    for bad in [
        "",
        "12:",
        ":a",
        "12:abc!",
        "12:a b",
        "12:abc\rX",
        "１２:a",
        "12:я",
        "12:abc ",
        "12:a:b",
    ] {
        assert!(Secrets::parse(&format!("TELEGRAM_BOT_TOKEN={bad}")).is_err());
    }
    for extra in [
        "invalid",
        "UNKNOWN=marker",
        "TELEGRAM_BOT_TOKEN=1:a",
        "SOCKS5_USERNAME=u",
        "SOCKS5_PASSWORD=p",
        "SOCKS5_USERNAME=\nSOCKS5_PASSWORD=p",
        "SOCKS5_USERNAME=u\nSOCKS5_PASSWORD=p\0",
        "SOCKS5_USERNAME=u\nSOCKS5_PASSWORD=p\t",
    ] {
        let err = Secrets::parse(&format!("{token}\n{extra}")).unwrap_err();
        assert!(!err.contains("marker"));
    }
    for (name, password) in [("я".repeat(128), "p".into()), ("u".into(), "a".repeat(256))] {
        assert!(
            Secrets::parse(&format!(
                "{token}\nSOCKS5_USERNAME={name}\nSOCKS5_PASSWORD={password}"
            ))
            .is_err()
        );
    }
    let valid = Secrets::parse(&format!(
        " # пример\r\n\n{token}\r\nSOCKS5_USERNAME={}\nSOCKS5_PASSWORD=marker=a",
        "a".repeat(255)
    ))
    .unwrap();
    assert_eq!(format!("{:?}", valid.telegram_bot_token), "[REDACTED]");
    assert!(!format!("{valid:?}").contains("marker"));
    assert!(Secrets::parse(token).unwrap().proxy_credentials.is_none());
}

#[test]
#[cfg(unix)]
fn secret_file_requires_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secrets.env");
    assert!(Secrets::load(dir.path()).is_err());
    assert!(Secrets::load(&path).is_err());
    std::fs::write(&path, "TELEGRAM_BOT_TOKEN=1:x").unwrap();
    for mode in [0o644, 0o640, 0o666, 0o700, 0o400, 0o600] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(Secrets::load(&path).is_ok(), mode == 0o600);
    }
}

#[test]
fn sections_must_be_tables() {
    for section in ["polling", "filters", "formatting", "logging", "monitoring"] {
        let err = Config::parse(&format!("{section} = []\n{VALID}"))
            .err()
            .expect(section);
        assert!(err.contains(section));
    }
    let input = VALID.replace(
        "[modem]\nbase_url = \"https://modem.invalid\"\nsim_suffix = \"0012\"",
        "modem = ['https://modem.invalid','0012']",
    );
    assert!(Config::parse(&input).is_err());
}

#[test]
fn sender_names_reject_outer_spaces() {
    for name in [" Bot", "Bot "] {
        let input = format!("{VALID}\n[filters]\nexcluded_senders = ['{name}']");
        assert!(
            Config::parse(&input)
                .err()
                .unwrap()
                .contains("filters.excluded_senders")
        );
    }
}
