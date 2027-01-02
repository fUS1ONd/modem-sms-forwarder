#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../examples/hilink_stand/mod.rs"]
mod hilink_stand;

use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use hilink_stand::{
    cli::run_with_stdin,
    generator::{self, Format},
    stand::{
        ControlRequest, ControlResponse, FORWARDER_LOG_NAME, LOCAL_SYNTHETIC_TOKEN, StandInstance,
        StandMode, StartOptions, cleanup_state_dir, send_control_request,
    },
};
use serde_json::Value;

fn args(items: &[&str]) -> Vec<std::ffi::OsString> {
    items.iter().map(std::ffi::OsString::from).collect()
}

fn unwrap_ok(resp: ControlResponse) -> Value {
    match resp {
        ControlResponse::Ok { data } => data,
        ControlResponse::Error { message } => panic!("unexpected error response: {message}"),
    }
}

fn recover_utf16_entities(payload: &Value) -> Vec<String> {
    let text = payload["text"].as_str().unwrap();
    let units: Vec<u16> = text.encode_utf16().collect();
    payload["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entity| {
            assert_eq!(entity["type"], "code");
            let offset = entity["offset"].as_u64().unwrap() as usize;
            let length = entity["length"].as_u64().unwrap() as usize;
            String::from_utf16(&units[offset..offset + length]).unwrap()
        })
        .collect()
}

fn assert_copy_buttons(payload: &Value, expected: &[&str]) {
    let keyboard = payload["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap();
    assert_eq!(keyboard.len(), expected.len());
    for (row, &value) in keyboard.iter().zip(expected) {
        let row = row.as_array().unwrap();
        assert_eq!(row.len(), 1);
        assert_eq!(row[0]["text"], format!("📋 Скопировать {value}"));
        assert_eq!(row[0]["copy_text"]["text"], value);
        assert!(row[0].get("callback_data").is_none());
    }
}

fn assert_plain_without_markup(payload: &Value) {
    assert!(payload.get("parse_mode").is_none());
    assert!(payload.get("entities").is_none());
    assert!(payload.get("reply_markup").is_none());
    assert_eq!(payload["link_preview_options"]["is_disabled"], true);
}

fn inject_text(state_dir: &std::path::Path, sender: &str, text: &str) {
    let mut stdin = Cursor::new(text.as_bytes());
    run_with_stdin(
        &args(&[
            "inject",
            "--stdin",
            "--sender",
            sender,
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut stdin,
    )
    .unwrap();
}

#[test]
fn stand_delivers_all_extended_formats_mixed_repeat_negative_and_no_leaks() {
    let state_dir = tempfile::Builder::new()
        .prefix("msf-codes-ext-")
        .tempdir()
        .unwrap()
        .keep();
    let opts = StartOptions {
        state_dir: state_dir.clone(),
        binary_path: PathBuf::from(env!("CARGO_BIN_EXE_modem-sms-forwarder")),
        chat_id: 42,
        sim_suffix: "0012".into(),
        fast_interval_secs: 1,
        timezone: "Europe/Moscow".into(),
        log_level: "info".into(),
        mode: StandMode::Local,
    };
    let mut stand = StandInstance::start(&opts).unwrap();
    let mut empty = Cursor::new(Vec::<u8>::new());

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let status = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
        if status["hilink_requests"]["sms_list"].as_u64().unwrap_or(0) >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    let scenarios: &[(&str, &str, &[&str], &[&str])] = &[
        // Google G- (выделяется и копируется только 6 цифр)
        (
            "Google",
            "G-012345 is your Google verification code.",
            &["012345"],
            &["012345"],
        ),
        // Дефисный 3-3 (выделяется с дефисом, копируется без дефиса)
        (
            "ExampleCloud",
            "Your code is 012-345",
            &["012-345"],
            &["012345"],
        ),
        // Буквенно-цифровой с сохранением регистра
        ("ExampleID", "Код входа: A7b9X2", &["A7b9X2"], &["A7b9X2"]),
        // WebOTP с доменом (в теле и в строке привязки)
        (
            "ExampleWeb",
            "Ваш код подтверждения: 123456.\n\n@example.com #123456",
            &["123456", "123456"],
            &["123456"],
        ),
        // Android SMS Retriever с <#> и 11-символьным хешем (хеш не выделяется)
        (
            "ExampleApp",
            "<#> Ваш код подтверждения VoltMail: 419283\nFA+9qCX9VSu",
            &["419283"],
            &["419283"],
        ),
        // Смесь 3-3 и слитного кода: 2 выделения, 1 кнопка
        (
            "ExampleMix",
            "🔐 Код входа 012-345 (без дефиса: 012345).",
            &["012-345", "012345"],
            &["012345"],
        ),
        // Несколько разных кодов, чувствительность к регистру и повтор
        (
            "ExampleMulti",
            "Код: 0042. Основной OTP: Ab12Cd. Резервный OTP: ab12cd. Повтор: Ab12Cd.",
            &["0042", "Ab12Cd", "ab12cd", "Ab12Cd"],
            &["0042", "Ab12Cd", "ab12cd"],
        ),
        // Отрицательный пример: без entities и reply_markup
        (
            "ExampleShop",
            "Оплата 1500 ₽ по карте *4321 за заказ №849201. Промокод SALE2026. https://example.invalid/order/123456",
            &[],
            &[],
        ),
    ];

    for &(sender, body, _, _) in scenarios {
        inject_text(&state_dir, sender, body);
    }

    // Дополнительно проверяем генератор по фиксированному seed для Google/hyphen/alnum.
    let seeded_google = generator::generate(Format::Google, Some(1), 777).unwrap();
    let expected_google_digits = seeded_google[0]
        .content
        .strip_prefix("G-")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    run_with_stdin(
        &args(&[
            "generate",
            "--format",
            "google",
            "--count",
            "1",
            "--seed",
            "777",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();

    let total_expected = scenarios.len() + 1;
    let out = run_with_stdin(
        &args(&[
            "messages",
            "--wait",
            &total_expected.to_string(),
            "--timeout-ms",
            "15000",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let msgs = parsed["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), total_expected);

    for (msg, &(sender, body, expected_subs, expected_btns)) in msgs.iter().zip(scenarios) {
        let p = &msg["payload"];
        let text = p["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("{sender} · SIM 0012\n"))
                && text.ends_with(&format!("\n\n{body}")),
            "unexpected text: {text:?}"
        );
        if expected_subs.is_empty() {
            assert_plain_without_markup(p);
        } else {
            assert!(p.get("parse_mode").is_none());
            assert_eq!(p["link_preview_options"]["is_disabled"], true);
            assert_eq!(recover_utf16_entities(p), expected_subs);
            assert_copy_buttons(p, expected_btns);
        }
    }

    let p_gen = &msgs[scenarios.len()]["payload"];
    assert!(p_gen.get("parse_mode").is_none());
    assert_eq!(p_gen["link_preview_options"]["is_disabled"], true);
    assert_eq!(
        recover_utf16_entities(p_gen),
        [expected_google_digits.as_str()]
    );
    assert_copy_buttons(p_gen, &[expected_google_digits.as_str()]);

    for req in parsed["socks5_requests"].as_array().unwrap() {
        assert_eq!(req["atyp"], 3);
        assert_eq!(req["domain"], "api.telegram.org");
        assert_eq!(req["port"], 443);
        assert_eq!(req["allowed"], true);
    }

    stand.stop();

    let log = fs::read_to_string(state_dir.join(FORWARDER_LOG_NAME)).unwrap();
    for secret in [
        "012345",
        "012-345",
        "A7b9X2",
        "123456",
        "419283",
        "FA+9qCX9VSu",
        "Ab12Cd",
        "ab12cd",
        "0042",
        "SALE2026",
        "849201",
        "Скопировать",
        "copy_text",
        LOCAL_SYNTHETIC_TOKEN,
        expected_google_digits.as_str(),
    ] {
        assert!(!log.contains(secret), "утечка {secret:?} в логе: {log}");
    }

    cleanup_state_dir(&state_dir).unwrap();
}

#[test]
fn stand_delivers_arbitrary_and_seeded_digital_codes_with_dedup_and_no_leaks() {
    let state_dir = tempfile::Builder::new()
        .prefix("msf-codes-")
        .tempdir()
        .unwrap()
        .keep();
    let opts = StartOptions {
        state_dir: state_dir.clone(),
        binary_path: PathBuf::from(env!("CARGO_BIN_EXE_modem-sms-forwarder")),
        chat_id: 42,
        sim_suffix: "0012".into(),
        fast_interval_secs: 1,
        timezone: "Europe/Moscow".into(),
        log_level: "info".into(),
        mode: StandMode::Local,
    };
    let mut stand = StandInstance::start(&opts).unwrap();
    let mut empty = Cursor::new(Vec::<u8>::new());

    // Ждём первичный опрос пустого виртуального ящика HiLink.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let status = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
        if status["hilink_requests"]["sms_list"].as_u64().unwrap_or(0) >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // 1. Произвольная SMS с эмодзи, шумом и повтором кода.
    let custom = "🔐 Карта *4321. Сумма 1500 ₽. Код: 0042. OTP: 123456. Повтор: 0042";
    let mut stdin_custom = Cursor::new(custom.as_bytes());
    run_with_stdin(
        &args(&[
            "inject",
            "--stdin",
            "--sender",
            "Код 999999 🚀",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut stdin_custom,
    )
    .unwrap();

    // 2. Воспроизводимая серия случайных цифровых кодов по фиксированному seed.
    let seed = 424242u64;
    let expected_series = generator::generate(Format::Digits, Some(3), seed).unwrap();
    let expected_codes: Vec<&str> = expected_series
        .iter()
        .map(|item| item.content.split_once(": ").unwrap().1)
        .collect();
    run_with_stdin(
        &args(&[
            "generate",
            "--format",
            "digits",
            "--count",
            "3",
            "--seed",
            "424242",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();

    // 3. Повторная подача одинакового текста (новый индекс HiLink → новая доставка).
    let mut stdin_repeat = Cursor::new(custom.as_bytes());
    run_with_stdin(
        &args(&[
            "inject",
            "--stdin",
            "--sender",
            "Код 999999 🚀",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut stdin_repeat,
    )
    .unwrap();

    let out = run_with_stdin(
        &args(&[
            "messages",
            "--wait",
            "5",
            "--timeout-ms",
            "10000",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]),
        &mut empty,
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let msgs = parsed["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 5);

    let p0 = &msgs[0]["payload"];
    let t0 = p0["text"].as_str().unwrap();
    assert!(
        t0.starts_with("Код 999999 🚀 · SIM 0012\n") && t0.ends_with(&format!("\n\n{custom}")),
        "unexpected text: {t0:?}"
    );
    assert!(p0.get("parse_mode").is_none());
    assert_eq!(p0["link_preview_options"]["is_disabled"], true);
    assert_eq!(recover_utf16_entities(p0), ["0042", "123456", "0042"]);
    assert_copy_buttons(p0, &["0042", "123456"]);

    for ((msg, expected_item), expected_code) in
        msgs[1..4].iter().zip(&expected_series).zip(&expected_codes)
    {
        let p = &msg["payload"];
        let text = p["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("{} · SIM 0012\n", expected_item.sender))
                && text.ends_with(&format!("\n\n{}", expected_item.content)),
            "unexpected text: {text:?}"
        );
        assert!(p.get("parse_mode").is_none());
        assert_eq!(p["link_preview_options"]["is_disabled"], true);
        assert_eq!(recover_utf16_entities(p), [*expected_code]);
        assert_copy_buttons(p, &[*expected_code]);
    }

    let p4 = &msgs[4]["payload"];
    let t4 = p4["text"].as_str().unwrap();
    assert!(
        t4.starts_with("Код 999999 🚀 · SIM 0012\n") && t4.ends_with(&format!("\n\n{custom}")),
        "unexpected text: {t4:?}"
    );
    assert!(p4.get("parse_mode").is_none());
    assert_eq!(p4["link_preview_options"]["is_disabled"], true);
    assert_eq!(recover_utf16_entities(p4), ["0042", "123456", "0042"]);
    assert_copy_buttons(p4, &["0042", "123456"]);

    // Повторные опросы без новых SMS не дублируют сообщения.
    let status_before =
        unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
    let polls_before = status_before["hilink_requests"]["sms_count"]
        .as_u64()
        .unwrap();
    let wait_poll = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_poll {
        let st = unwrap_ok(send_control_request(&state_dir, &ControlRequest::Status).unwrap());
        if st["hilink_requests"]["sms_count"].as_u64().unwrap() >= polls_before + 2 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let after = unwrap_ok(
        send_control_request(
            &state_dir,
            &ControlRequest::Messages {
                wait: None,
                timeout_ms: 1000,
            },
        )
        .unwrap(),
    );
    assert_eq!(after["count"], 5);

    // Весь трафик прошёл через локальный SOCKS5h.
    for req in parsed["socks5_requests"].as_array().unwrap() {
        assert_eq!(req["atyp"], 3);
        assert_eq!(req["domain"], "api.telegram.org");
        assert_eq!(req["port"], 443);
        assert_eq!(req["allowed"], true);
    }

    stand.stop();

    // В логе сервиса нет SMS, кодов, подписей кнопок и токена.
    let log = fs::read_to_string(state_dir.join(FORWARDER_LOG_NAME)).unwrap();
    for secret in [
        "0042",
        "123456",
        "Скопировать",
        "copy_text",
        LOCAL_SYNTHETIC_TOKEN,
    ] {
        assert!(!log.contains(secret), "утечка {secret:?} в логе: {log}");
    }
    for code in expected_codes {
        assert!(!log.contains(code), "утечка кода в логе: {log}");
    }

    cleanup_state_dir(&state_dir).unwrap();
}
