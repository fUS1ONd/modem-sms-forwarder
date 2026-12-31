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
