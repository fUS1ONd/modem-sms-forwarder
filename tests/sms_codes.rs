#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "support/sms_codes_corpus.rs"]
mod corpus;

use corpus::{CorpusCase, CorpusFile, CorpusMatch};
use modem_sms_forwarder::sms_codes::{self, CodeMatch, Extraction};

fn load_main_corpus() -> CorpusFile {
    let raw = include_str!("fixtures/sms_codes/corpus.json");
    let file: CorpusFile = serde_json::from_str(raw).expect("valid main corpus JSON");
    assert_eq!(file.split, "main");
    file
}

fn is_pure_digital_match(text: &str, m: &CorpusMatch) -> bool {
    let is_digits = !m.substring.is_empty()
        && m.substring.bytes().all(|b| b.is_ascii_digit())
        && m.copy_value == m.substring;
    if !is_digits {
        return false;
    }
    let before = &text[..m.byte_start];
    if before.ends_with("G-") {
        return false;
    }
    if before.ends_with('#') {
        return false;
    }
    true
}

fn is_pure_digital_case(case: &CorpusCase) -> bool {
    !case.matches.is_empty()
        && case
            .matches
            .iter()
            .all(|m| is_pure_digital_match(&case.text, m))
}

fn actual_tuples(body: &str, ext: &Extraction) -> Vec<(usize, usize, String, String)> {
    ext.matches
        .iter()
        .map(|m| {
            (
                m.byte_start,
                m.byte_end,
                body[m.byte_start..m.byte_end].to_owned(),
                m.copy_value.clone(),
            )
        })
        .collect()
}

fn expected_tuples(case: &CorpusCase) -> Vec<(usize, usize, String, String)> {
    case.matches
        .iter()
        .map(|m| {
            (
                m.byte_start,
                m.byte_end,
                m.substring.clone(),
                m.copy_value.clone(),
            )
        })
        .collect()
}

#[test]
fn main_corpus_digital_cases_match_exactly() {
    let corpus = load_main_corpus();
    let mut failures = Vec::new();
    let mut checked = 0usize;

    for case in &corpus.cases {
        let should_exact_match = match case.category.as_str() {
            "digital" => true,
            "banking_with_noise" | "multi_or_repeat" => is_pure_digital_case(case),
            _ => false,
        };
        if !should_exact_match {
            continue;
        }
        checked += 1;
        let ext = sms_codes::extract(&case.text);
        let got = actual_tuples(&case.text, &ext);
        let exp = expected_tuples(case);
        if got != exp || ext.buttons != case.expected_buttons {
            failures.push(format!(
                "{} [{}]: got={got:?} btns={:?} expected={exp:?} exp_btns={:?}",
                case.id, case.category, ext.buttons, case.expected_buttons
            ));
        }
    }

    assert!(
        checked >= 90,
        "expected >= 90 pure digital cases, got {checked}"
    );
    assert!(
        failures.is_empty(),
        "digital corpus failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn main_corpus_negative_and_unsupported_formats_have_no_false_or_partial_matches() {
    let corpus = load_main_corpus();
    let mut failures = Vec::new();

    for case in &corpus.cases {
        let must_be_empty = match case.category.as_str() {
            "negative" | "google_and_delimited" | "alphanumeric" => true,
            "banking_with_noise" => !is_pure_digital_case(case),
            _ => false,
        };
        if !must_be_empty {
            continue;
        }
        let ext = sms_codes::extract(&case.text);
        if !ext.matches.is_empty() || !ext.buttons.is_empty() {
            failures.push(format!(
                "{} [{}]: unexpected matches={:?}",
                case.id,
                case.category,
                actual_tuples(&case.text, &ext)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "negative/unsupported corpus failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn main_corpus_mixed_cases_never_extract_partial_or_noise_matches() {
    let corpus = load_main_corpus();
    let mut failures = Vec::new();

    for case in &corpus.cases {
        let is_mixed = matches!(
            case.category.as_str(),
            "multi_or_repeat" | "webotp_android_intl"
        ) && !is_pure_digital_case(case);
        if !is_mixed {
            continue;
        }
        let allowed: Vec<(usize, usize, String, String)> = case
            .matches
            .iter()
            .filter(|m| is_pure_digital_match(&case.text, m))
            .map(|m| {
                (
                    m.byte_start,
                    m.byte_end,
                    m.substring.clone(),
                    m.copy_value.clone(),
                )
            })
            .collect();
        let ext = sms_codes::extract(&case.text);
        let got = actual_tuples(&case.text, &ext);
        for item in &got {
            if !allowed.contains(item) {
                failures.push(format!(
                    "{} [{}]: disallowed match={item:?}, allowed={allowed:?}",
                    case.id, case.category
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "mixed corpus failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn build_markup_rejects_invalid_invariants_and_computes_utf16_with_surrogates() {
    let header = "Bank 🚀 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n";
    let body = "🔑 Код: 0042. Повтор: 0042. OTP: 123456";
    let full = format!("{header}{body}");

    let first_0042 = body.find("0042").unwrap();
    let second_0042 = body.rfind("0042").unwrap();
    let pos_123456 = body.find("123456").unwrap();

    let ext = Extraction {
        matches: vec![
            CodeMatch {
                byte_start: first_0042,
                byte_end: first_0042 + 4,
                copy_value: "0042".into(),
            },
            CodeMatch {
                byte_start: second_0042,
                byte_end: second_0042 + 4,
                copy_value: "0042".into(),
            },
            CodeMatch {
                byte_start: pos_123456,
                byte_end: pos_123456 + 6,
                copy_value: "123456".into(),
            },
        ],
        buttons: vec!["0042".into(), "123456".into()],
    };

    let markup = sms_codes::build_markup(&full, header.len(), body, &ext).unwrap();
    assert_eq!(markup.copy_buttons, vec!["0042", "123456"]);
    assert_eq!(markup.entities.len(), 3);

    // Независимое восстановление по UTF-16 единицам итогового текста.
    let utf16: Vec<u16> = full.encode_utf16().collect();
    let recovered: Vec<String> = markup
        .entities
        .iter()
        .map(|e| String::from_utf16(&utf16[e.offset..e.offset + e.length]).unwrap())
        .collect();
    assert_eq!(recovered, vec!["0042", "0042", "123456"]);

    // Несовпадающий offset тела, разрыв UTF-8, перекрытие и неверные кнопки отвергаются.
    assert!(sms_codes::build_markup(&full, header.len() + 1, body, &ext).is_none());
    let overlapping = Extraction {
        matches: vec![
            CodeMatch {
                byte_start: first_0042,
                byte_end: first_0042 + 4,
                copy_value: "0042".into(),
            },
            CodeMatch {
                byte_start: first_0042 + 2,
                byte_end: first_0042 + 4,
                copy_value: "42".into(),
            },
        ],
        buttons: vec!["0042".into(), "42".into()],
    };
    assert!(sms_codes::build_markup(&full, header.len(), body, &overlapping).is_none());

    let bad_utf8 = Extraction {
        matches: vec![CodeMatch {
            byte_start: 1,
            byte_end: 4,
            copy_value: "x".into(),
        }],
        buttons: vec!["x".into()],
    };
    assert!(sms_codes::build_markup(&full, header.len(), body, &bad_utf8).is_none());

    let bad_buttons = Extraction {
        matches: ext.matches.clone(),
        buttons: vec!["123456".into(), "0042".into()],
    };
    assert!(sms_codes::build_markup(&full, header.len(), body, &bad_buttons).is_none());
    assert!(sms_codes::build_markup(&full, header.len(), body, &Extraction::default()).is_none());
}

#[test]
fn handles_tricky_digital_boundaries_and_noise_collisions() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        // Разделители HTML/Markdown, CRLF, NBSP и отсутствие пробела у длинного тире.
        ("Ваш код: <b>0042</b>\r\nНе делитесь", &["0042"], &["0042"]),
        ("OTP: `123456`", &["123456"], &["123456"]),
        ("482910—ваш код входа", &["482910"], &["482910"]),
        ("Код:\u{00a0}009876", &["009876"], &["009876"]),
        ("Карта *4321. 5678 — ваш код", &["5678"], &["5678"]),
        // Постороннее число, совпадающее с кодом, не должно выделяться как повтор.
        ("Сумма 5678 ₽. Код: 5678", &["5678"], &["5678"]),
        ("Карта *4321. Код: 4321", &["4321"], &["4321"]),
        ("Заказ №123456. Код: 123456", &["123456"], &["123456"]),
        // Шумовые фразы рядом со словом «код» / «заказ» / «промо».
        ("Ваш промо-код: 123456", &[], &[]),
        ("Discount code: 654321", &[], &[]),
        (
            "Код подтверждения: 048291, не путайте с заказом 123456",
            &["048291"],
            &["048291"],
        ),
        (
            "Код: 012345. Баланс: 4500. Сумма: 1200",
            &["012345"],
            &["012345"],
        ),
        ("G-012345 is your Google verification code", &[], &[]),
        ("Your code is 012-345", &[], &[]),
        ("Ваш код: 1234-5678", &[], &[]),
        ("Код входа: A7b9X2", &[], &[]),
        ("Код: 123456789", &[], &[]),
        ("Код: 123", &[], &[]),
        ("   \r\n\t0007\r\n  ", &["0007"], &["0007"]),
        ("00001234", &["00001234"], &["00001234"]),
        ("Код подтверждения за 012345", &["012345"], &["012345"]),
        ("Код-пароль: 0942", &["0942"], &["0942"]),
        ("Код-подтверждение: 881122", &["881122"], &["881122"]),
        (
            "Код подтверждения: 482910. Служба поддержки 88005550100.",
            &["482910"],
            &["482910"],
        ),
        (
            "Покупка 1500.00 RUB. Код операции: 0091",
            &["0091"],
            &["0091"],
        ),
        ("Код: 5678\nСумма перевода 1500", &["5678"], &["5678"]),
        ("Код: 5678, сумма операции 1500", &["5678"], &["5678"]),
        ("Код: 5678\nОстаток на счете: 15000", &["5678"], &["5678"]),
        (
            "Код: 1234. Повтор: 1234. OTP: 5678. Снова: 1234",
            &["1234", "1234", "5678", "1234"],
            &["1234", "5678"],
        ),
    ];

    for &(text, expected_subs, expected_btns) in cases {
        let ext = sms_codes::extract(text);
        let got_subs: Vec<&str> = ext.matches.iter().map(|m| m.slice(text).unwrap()).collect();
        assert_eq!(got_subs, expected_subs, "text={text:?}");
        assert_eq!(ext.buttons, expected_btns, "text={text:?}");
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn digits(&mut self, len: usize) -> String {
        (0..len)
            .map(|_| char::from(b'0' + (self.next_u64() % 10) as u8))
            .collect()
    }
}

fn assert_extraction_and_markup_invariants(header: &str, body: &str) {
    let ext = sms_codes::extract(body);
    let ext_repeat = sms_codes::extract(body);
    assert_eq!(ext, ext_repeat, "детерминированность нарушена для {body:?}");

    let mut prev_end = 0usize;
    let mut expected_btns = Vec::new();
    for m in &ext.matches {
        assert!(
            m.byte_start >= prev_end,
            "перекрытие или неверный порядок: {body:?}"
        );
        assert!(
            m.byte_start < m.byte_end && m.byte_end <= body.len(),
            "границы: {body:?}"
        );
        assert!(body.is_char_boundary(m.byte_start) && body.is_char_boundary(m.byte_end));
        let sub = &body[m.byte_start..m.byte_end];
        assert!(!sub.is_empty() && !m.copy_value.is_empty());
        assert!(
            (4..=8).contains(&sub.len()) && sub.bytes().all(|b| b.is_ascii_digit()),
            "недопустимый цифровой фрагмент {sub:?} в {body:?}"
        );
        assert_eq!(m.copy_value, sub);
        if !expected_btns.contains(&m.copy_value) {
            expected_btns.push(m.copy_value.clone());
        }
        prev_end = m.byte_end;
    }
    assert_eq!(
        ext.buttons, expected_btns,
        "кнопки не соответствуют выделениям: {body:?}"
    );

    let full = format!("{header}{body}");
    let markup = sms_codes::build_markup(&full, header.len(), body, &ext);
    if ext.matches.is_empty() {
        assert!(markup.is_none());
        return;
    }
    let markup = markup.expect("валидное оформление для непустого извлечения");
    assert_eq!(markup.entities.len(), ext.matches.len());
    assert_eq!(markup.copy_buttons, ext.buttons);

    let full_utf16: Vec<u16> = full.encode_utf16().collect();
    let mut prev_u16_end = 0usize;
    for (entity, m) in markup.entities.iter().zip(&ext.matches) {
        assert!(entity.length > 0);
        assert!(entity.offset >= prev_u16_end);
        let recovered =
            String::from_utf16(&full_utf16[entity.offset..entity.offset + entity.length])
                .expect("UTF-16 диапазон не должен разрывать суррогатную пару");
        assert_eq!(recovered, &body[m.byte_start..m.byte_end]);
        prev_u16_end = entity.offset + entity.length;
    }
}

#[test]
fn property_based_invariants_across_unicode_emoji_markup_and_repeats() {
    let mut rng = SplitMix64(0x5eed_0033_2027_0001);
    let headers = [
        "Bank · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
        "🚀 Тест 123456 · SIM 0012\nобнаружено 01.03.2026 13:00:00 МСК\n\n",
        "🔑 Код: 999999 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
    ];
    let prefixes = [
        "",
        "🔐 ",
        "  \r\n",
        "<b>Привет</b> 🚀\n",
        "Карта *4321. Сумма 1500,50 ₽. Дата 12.05.2026 14:30. ",
        "Заказ №849201 на https://example.org/order/123456. ",
        "Поддержка +79000000000 и 8-800-555-0100. ",
        "<i>Markdown_test</i> [x](https://example.com) ",
    ];
    let labels = [
        "Ваш код подтверждения: ",
        "Код входа ",
        "Одноразовый пароль: ",
        "OTP: ",
        "Your verification code is ",
        "Security code — ",
        "Enter code ",
    ];
    let wrappers = [
        ("", ""),
        ("(", ")"),
        ("[", "]"),
        ("<b>", "</b>"),
        ("`", "`"),
        ("\"", "\""),
    ];
    let suffixes = [
        "",
        ".",
        " ✅",
        " — никому не сообщайте!",
        "\nНе передавайте <b>его</b> & <другим>.",
        " · Баланс 4500 ₽ · https://example.org/a/654321",
        "\u{00a0}🔥",
    ];

    for _ in 0..400 {
        let header = headers[rng.range(headers.len())];
        let p = prefixes[rng.range(prefixes.len())];
        let l1 = labels[rng.range(labels.len())];
        let (wl1, wr1) = wrappers[rng.range(wrappers.len())];
        let len1 = 4 + rng.range(5);
        let c1 = rng.digits(len1);
        let s = suffixes[rng.range(suffixes.len())];

        let mode = rng.range(4);
        let (body, expected_codes): (String, Vec<String>) = match mode {
            // 1. Одиночное число с произвольными пробельными отступами.
            0 => (
                format!(
                    "{}{c1}{}",
                    ["", " ", "\n", "\r\n\t"][rng.range(4)],
                    ["", " ", "\n", "\t"][rng.range(4)]
                ),
                vec![c1.clone()],
            ),
            // 2. Один код в окружении кириллицы, эмодзи, HTML/Markdown и шума.
            1 => (format!("{p}{l1}{wl1}{c1}{wr1}{s}"), vec![c1.clone()]),
            // 3. Два разных кода в одном сообщении.
            2 => {
                let len2 = 4 + rng.range(5);
                let mut c2 = rng.digits(len2);
                if c2 == c1 {
                    c2 = format!(
                        "{}{}",
                        if c1.starts_with('0') { '9' } else { '0' },
                        &c1[1..]
                    );
                }
                let l2 = labels[rng.range(labels.len())];
                (
                    format!("{p}{l1}{wl1}{c1}{wr1}. {l2}{c2}{s}"),
                    vec![c1.clone(), c2],
                )
            }
            // 4. Повтор одного кода + второй код: выделены все вхождения, кнопки дедуплицированы.
            _ => {
                let len2 = 4 + rng.range(5);
                let mut c2 = rng.digits(len2);
                if c2 == c1 {
                    c2 = format!(
                        "{}{}",
                        if c1.starts_with('1') { '2' } else { '1' },
                        &c1[1..]
                    );
                }
                let l2 = labels[rng.range(labels.len())];
                (
                    format!("{p}{l1}{c1}. {l2}{c2}. Повтор кода: {c1}{s}"),
                    vec![c1.clone(), c2, c1.clone()],
                )
            }
        };

        assert_extraction_and_markup_invariants(header, &body);
        let ext = sms_codes::extract(&body);
        let got: Vec<String> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap().to_owned())
            .collect();
        assert_eq!(got, expected_codes, "body={body:?}");
    }

    // Произвольный мусор с эмодзи, кириллицей, HTML, URL и случайными цифрами никогда не паникует
    // и всегда соблюдает все инварианты.
    let alphabet = [
        "а",
        "б",
        "в",
        "я",
        "A",
        "z",
        "0",
        "1",
        "9",
        " ",
        "\n",
        "\r\n",
        "\u{00a0}",
        "🚀",
        "🔑",
        "✅",
        "<b>",
        "</b>",
        "`",
        "-",
        "—",
        ".",
        ",",
        ":",
        "/",
        "#",
        "№",
        "*",
        "•",
        "₽",
        "$",
        "%",
        "код",
        "code",
        "OTP",
        "G-",
        "https://",
        "123",
        "123456789",
        "012-345",
    ];
    for _ in 0..300 {
        let len = 1 + rng.range(18);
        let mut body = String::new();
        for _ in 0..len {
            body.push_str(alphabet[rng.range(alphabet.len())]);
        }
        assert_extraction_and_markup_invariants(headers[rng.range(headers.len())], &body);
    }
}
