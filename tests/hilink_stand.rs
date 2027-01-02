#![forbid(unsafe_code)]

#[path = "../examples/hilink_stand/mod.rs"]
mod hilink_stand;

use std::{
    ffi::OsString,
    fs,
    io::Cursor,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use hilink_stand::{
    cli::run_with_stdin,
    generator::{self, Format, MAX_GENERATE_COUNT},
    stand::{
        CA_FILE_NAME, CONFIG_FILE_NAME, CONTROL_SOCKET_NAME, ControlRequest, ControlResponse,
        FORWARDER_LOG_NAME, LOCAL_SYNTHETIC_TOKEN, SECRETS_FILE_NAME, StandInstance, StandMode,
        StartOptions, cleanup_state_dir, send_control_request, write_private_file,
    },
};
use serde_json::Value;

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn temp_state_dir(prefix: &str) -> PathBuf {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .unwrap()
        .keep()
}

fn unwrap_ok(resp: ControlResponse) -> Value {
    match resp {
        ControlResponse::Ok { data } => data,
        ControlResponse::Error { message } => panic!("unexpected error response: {message}"),
    }
}

fn local_options(state_dir: PathBuf) -> StartOptions {
    StartOptions {
        state_dir,
        binary_path: PathBuf::from(env!("CARGO_BIN_EXE_modem-sms-forwarder")),
        chat_id: 42,
        sim_suffix: "0012".into(),
        fast_interval_secs: 1,
        timezone: "Europe/Moscow".into(),
        log_level: "info".into(),
        mode: StandMode::Local,
    }
}

fn wait_for_hilink_poll(state_dir: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let status = unwrap_ok(send_control_request(state_dir, &ControlRequest::Status).unwrap());
        if status["hilink_requests"]["sms_list"].as_u64().unwrap_or(0) >= 1
            && status["hilink_requests"]["status"].as_u64().unwrap_or(0) >= 1
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timeout waiting for initial HiLink poll");
}

#[test]
fn end_to_end_inject_unicode_repeat_reset_and_no_log_leaks() {
    let state_dir = temp_state_dir("msf-e2e-");
    let mut stand = StandInstance::start(&local_options(state_dir.clone())).unwrap();

    // Проверяем приватные права каталога и сгенерированных файлов.
    assert_eq!(
        fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for file in [
        CONFIG_FILE_NAME,
        SECRETS_FILE_NAME,
        CA_FILE_NAME,
        FORWARDER_LOG_NAME,
    ] {
        let path = state_dir.join(file);
        assert!(path.is_file(), "missing file {}", path.display());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "file {} must have 0600 permissions",
            path.display()
        );
    }
    assert_eq!(
        fs::metadata(state_dir.join(CONTROL_SOCKET_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    wait_for_hilink_poll(&state_dir, Duration::from_secs(5));

    let unicode_body = "  Код: 0042 🚀\nСтрока <tag attr=\"1\"> & 'quote'\n  конец  ";
    let mut stdin = Cursor::new(unicode_body.as_bytes());
    let inject_out = run_with_stdin(
        &args(&[
            "inject",
            "--stdin",
            "--sender",
            "ExampleBank",
            "--date",
            "2026-06-15T09:34:56Z",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut stdin,
    )
    .unwrap();
    let inject_json: Value = serde_json::from_str(&inject_out).unwrap();
    assert_eq!(inject_json["index"], 1);
    assert!(!inject_out.contains("0042"));
    assert!(!inject_out.contains("<tag"));

    // Подаём второе SMS через файл с пробелами, переносами и XML-символами.
    let msg_file = state_dir.join("incoming.txt");
    let file_body = "G-012345 & <alert>\r\nстрока 2";
    fs::write(&msg_file, file_body).unwrap();
    let mut empty = Cursor::new(b"" as &[u8]);
    let inject_file_out = run_with_stdin(
        &args(&[
            "inject",
            "--file",
            msg_file.to_str().unwrap(),
            "--sender",
            "Google",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();
    let inject_file_json: Value = serde_json::from_str(&inject_file_out).unwrap();
    assert_eq!(inject_file_json["index"], 2);
    assert!(!inject_file_out.contains("012345"));

    let out = run_with_stdin(
        &args(&[
            "messages",
            "--wait",
            "2",
            "--timeout-ms",
            "8000",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["count"], 2);

    let msgs = parsed["messages"].as_array().unwrap();
    assert_eq!(msgs[0]["path"], "/bot<REDACTED>/sendMessage");
    assert_eq!(msgs[0]["chat_id"], 42);
    assert_eq!(msgs[0]["link_preview_options"]["is_disabled"], true);
    assert!(msgs[0]["payload"].is_object());
    assert!(msgs[0]["payload"].get("parse_mode").is_none());
    let text0 = msgs[0]["text"].as_str().unwrap();
    assert!(text0.starts_with(unicode_body));
    assert!(text0.ends_with("\n\nExampleBank · SIM 0012\n15.06.2026 12:34:56 МСК"));
    assert!(!out.contains(LOCAL_SYNTHETIC_TOKEN));

    let text1 = msgs[1]["text"].as_str().unwrap();
    assert!(text1.starts_with(file_body));
    assert!(text1.contains("\n\nGoogle · SIM 0012\n"));

    // Проверяем, что весь трафик в Telegram прошёл через локальный SOCKS5h по доменному имени.
    let socks = parsed["socks5_requests"].as_array().unwrap();
    assert!(!socks.is_empty());
    assert!(socks.iter().all(|r| {
        r["domain"] == "api.telegram.org"
            && r["port"] == 443
            && r["atyp"] == 3
            && r["allowed"] == true
    }));

    // Повторные опросы без новых SMS не создают дубликатов.
    let sms_count_before = unwrap_ok(
        send_control_request(&state_dir, &ControlRequest::Status).unwrap(),
    )["hilink_requests"]["sms_count"]
        .as_u64()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let cur = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap())
            ["hilink_requests"]["sms_count"]
            .as_u64()
            .unwrap();
        if cur >= sms_count_before + 2 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let after_poll: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&["messages", "--state-dir", state_dir.to_str().unwrap()]),
            &mut empty,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(after_poll["count"], 2);

    // Повторная подача того же текста создаёт новую SMS с новым Index и доставляется повторно.
    let mut stdin_dup = Cursor::new(unicode_body.as_bytes());
    let dup_json: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&[
                "inject",
                "--stdin",
                "--sender",
                "ExampleBank",
                "--date",
                "2026-06-15T09:34:56Z",
                "--state-dir",
                state_dir.to_str().unwrap(),
            ]),
            &mut stdin_dup,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(dup_json["index"], 3);

    let after_dup: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&[
                "messages",
                "--wait",
                "3",
                "--timeout-ms",
                "6000",
                "--state-dir",
                state_dir.to_str().unwrap(),
            ]),
            &mut empty,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(after_dup["count"], 3);
    assert!(
        after_dup["messages"][2]["text"]
            .as_str()
            .unwrap()
            .starts_with(unicode_body)
    );

    // Сбрасываем виртуальный ящик и проверяем, что следующая SMS гарантированно доставляется.
    let reset_json: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&["reset", "--state-dir", state_dir.to_str().unwrap()]),
            &mut empty,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(reset_json["cleared_inbox"], 3);
    assert_eq!(reset_json["cleared_messages"], 3);

    // Дождёмся наблюдения пустого ящика сервисом, затем подадим SMS с тем же текстом.
    thread::sleep(Duration::from_millis(1200));
    let mut stdin_post_reset = Cursor::new(unicode_body.as_bytes());
    let post_reset_inj: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&[
                "inject",
                "--stdin",
                "--sender",
                "ExampleBank",
                "--date",
                "2026-06-15T09:34:56Z",
                "--state-dir",
                state_dir.to_str().unwrap(),
            ]),
            &mut stdin_post_reset,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(post_reset_inj["index"], 4);

    let after_reset: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&[
                "messages",
                "--wait",
                "1",
                "--timeout-ms",
                "6000",
                "--state-dir",
                state_dir.to_str().unwrap(),
            ]),
            &mut empty,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(after_reset["count"], 1);
    assert!(
        after_reset["messages"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(unicode_body)
    );

    // Проверяем, что стенд действительно провёл сервис через все 4 API HiLink.
    let status = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
    assert!(status["hilink_requests"]["ses_tok_info"].as_u64().unwrap() >= 1);
    assert!(status["hilink_requests"]["status"].as_u64().unwrap() >= 1);
    assert!(status["hilink_requests"]["sms_count"].as_u64().unwrap() >= 1);
    assert!(status["hilink_requests"]["sms_list"].as_u64().unwrap() >= 1);

    // Проверяем отсутствие утечек содержимого SMS, кодов и токенов в журнале сервиса.
    let forwarder_log = fs::read_to_string(state_dir.join(FORWARDER_LOG_NAME)).unwrap();
    assert!(!forwarder_log.is_empty());
    for needle in [
        "0042",
        "012345",
        "<tag",
        "строка 2",
        "ExampleBank",
        "Google",
        LOCAL_SYNTHETIC_TOKEN,
        "stand_synthetic_token_only",
        "sendMessage",
    ] {
        assert!(
            !forwarder_log.contains(needle),
            "forwarder log leaked {needle:?}: {forwarder_log}"
        );
    }

    stand.stop();
    assert!(!state_dir.join(CONTROL_SOCKET_NAME).exists());
    cleanup_state_dir(&state_dir).unwrap();
    assert!(!state_dir.exists());
}

#[test]
fn generator_is_deterministic_covers_all_formats_and_enforces_limit() {
    let first = generator::generate(Format::All, None, 2026).unwrap();
    let second = generator::generate(Format::All, None, 2026).unwrap();
    let different = generator::generate(Format::All, None, 2027).unwrap();
    assert_eq!(first, second);
    assert_ne!(first, different);

    let formats: Vec<&str> = first.iter().map(|i| i.format.as_str()).collect();
    for required in [
        "digits4",
        "digits5",
        "digits6",
        "digits7",
        "digits8",
        "google",
        "hyphen",
        "alphanumeric",
        "multi",
        "repeat",
        "negative",
    ] {
        assert!(formats.contains(&required), "missing format {required}");
    }

    // Проверяем ведущие нули в серии digits.
    let digits = generator::generate(Format::Digits, Some(10), 77).unwrap();
    assert_eq!(digits.len(), 10);
    assert!(digits.iter().all(|i| i.content.contains(": 0")));

    // Проверяем Google G-, 3-3 через дефис и буквенно-цифровой формат.
    let google = generator::generate(Format::Google, Some(1), 5).unwrap();
    assert!(google[0].content.starts_with("G-"));

    let hyphen = generator::generate(Format::Hyphen, Some(1), 5).unwrap();
    let hyphen_token = hyphen[0].content.split_whitespace().last().unwrap();
    assert_eq!(hyphen_token.len(), 7);
    assert_eq!(hyphen_token.as_bytes()[3], b'-');

    let alnum = generator::generate(Format::Alphanumeric, Some(10), 9).unwrap();
    for item in &alnum {
        let token = item.content.split_whitespace().last().unwrap();
        assert!((4..=10).contains(&token.len()));
        assert!(token.bytes().any(|b| b.is_ascii_uppercase()));
        assert!(token.bytes().any(|b| b.is_ascii_lowercase()));
        assert!(token.bytes().any(|b| b.is_ascii_digit()));
    }

    // multi содержит три кода, repeat содержит один код дважды, negative — суммы/карту/заказ/дату/телефон/URL.
    let multi = generator::generate(Format::Multi, Some(1), 11).unwrap();
    assert!(multi[0].content.contains("Код 1:"));
    assert!(multi[0].content.contains("Второй OTP:"));
    assert!(multi[0].content.contains("Код подтверждения:"));

    let repeat = generator::generate(Format::Repeat, Some(1), 12).unwrap();
    let parts: Vec<&str> = repeat[0].content.split(':').collect();
    assert_eq!(parts.len(), 3);
    let code_a = parts[1].split('.').next().unwrap().trim();
    let code_b = parts[2].split('.').next().unwrap().trim();
    assert_eq!(code_a, code_b);

    let negative = generator::generate(Format::Negative, Some(1), 13).unwrap();
    for marker in [
        "₽",
        "карте *",
        "заказ №",
        "Дата ",
        "+7 (",
        "https://example.invalid/order/",
    ] {
        assert!(negative[0].content.contains(marker));
    }

    // Ограничения на count.
    assert!(generator::generate(Format::Digits6, Some(0), 1).is_err());
    assert!(generator::generate(Format::Digits6, Some(MAX_GENERATE_COUNT + 1), 1).is_err());
    assert_eq!(
        generator::generate(Format::Digits6, Some(MAX_GENERATE_COUNT), 1)
            .unwrap()
            .len(),
        MAX_GENERATE_COUNT
    );

    // Команда generate в работающий стенд не печатает тексты/коды в stdout.
    let state_dir = temp_state_dir("msf-gen-");
    let mut stand = StandInstance::start(&local_options(state_dir.clone())).unwrap();
    let mut empty = Cursor::new(b"" as &[u8]);
    let gen_out = run_with_stdin(
        &args(&[
            "generate",
            "--format",
            "google",
            "--count",
            "2",
            "--seed",
            "42",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();
    assert!(!gen_out.contains("G-"));
    let expected = generator::generate(Format::Google, Some(2), 42).unwrap();
    let captured: Value = serde_json::from_str(
        &run_with_stdin(
            &args(&[
                "messages",
                "--wait",
                "2",
                "--timeout-ms",
                "8000",
                "--state-dir",
                state_dir.to_str().unwrap(),
            ]),
            &mut empty,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(captured["count"], 2);
    for (idx, item) in expected.iter().enumerate() {
        assert!(
            captured["messages"][idx]["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{}\n\n", item.content))
        );
    }

    stand.stop();
    cleanup_state_dir(&state_dir).unwrap();
}

#[test]
fn real_telegram_mode_validates_explicit_flags_and_rejects_bad_proxy() {
    let state_dir = temp_state_dir("msf-real-");
    let secrets_path = state_dir.join("real.env");
    write_private_file(&secrets_path, b"TELEGRAM_BOT_TOKEN=123456:synthetic_only\n").unwrap();
    let bin = env!("CARGO_BIN_EXE_modem-sms-forwarder");
    let mut empty = Cursor::new(b"" as &[u8]);

    // Отсутствуют обязательные параметры в режиме --real-telegram.
    assert!(
        run_with_stdin(
            &args(&[
                "start",
                "--real-telegram",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin
            ]),
            &mut empty,
        )
        .is_err()
    );
    assert!(
        run_with_stdin(
            &args(&[
                "start",
                "--real-telegram",
                "--chat-id",
                "123",
                "--secrets-file",
                secrets_path.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin,
            ]),
            &mut empty,
        )
        .is_err()
    );
    assert!(
        run_with_stdin(
            &args(&[
                "start",
                "--real-telegram",
                "--chat-id",
                "123",
                "--socks5-proxy",
                "socks5h://127.0.0.1:1080",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin,
            ]),
            &mut empty,
        )
        .is_err()
    );

    // Прямые, HTTP, socks5 (без h), URL с реквизитами/путём/нулевым портом отклоняются.
    for bad_proxy in [
        "direct://",
        "http://127.0.0.1:8080",
        "socks5://127.0.0.1:1080",
        "socks5h://user:pass@127.0.0.1:1080",
        "socks5h://127.0.0.1:0",
        "socks5h://127.0.0.1",
        "socks5h://127.0.0.1:1080/path",
        "socks5h://127.0.0.1:1080?x=1",
    ] {
        let err = run_with_stdin(
            &args(&[
                "start",
                "--real-telegram",
                "--chat-id",
                "123",
                "--socks5-proxy",
                bad_proxy,
                "--secrets-file",
                secrets_path.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin,
            ]),
            &mut empty,
        )
        .unwrap_err();
        assert!(
            err.contains("socks5"),
            "unexpected error for {bad_proxy}: {err}"
        );
    }

    // Нельзя передавать --secrets-file или --socks5-proxy в локальный режим.
    assert!(
        run_with_stdin(
            &args(&[
                "start",
                "--socks5-proxy",
                "socks5h://127.0.0.1:1080",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin,
            ]),
            &mut empty,
        )
        .is_err()
    );
    assert!(
        run_with_stdin(
            &args(&[
                "start",
                "--secrets-file",
                secrets_path.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin",
                bin,
            ]),
            &mut empty,
        )
        .is_err()
    );

    // В режиме --real-telegram запрещён перехват messages, но сам стенд использует виртуальный HiLink и не создаёт ca.pem / копию secrets.env.
    let opts = StartOptions {
        state_dir: state_dir.clone(),
        binary_path: PathBuf::from(bin),
        chat_id: 123,
        sim_suffix: "0012".into(),
        fast_interval_secs: 60,
        timezone: "Europe/Moscow".into(),
        log_level: "info".into(),
        mode: StandMode::RealTelegram {
            // Заведомо закрытый локальный порт: проверяем запуск без реальных сетевых отправок.
            socks5_proxy: "socks5h://127.0.0.1:1".into(),
            secrets_file: secrets_path.clone(),
        },
    };
    let mut stand = StandInstance::start(&opts).unwrap();
    assert!(!state_dir.join(CA_FILE_NAME).exists());
    assert!(!state_dir.join(SECRETS_FILE_NAME).exists());
    let status = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
    assert_eq!(status["mode"], "real_telegram");
    assert!(
        status["hilink_url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert!(status.get("captured_messages").is_none());
    assert_eq!(status["inbox_count"], 0);

    let err = run_with_stdin(
        &args(&["messages", "--state-dir", state_dir.to_str().unwrap()]),
        &mut empty,
    )
    .unwrap_err();
    assert!(err.contains("--real-telegram"));

    stand.stop();
    cleanup_state_dir(&state_dir).unwrap();
}

#[test]
fn inject_validates_source_and_sender() {
    let mut empty = Cursor::new(b"" as &[u8]);
    assert!(run_with_stdin(&args(&["inject"]), &mut empty).is_err());
    assert!(run_with_stdin(&args(&["inject", "--stdin", "--file", "a.txt"]), &mut empty,).is_err());
    assert!(run_with_stdin(&args(&["inject", "--stdin", "--sender", "   "]), &mut empty,).is_err());
}
