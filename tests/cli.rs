use std::{
    fs,
    net::TcpListener,
    process::{Command, Output},
};

const BIN: &str = env!("CARGO_BIN_EXE_modem-sms-forwarder");

#[test]
fn version_without_files() {
    for flag in ["--version", "-V"] {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(BIN)
            .current_dir(dir.path())
            .env_clear()
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            out.stdout,
            concat!("modem-sms-forwarder ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
        );
        assert!(out.stderr.is_empty());
    }
}

const CONFIG: &str = include_str!("../config.example.toml");
const ENV: &str = "TELEGRAM_BOT_TOKEN=123:MARKER_token\nSOCKS5_USERNAME=MARKER_user\nSOCKS5_PASSWORD=MARKER_password";

fn check(config: &str, secrets: &str, mode: u32) -> Output {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.toml"), config).unwrap();
    let path = dir.path().join("secrets.env");
    fs::write(&path, secrets).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let out = Command::new(BIN)
        .current_dir(dir.path())
        .env_clear()
        .args([
            "check-config",
            "--config",
            "config.toml",
            "--secrets-file",
            "secrets.env",
        ])
        .output()
        .unwrap();
    for stream in [&out.stdout, &out.stderr] {
        let s = String::from_utf8_lossy(stream);
        assert!(!s.contains("MARKER") && !s.contains("example_only"));
    }
    out
}

#[test]
fn offline_check() {
    let modem = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = CONFIG
        .replace("modem.invalid", &modem.local_addr().unwrap().to_string())
        .replace(
            "proxy.invalid:1080",
            &proxy.local_addr().unwrap().to_string(),
        );
    for out in [
        check(&local, ENV, 0o600),
        check(CONFIG, include_str!("../secrets.env.example"), 0o600),
    ] {
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("OK"));
        assert!(out.stderr.is_empty());
    }
    for listener in [modem, proxy] {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

fn rejected(out: Output, parameter: &str) {
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains(parameter),
        "ожидался {parameter}, получено {message}"
    );
}

#[test]
fn rejects_bad_settings_without_echoing_input() {
    for (from, to, param) in [
        ("42", "0", "telegram.chat_id"),
        ("42", "-1", "telegram.chat_id"),
        ("42", "\"MARKER\"", "telegram.chat_id"),
        ("42", "MARKER", "TOML"),
        ("0012", "MARKER", "modem.sim_suffix"),
        ("socks5h://", "http://", "telegram.socks5_proxy"),
        ("socks5h://", "socks5://", "telegram.socks5_proxy"),
        (
            "proxy.invalid",
            "user:MARKER@proxy.invalid",
            "telegram.socks5_proxy",
        ),
        ("modem.invalid", "MARKER@modem.invalid", "modem.base_url"),
        ("= 300", "= 86401", "polling.full_sync_interval_secs"),
        (
            "chat_id = 42",
            "unknown_option = 'MARKER'",
            "Неизвестный параметр telegram.unknown_option. Ошибка TOML",
        ),
        (
            "[modem]",
            "unknown_root = 'MARKER'\n[modem]",
            "Неизвестный параметр unknown_root. Ошибка TOML",
        ),
        ("chat_id = 42", "", "telegram.chat_id"),
    ] {
        rejected(check(&CONFIG.replace(from, to), ENV, 0o600), param);
    }
}

#[test]
fn rejects_bad_secrets_without_echoing_input() {
    for (raw, param) in [
        ("", "TELEGRAM_BOT_TOKEN"),
        ("TELEGRAM_BOT_TOKEN=MARKER", "TELEGRAM_BOT_TOKEN"),
        ("MARKER=MARKER", "строке"),
        ("MARKER", "строке"),
        (
            "TELEGRAM_BOT_TOKEN=123:MARKER\nSOCKS5_USERNAME=MARKER",
            "SOCKS5_PASSWORD",
        ),
        (
            "TELEGRAM_BOT_TOKEN=123:MARKER\nSOCKS5_PASSWORD=MARKER",
            "SOCKS5_USERNAME",
        ),
    ] {
        rejected(check(CONFIG, raw, 0o600), param);
    }
    #[cfg(unix)]
    rejected(check(CONFIG, ENV, 0o644), "0600");
    let out = Command::new(BIN)
        .args([
            "check-config",
            "--config",
            "config.example.toml",
            "--secrets-file",
            "missing.env",
        ])
        .output()
        .unwrap();
    rejected(out, "--secrets-file");
}

#[test]
fn secrets_cannot_be_passed_on_command_line() {
    for flag in ["--token", "--bot-token", "--socks5-password"] {
        let out = Command::new(BIN)
            .args(["check-config", flag, "MARKER"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("MARKER"));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn test_telegram_cli_supports_both_flag_orders_ignores_env_and_redacts_secrets() {
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    let trap_addr = trap.local_addr().unwrap();
    trap.set_nonblocking(true).unwrap();

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);

    let dir = tempfile::tempdir().unwrap();
    let config = CONFIG
        .replace("42", "999888777")
        .replace("proxy.invalid:1080", &format!("127.0.0.1:{closed_port}"));
    fs::write(dir.path().join("config.toml"), config).unwrap();
    let secrets_path = dir.path().join("secrets.env");
    fs::write(&secrets_path, ENV).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    for args in [
        [
            "test-telegram",
            "--config",
            "config.toml",
            "--secrets-file",
            "secrets.env",
        ],
        [
            "test-telegram",
            "--secrets-file",
            "secrets.env",
            "--config",
            "config.toml",
        ],
    ] {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(dir.path()).env_clear();
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            let value = if var.eq_ignore_ascii_case("no_proxy") {
                "*"
            } else {
                "http://127.0.0.1:1"
            };
            cmd.env(var, value);
        }
        cmd.env("HTTPS_PROXY", format!("http://{trap_addr}"));
        let out = cmd.args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.starts_with("telegram=error reason=channel_unavailable duration_ms="),
            "неожиданный stderr: {stderr}"
        );
        for leaked in [
            "MARKER",
            "999888777",
            "127.0.0.1",
            &closed_port.to_string(),
            "api.telegram.org",
            "sendMessage",
        ] {
            assert!(!stderr.contains(leaked), "утечка '{leaked}' в: {stderr}");
        }
    }

    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "test-telegram не должен использовать прокси из окружения"
    );

    let bad = Command::new(BIN)
        .current_dir(dir.path())
        .env_clear()
        .args(["test-telegram", "--config", "config.toml"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("test-telegram"));
}

#[test]
fn check_modem_does_not_contact_telegram_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    proxy.set_nonblocking(true).unwrap();

    let modem = TcpListener::bind("127.0.0.1:0").unwrap();
    let modem_addr = modem.local_addr().unwrap();
    drop(modem);

    let dir = tempfile::tempdir().unwrap();
    let config = CONFIG
        .replace("modem.invalid", &modem_addr.to_string())
        .replace("proxy.invalid:1080", &proxy_addr.to_string());
    fs::write(dir.path().join("config.toml"), config).unwrap();

    let out = Command::new(BIN)
        .current_dir(dir.path())
        .env_clear()
        .args(["check-modem", "--config", "config.toml"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("modem=error "));
    assert_eq!(
        proxy.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "check-modem не должен обращаться к SOCKS5-прокси Telegram"
    );
}

#[test]
fn run_reports_invalid_configuration_as_safe_json_in_either_order() {
    for flags in [
        [
            "--config",
            "config.example.toml",
            "--secrets-file",
            "MARKER_missing",
        ],
        [
            "--secrets-file",
            "MARKER_missing",
            "--config",
            "config.example.toml",
        ],
    ] {
        let output = Command::new(BIN).arg("run").args(flags).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let log = String::from_utf8(output.stderr).unwrap();
        assert!(!log.contains("MARKER"));
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["config"], "invalid");
        assert_eq!(lines[0]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(lines.last().unwrap()["reason"], "configuration");
    }
}
