use modem_sms_forwarder::{Config, Secrets};
use std::{fs, process::Command};

const BIN: &str = env!("CARGO_BIN_EXE_modem-sms-forwarder");
const EXAMPLE_CONFIG: &str = include_str!("../config.example.toml");

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

#[test]
fn pbt_secrets_never_leak_markers_and_roundtrip_expose() {
    let mut rng = Rng(0x5EED_C0DE_1234_5678);

    // Граничные и случайные комбинации секретов: значения никогда не утекают в ошибки или Debug,
    // а валидные входы точно восстанавливаются через expose().
    let valid_tokens = ["1:a", "123456:MARKER_tok_A-1", "999999999999:z_0-9"];
    let valid_creds = ["a", "MARKER_u", "MARKER=with=equals", " value with spaces "];

    for step in 0..160 {
        let marker_tok = format!("TOK_SENTINEL_{step}");
        let marker_usr = format!("USR_SENTINEL_{step}");
        let marker_pwd = format!("PWD_SENTINEL_{step}");

        let make_valid = step % 3 == 0;
        if make_valid {
            let tok = format!("{}_{marker_tok}", rng.pick(&valid_tokens));
            let with_proxy = step % 2 == 0;
            let (raw, expected_creds) = if with_proxy {
                let u = if step % 6 == 0 {
                    // Граничная длина 1 байт.
                    "x".to_string()
                } else {
                    format!("{}_{marker_usr}", rng.pick(&valid_creds))
                };
                let p = if step % 6 == 0 {
                    "y".to_string()
                } else {
                    format!("{}_{marker_pwd}", rng.pick(&valid_creds))
                };
                let sep = if step % 4 == 0 { "\r\n" } else { "\n" };
                let text = format!(
                    "# comment{sep}TELEGRAM_BOT_TOKEN={tok}{sep}SOCKS5_USERNAME={u}{sep}SOCKS5_PASSWORD={p}{sep}"
                );
                (text, Some((u, p)))
            } else {
                (format!("TELEGRAM_BOT_TOKEN={tok}\n"), None)
            };

            let parsed = Secrets::parse(&raw).expect("валидные секреты должны приниматься");
            assert_eq!(parsed.telegram_bot_token.expose(), tok);
            match (&parsed.proxy_credentials, &expected_creds) {
                (Some(credentials), Some((eu, ep))) => {
                    assert_eq!(credentials.username.expose(), eu);
                    assert_eq!(credentials.password.expose(), ep);
                }
                (None, None) => {}
                _ => panic!("несовпадение наличия proxy_credentials"),
            }
            let debug = format!("{parsed:?}");
            assert!(
                !debug.contains(&marker_tok),
                "утечка токена в Debug: {debug}"
            );
            assert!(
                !debug.contains(&marker_usr),
                "утечка логина в Debug: {debug}"
            );
            assert!(
                !debug.contains(&marker_pwd),
                "утечка пароля в Debug: {debug}"
            );
        } else {
            let case = step % 5;
            let raw = match case {
                0 => {
                    let bad_tokens = [
                        marker_tok.clone(),
                        format!(":{marker_tok}"),
                        format!("12:{marker_tok} bad"),
                        format!("12:{marker_tok}\rX"),
                        format!("12:{marker_tok}!"),
                    ];
                    format!("TELEGRAM_BOT_TOKEN={}\n", rng.pick(&bad_tokens))
                }
                1 => {
                    format!("TELEGRAM_BOT_TOKEN=1:ok_{marker_tok}\nSOCKS5_USERNAME={marker_usr}\n")
                }
                2 => {
                    let bad_creds = [
                        String::new(),
                        format!("{marker_usr}\tbad"),
                        format!("{marker_usr}\0bad"),
                        format!("{marker_usr}{}", "x".repeat(256)),
                    ];
                    format!(
                        "TELEGRAM_BOT_TOKEN=1:ok_{marker_tok}\nSOCKS5_USERNAME={}\nSOCKS5_PASSWORD={marker_pwd}\n",
                        rng.pick(&bad_creds)
                    )
                }
                3 => format!(
                    "TELEGRAM_BOT_TOKEN=1:ok_{marker_tok}\nUNKNOWN_{marker_usr}={marker_pwd}\n"
                ),
                _ => format!(
                    "TELEGRAM_BOT_TOKEN=1:ok_{marker_tok}\nTELEGRAM_BOT_TOKEN=2:dup_{marker_pwd}\n"
                ),
            };
            let err = Secrets::parse(&raw).expect_err("невалидные секреты должны отклоняться");
            assert!(!err.contains(&marker_tok), "утечка токена в ошибке: {err}");
            assert!(!err.contains(&marker_usr), "утечка логина в ошибке: {err}");
            assert!(!err.contains(&marker_pwd), "утечка пароля в ошибке: {err}");
        }
    }
}

#[test]
fn pbt_config_numeric_boundaries_and_error_redaction() {
    let mut rng = Rng(0xA11C_E500_BEEF_9999);

    let chat_ids = [i64::MIN, -100, -1, 0, 1, 42, 5_000_000_000, i64::MAX];
    let fasts = [0u32, 1, 2, 30, 60, 61];
    let fulls = [0u32, 1, 2, 60, 300, 86_400, 86_401];
    let warns = [0u8, 1, 50, 90, 99, 100, 101];
    let full_pcts = [0u8, 1, 2, 50, 99, 100, 101];
    let outages = [0u32, 1, 120, 86_400, 86_401];

    // Явная проверка всех критических границ валидности (oracle-свойство).
    let must_pass = [
        (1i64, 1u32, 1u32, 1u8, 2u8, 1u32),
        (i64::MAX, 60, 60, 99, 100, 86_400),
        (5_000_000_000, 1, 86_400, 50, 51, 1),
    ];
    for (chat_id, fast, full, warn, mem_full, outage) in must_pass {
        let toml = format!(
            "[modem]\nbase_url = \"http://modem.invalid\"\nsim_suffix = \"0012\"\n\
             [telegram]\nchat_id = {chat_id}\nsocks5_proxy = \"socks5h://proxy.invalid:1080\"\n\
             [polling]\nfast_interval_secs = {fast}\nfull_sync_interval_secs = {full}\n\
             [monitoring]\nmemory_warn_percent = {warn}\nmemory_full_percent = {mem_full}\noutage_alert_delay_secs = {outage}\n"
        );
        Config::parse(&toml).unwrap_or_else(|e| panic!("ожидался успех для границ: {e}"));
    }

    for step in 0..250 {
        let chat_id = *rng.pick(&chat_ids);
        let fast = *rng.pick(&fasts);
        let full = *rng.pick(&fulls);
        let warn = *rng.pick(&warns);
        let mem_full = *rng.pick(&full_pcts);
        let outage = *rng.pick(&outages);

        let expected_ok = chat_id > 0
            && (1..=60).contains(&fast)
            && (1..=86_400).contains(&full)
            && fast <= full
            && (1..=100).contains(&warn)
            && (1..=100).contains(&mem_full)
            && warn < mem_full
            && (1..=86_400).contains(&outage);

        let toml = format!(
            "[modem]\nbase_url = \"http://modem.invalid\"\nsim_suffix = \"0012\"\n\
             [telegram]\nchat_id = {chat_id}\nsocks5_proxy = \"socks5h://proxy.invalid:1080\"\n\
             [polling]\nfast_interval_secs = {fast}\nfull_sync_interval_secs = {full}\n\
             [monitoring]\nmemory_warn_percent = {warn}\nmemory_full_percent = {mem_full}\noutage_alert_delay_secs = {outage}\n"
        );
        let res = Config::parse(&toml);
        assert_eq!(
            res.is_ok(),
            expected_ok,
            "step={step}: chat_id={chat_id}, fast={fast}, full={full}, warn={warn}, mem_full={mem_full}, outage={outage}, res={:?}",
            res.err()
        );
    }

    // Ошибки парсинга и валидации не должны отражать строковые значения из TOML.
    for (idx, field_line) in [
        "base_url = \"http://SECRET_VAL_0@modem.invalid\"",
        "sim_suffix = \"SECRET_VAL_1\"",
        "timezone = \"SECRET_VAL_2\"",
        "level = \"SECRET_VAL_3\"",
        "SECRET_VAL_4 = 123",
    ]
    .into_iter()
    .enumerate()
    {
        let marker = format!("SECRET_VAL_{idx}");
        let toml = format!("{EXAMPLE_CONFIG}\n[modem]\n{field_line}\n");
        let err = Config::parse(&toml).err().expect("ожидалась ошибка");
        assert!(!err.contains(&marker), "утечка значения в ошибке: {err}");
    }
}

#[test]
fn pbt_url_validation_rejects_opaque_hosts_and_trailing_colon() {
    let mut rng = Rng(0xD00D_F00D_CAFE_BABE);

    let bad_proxies = [
        "socks5h://bad%20host:1080",
        "socks5h://foo%2fbar:1080",
        "socks5h://[not-ipv6]:1080",
        "socks5h://proxy.invalid:",
        "socks5h://proxy.invalid:0",
        "socks5h://proxy.invalid:1080//",
        "socks5h://user:pass@proxy.invalid:1080",
        "SOCKS5H://proxy.invalid:1080",
        "socks5://proxy.invalid:1080",
    ];
    for proxy in bad_proxies {
        let toml = EXAMPLE_CONFIG.replace("socks5h://proxy.invalid:1080", proxy);
        let err = Config::parse(&toml)
            .err()
            .unwrap_or_else(|| panic!("прокси должен быть отклонён: {proxy}"));
        assert!(err.contains("telegram.socks5_proxy"), "{err}");
    }

    let bad_base_urls = [
        "http://modem.invalid:",
        "https://modem.invalid:/",
        "http://[::1]:",
        "HTTP://modem.invalid",
        "http://user:pass@modem.invalid",
        "http://modem.invalid:0",
        "http://modem.invalid/path?a=1",
        "http://modem.invalid/path#frag",
    ];
    for base_url in bad_base_urls {
        let toml = EXAMPLE_CONFIG.replace("http://modem.invalid", base_url);
        let err = Config::parse(&toml)
            .err()
            .unwrap_or_else(|| panic!("base_url должен быть отклонён: {base_url}"));
        assert!(err.contains("modem.base_url"), "{err}");
    }

    // Генеративный прогон комбинаций URL-компонентов для проверки инварианта запрета
    // реквизитов, запроса, фрагмента и неверных схем.
    let schemes = ["http", "https", "socks5h", "socks5", "ftp"];
    let hosts = ["modem.invalid", "127.0.0.1", "[::1]", "bad%20host"];
    let ports = ["", ":", ":0", ":80", ":1080", ":65535"];
    let tails = ["", "/", "/api", "?q=1", "#f"];
    let userinfos = ["", "u@", "u:p@"];

    for _ in 0..120 {
        let scheme = *rng.pick(&schemes);
        let userinfo = *rng.pick(&userinfos);
        let host = *rng.pick(&hosts);
        let port = *rng.pick(&ports);
        let tail = *rng.pick(&tails);
        let url = format!("{scheme}://{userinfo}{host}{port}{tail}");

        let proxy_toml = EXAMPLE_CONFIG.replace("socks5h://proxy.invalid:1080", &url);
        let proxy_ok = Config::parse(&proxy_toml).is_ok();
        let proxy_allowed = scheme == "socks5h"
            && userinfo.is_empty()
            && host != "bad%20host"
            && matches!(port, ":80" | ":1080" | ":65535")
            && matches!(tail, "" | "/");
        assert_eq!(
            proxy_ok, proxy_allowed,
            "неожиданный результат для proxy={url}"
        );

        let base_toml = EXAMPLE_CONFIG.replace("http://modem.invalid", &url);
        let base_ok = Config::parse(&base_toml).is_ok();
        let base_allowed = matches!(scheme, "http" | "https")
            && userinfo.is_empty()
            && host != "bad%20host"
            && !matches!(port, ":" | ":0")
            && !matches!(tail, "?q=1" | "#f");
        assert_eq!(
            base_ok, base_allowed,
            "неожиданный результат для base_url={url}"
        );
    }
}

#[test]
#[cfg(unix)]
fn secrets_load_rejects_fifo_with_0600_without_blocking() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("secrets.fifo");
    let status = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo должен быть доступен на Unix");
    assert!(status.success());
    fs::set_permissions(&fifo, fs::Permissions::from_mode(0o600)).unwrap();

    let err = Secrets::load(&fifo).expect_err("FIFO с правами 0600 должен отклоняться");
    assert!(
        err.contains("обычный файл") && err.contains("0600"),
        "ожидалась ошибка проверки типа файла, получено: {err}"
    );
}

#[test]
fn cli_check_config_accepts_reversed_flag_order() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let secrets_path = dir.path().join("secrets.env");
    fs::write(&config_path, EXAMPLE_CONFIG).unwrap();
    fs::write(&secrets_path, "TELEGRAM_BOT_TOKEN=123:example_only\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let out = Command::new(BIN)
        .current_dir(dir.path())
        .env_clear()
        .args([
            "check-config",
            "--secrets-file",
            "secrets.env",
            "--config",
            "config.toml",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "обратный порядок флагов должен работать, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK"));
    assert!(out.stderr.is_empty());
}
