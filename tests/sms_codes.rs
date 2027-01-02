#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "support/sms_codes_corpus.rs"]
mod corpus;

use corpus::{CorpusCase, CorpusFile};
use modem_sms_forwarder::sms_codes::{self, CodeMatch, Extraction};

fn load_main_corpus() -> CorpusFile {
    let raw = include_str!("fixtures/sms_codes/corpus.json");
    let file: CorpusFile = serde_json::from_str(raw).expect("valid main corpus JSON");
    assert_eq!(file.split, "main");
    file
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
fn main_corpus_all_cases_match_exactly() {
    let corpus = load_main_corpus();
    let header = "Bank 🚀 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n";
    let mut failures = Vec::new();

    for case in &corpus.cases {
        let ext = sms_codes::extract(&case.text);
        let got = actual_tuples(&case.text, &ext);
        let exp = expected_tuples(case);
        if got != exp || ext.buttons != case.expected_buttons {
            failures.push(format!(
                "{} [{}] {}: got={got:?} btns={:?} expected={exp:?} exp_btns={:?}",
                case.id, case.category, case.family, ext.buttons, case.expected_buttons
            ));
            continue;
        }
        let full = format!("{header}{}", case.text);
        let markup = sms_codes::build_markup(&full, header.len(), &case.text, &ext);
        if case.matches.is_empty() {
            if markup.is_some() {
                failures.push(format!(
                    "{} [{}]: expected no markup for empty matches",
                    case.id, case.category
                ));
            }
        } else {
            let Some(markup) = markup else {
                failures.push(format!(
                    "{} [{}]: build_markup returned None",
                    case.id, case.category
                ));
                continue;
            };
            let units: Vec<u16> = full.encode_utf16().collect();
            let recovered: Vec<String> = markup
                .entities
                .iter()
                .map(|e| String::from_utf16(&units[e.offset..e.offset + e.length]).unwrap())
                .collect();
            let expected_subs: Vec<String> =
                case.matches.iter().map(|m| m.substring.clone()).collect();
            if recovered != expected_subs || markup.copy_buttons != case.expected_buttons {
                failures.push(format!(
                    "{} [{}]: UTF-16 round-trip mismatch got={recovered:?} btns={:?}",
                    case.id, case.category, markup.copy_buttons
                ));
            }
        }
    }

    assert_eq!(
        corpus.cases.len(),
        492,
        "expected full 492-case main corpus"
    );
    assert!(
        failures.is_empty(),
        "main corpus failures ({}):\n{}",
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
        (
            "G-012345 is your Google verification code",
            &["012345"],
            &["012345"],
        ),
        ("Your code is 012-345", &["012-345"], &["012345"]),
        ("Ваш код: 1234-5678", &[], &[]),
        ("Ваш код: 12-3456", &[], &[]),
        ("Ваш код: 123 456", &[], &[]),
        ("Ваш код: 123_456", &[], &[]),
        ("Ваш код: 123\u{2013}456", &[], &[]),
        ("Код входа: A7b9X2", &["A7b9X2"], &["A7b9X2"]),
        ("G-12345", &[], &[]),
        ("G-1234567", &[], &[]),
        ("AG-123456", &[], &[]),
        ("G-123456A", &[], &[]),
        ("g-123456", &[], &[]),
        ("Заказ G-123456", &[], &[]),
        ("G-123456 — номер заказа", &[], &[]),
        ("G-123456 is your order number", &[], &[]),
        (
            "G-012345 и повтор 012345",
            &["012345", "012345"],
            &["012345"],
        ),
        (
            "Код: 012-345. Без дефиса: 012345",
            &["012-345", "012345"],
            &["012345"],
        ),
        (
            "OTP 1: Ab12Cd. OTP 2: ab12cd. Повтор: Ab12Cd",
            &["Ab12Cd", "ab12cd", "Ab12Cd"],
            &["Ab12Cd", "ab12cd"],
        ),
        (
            "Ваш код: 123456\n@example.com #123456",
            &["123456", "123456"],
            &["123456"],
        ),
        ("@example.com #012-345", &["012-345"], &["012345"]),
        ("@example.com #A7b9X2", &["A7b9X2"], &["A7b9X2"]),
        ("help@example.com #123456", &[], &[]),
        ("Заказ #123456 подтверждён", &[], &[]),
        ("@notadomain #123456", &[], &[]),
        (
            "<#> Ваш код подтверждения: 419283\n@example.com #419283\nFA+9qCX9VSu",
            &["419283", "419283"],
            &["419283"],
        ),
        (
            "<#> Ваш код подтверждения: A7b9X2\n1a2B3c4D5eF",
            &["A7b9X2"],
            &["A7b9X2"],
        ),
        ("Код ошибки ERR404", &[], &[]),
        ("Ваш промокод: SALE2026", &[], &[]),
        ("Модель товара A7b9X2 в наличии", &[], &[]),
        ("Код подтверждения: A7b9X2a1B2c", &[], &[]),
        ("Код: 0042. Почта: a1b2.org", &["0042"], &["0042"]),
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
    fn alnum(&mut self, len: usize) -> String {
        const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
        const LOWER: &[u8] = b"abcdefghijkmnpqrstuvwxyz";
        const DIGITS: &[u8] = b"0123456789";
        const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz0123456789";
        let mut out = Vec::with_capacity(len);
        out.push(UPPER[self.range(UPPER.len())]);
        out.push(LOWER[self.range(LOWER.len())]);
        out.push(DIGITS[self.range(DIGITS.len())]);
        while out.len() < len {
            out.push(ALL[self.range(ALL.len())]);
        }
        for i in (1..out.len()).rev() {
            let j = self.range(i + 1);
            out.swap(i, j);
        }
        String::from_utf8(out).unwrap()
    }
}

fn is_valid_match_format(body: &str, m: &CodeMatch) -> bool {
    let sub = &body[m.byte_start..m.byte_end];
    if corpus::is_delimited_3_3(sub) {
        return m.copy_value == format!("{}{}", &sub[..3], &sub[4..7]);
    }
    if (4..=8).contains(&sub.len()) && sub.bytes().all(|b| b.is_ascii_digit()) {
        return m.copy_value == sub;
    }
    if (4..=10).contains(&sub.len())
        && sub.bytes().all(|b| b.is_ascii_alphanumeric())
        && sub.bytes().any(|b| b.is_ascii_alphabetic())
        && sub.bytes().any(|b| b.is_ascii_digit())
    {
        return m.copy_value == sub;
    }
    false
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
            is_valid_match_format(body, m),
            "недопустимый формат {sub:?} -> {:?} в {body:?}",
            m.copy_value
        );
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
fn property_based_invariants_across_all_formats_unicode_and_repeats() {
    let mut rng = SplitMix64(0x5eed_0034_2027_0001);
    let headers = [
        "Bank · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
        "🚀 Тест 123456 · SIM 0012\nобнаружено 01.03.2026 13:00:00 МСК\n\n",
        "🔑 Код: G-999999 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
        "👨‍👩‍👧‍👦 OTP: A7b9X2 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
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
    let otp_labels = [
        "OTP: ",
        "Одноразовый OTP: ",
        "Код входа: ",
        "Код подтверждения: ",
        "Your OTP is ",
        "2FA OTP token: ",
    ];
    let wrappers = [
        ("", ""),
        ("(", ")"),
        ("[", "]"),
        ("<b>", "</b>"),
        ("`", "`"),
        ("\"", "\""),
    ];
    let domains = [
        "example.com",
        "login.example.org",
        "shop.example",
        "sub.pay-demo.net",
    ];
    let android_hashes = [
        "FA+9qCX9VSu",
        "1a2B3c4D5eF",
        "7Kp/9Lm2QxR",
        "9ZpQ2x+8LkR",
        "aB3dE5fG7hJ",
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

    for _ in 0..1600 {
        let header = headers[rng.range(headers.len())];
        let p = prefixes[rng.range(prefixes.len())];
        let l1 = labels[rng.range(labels.len())];
        let ol = otp_labels[rng.range(otp_labels.len())];
        let (wl1, wr1) = wrappers[rng.range(wrappers.len())];
        let s = suffixes[rng.range(suffixes.len())];
        let domain = domains[rng.range(domains.len())];
        let hash = android_hashes[rng.range(android_hashes.len())];

        let mode = rng.range(10);
        let (body, expected_subs, expected_btns): (String, Vec<String>, Vec<String>) = match mode {
            // 0. Одиночное цифровое число 4–8 цифр с произвольными пробельными отступами.
            0 => {
                let len = 4 + rng.range(5);
                let c1 = rng.digits(len);
                (
                    format!(
                        "{}{c1}{}",
                        ["", " ", "\n", "\r\n\t"][rng.range(4)],
                        ["", " ", "\n", "\t"][rng.range(4)]
                    ),
                    vec![c1.clone()],
                    vec![c1],
                )
            }
            // 1. Один цифровой код в окружении кириллицы, эмодзи, HTML/Markdown и шума.
            1 => {
                let len = 4 + rng.range(5);
                let c1 = rng.digits(len);
                (
                    format!("{p}{l1}{wl1}{c1}{wr1}{s}"),
                    vec![c1.clone()],
                    vec![c1],
                )
            }
            // 2. Google G- с шестью цифрами.
            2 => {
                let c1 = rng.digits(6);
                let text = if rng.range(2) == 0 {
                    format!("{p}G-{c1} is your Google verification code.{s}")
                } else {
                    format!("{p}Код проверки Google: {wl1}G-{c1}{wr1}{s}")
                };
                (text, vec![c1.clone()], vec![c1])
            }
            // 3. Дефисный формат 3-3 с удалением дефиса только в кнопке.
            3 => {
                let left = rng.digits(3);
                let right = rng.digits(3);
                let vis = format!("{left}-{right}");
                let copy = format!("{left}{right}");
                (format!("{p}{l1}{wl1}{vis}{wr1}{s}"), vec![vis], vec![copy])
            }
            // 4. Буквенно-цифровой код 4–10 символов с сохранением регистра.
            4 => {
                let len = 4 + rng.range(7);
                let c1 = rng.alnum(len);
                (
                    format!("{p}{ol}{wl1}{c1}{wr1}{s}"),
                    vec![c1.clone()],
                    vec![c1],
                )
            }
            // 5. WebOTP с доменом (включая повтор кода из тела и 3-3).
            5 => match rng.range(3) {
                0 => {
                    let len = 4 + rng.range(5);
                    let c1 = rng.digits(len);
                    (
                        format!("{p}{l1}{c1}.\n\n@{domain} #{c1}"),
                        vec![c1.clone(), c1.clone()],
                        vec![c1],
                    )
                }
                1 => {
                    let left = rng.digits(3);
                    let right = rng.digits(3);
                    let vis = format!("{left}-{right}");
                    let copy = format!("{left}{right}");
                    (
                        format!("Вход в кабинет.\n@{domain} #{vis}"),
                        vec![vis],
                        vec![copy],
                    )
                }
                _ => {
                    let c1 = rng.alnum(6);
                    (
                        format!("Sign in.\n@{domain} #{c1}"),
                        vec![c1.clone()],
                        vec![c1],
                    )
                }
            },
            // 6. Android SMS Retriever с `<#>` и 11-символьным хешем.
            6 => {
                let len = 4 + rng.range(5);
                let c1 = rng.digits(len);
                (format!("<#> {l1}{c1}\n{hash}"), vec![c1.clone()], vec![c1])
            }
            // 7. Смесь 3-3 и слитного 6-значного кода: 2 выделения, 1 кнопка.
            7 => {
                let left = rng.digits(3);
                let right = rng.digits(3);
                let vis = format!("{left}-{right}");
                let plain = format!("{left}{right}");
                (
                    format!("{p}Код входа {vis} (без дефиса: {plain}).{s}"),
                    vec![vis, plain.clone()],
                    vec![plain],
                )
            }
            // 8. Два разных по регистру буквенно-цифровых кода + повтор.
            8 => {
                let base = rng.alnum(6);
                let upper = base.to_ascii_uppercase();
                let lower = base.to_ascii_lowercase();
                (
                    format!("{p}Основной OTP: {upper}. Резервный OTP: {lower}. Повтор: {upper}"),
                    vec![upper.clone(), lower.clone(), upper.clone()],
                    vec![upper, lower],
                )
            }
            // 9. Отрицательные сценарии без кодов.
            _ => {
                let amount = 1000 + rng.range(9000);
                let card = rng.digits(4);
                let order = 100_000 + rng.range(899_999);
                let neg = match rng.range(4) {
                    0 => format!("Баланс карты *{card}: {amount},50 ₽. Заказ №{order}."),
                    1 => format!("Скидка 25% по промокоду SALE{order} до 12.05.2026."),
                    2 => format!("G-12345 — неполный, 1234-5678 — не 3-3, {order}890 — длинный."),
                    _ => format!("<#> Добро пожаловать в приложение!\n{hash}"),
                };
                (neg, Vec::new(), Vec::new())
            }
        };

        assert_extraction_and_markup_invariants(header, &body);
        let ext = sms_codes::extract(&body);
        let got_subs: Vec<String> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap().to_owned())
            .collect();
        assert_eq!(got_subs, expected_subs, "body={body:?}");
        assert_eq!(ext.buttons, expected_btns, "body={body:?}");
    }

    // Произвольный мусор с эмодзи, кириллицей, HTML, URL, WebOTP и случайными форматами
    // никогда не паникует и всегда соблюдает все инварианты.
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
        "\u{2013}",
        ".",
        ",",
        ":",
        "/",
        "#",
        "@",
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
        "<#>",
        "@example.com ",
        "FA+9qCX9VSu",
        "https://",
        "123",
        "123456789",
        "012-345",
        "A7b9X2",
        "1234-5678",
    ];
    for _ in 0..600 {
        let len = 1 + rng.range(18);
        let mut body = String::new();
        for _ in 0..len {
            body.push_str(alphabet[rng.range(alphabet.len())]);
        }
        assert_extraction_and_markup_invariants(headers[rng.range(headers.len())], &body);
    }
}

#[test]
fn recognizes_extended_contextual_code_phrasings_without_false_positives() {
    let positive_cases = [
        // 1. Существительное с контекстом безопасности после кода.
        (
            "48291037 — секретное число для подтверждения операции в NorthBank.",
            vec!["48291037"],
            vec!["48291037"],
        ),
        (
            "615294 — одноразовый ключ для входа в DemoPortal.",
            vec!["615294"],
            vec!["615294"],
        ),
        // 2. Русские глаголы ввода и действия с аккаунтом/почтой/доступом.
        (
            "Укажите 384912, чтобы привязать резервную почту к CloudDemo.",
            vec!["384912"],
            vec!["384912"],
        ),
        (
            "Впишите 904215, чтобы разблокировать профиль в SafeDemo.",
            vec!["904215"],
            vec!["904215"],
        ),
        // 3. Английские глаголы ввода (инфинитив, герундий) и действия безопасности.
        (
            "Type 0048 into the DeskDemo prompt to unlock your workspace.",
            vec!["0048"],
            vec!["0048"],
        ),
        (
            "ClinicDemo portal: apply [0719] to finish verification.",
            vec!["0719"],
            vec!["0719"],
        ),
        (
            "BrowserDemo: provide 048-921 to verify your new session.",
            vec!["048-921"],
            vec!["048921"],
        ),
        (
            "<#> Approve new device pairing for SyncDemo by entering 741852 in the app.\nAb3Cd5Ef7Gh",
            vec!["741852"],
            vec!["741852"],
        ),
        // 4. Сочетания `<auth qualifier> number` без слова code.
        (
            "MailDemo confirmation number is 008314. Keep it private.",
            vec!["008314"],
            vec!["008314"],
        ),
        (
            "VaultDemo security number: 529104.",
            vec!["529104"],
            vec!["529104"],
        ),
        // 5. Стрелочный разделитель после заголовка двухэтапной проверки.
        (
            "BoxDemo 2-step check -> 683104 (valid for one login only).",
            vec!["683104"],
            vec!["683104"],
        ),
        (
            "AppDemo two-step verification ⇒ 192837",
            vec!["192837"],
            vec!["192837"],
        ),
        // 6. Контекст подтверждения и предупреждение о неразглашении после кода.
        (
            "Подтверждение смены номера в ShopDemo (003-842). Никому не передавайте.",
            vec!["003-842"],
            vec!["003842"],
        ),
        (
            "Identity check for PayDemo: 504819. Do not share this with anyone.",
            vec!["504819"],
            vec!["504819"],
        ),
        // 7. Буквенно-цифровые коды доступа с учётом регистра и многошаговые коды.
        (
            "KeyDemo: основной код доступа Qm72Vx, резервный код доступа qm72vx.",
            vec!["Qm72Vx", "qm72vx"],
            vec!["Qm72Vx", "qm72vx"],
        ),
        (
            "GateDemo: step-1 code 48192, step-2 code K9m3T7. Repeat step-1 code: 48192.",
            vec!["48192", "K9m3T7", "48192"],
            vec!["48192", "K9m3T7"],
        ),
        // 8. Многострочный заголовок подтверждения телефона с двоеточием.
        (
            "TransitDemo\nПодтверждение номера телефона:\n7391042\nЕсли вы не запрашивали, игнорируйте.",
            vec!["7391042"],
            vec!["7391042"],
        ),
        // 9. Банковский шаблон 3-D Secure.
        (
            "BankDemo 3-D Secure: 618294 confirms EUR 45.10 on card ****2201. Balance $980.00.",
            vec!["618294"],
            vec!["618294"],
        ),
        // 10. Код, обёрнутый в одиночные звёздочки (разметка Markdown).
        (
            "🔐 StoreDemo: <b>код подтверждения</b> *083412* — не пересылайте сообщение",
            vec!["083412"],
            vec!["083412"],
        ),
    ];

    for (body, expected_subs, expected_btns) in positive_cases {
        let ext = sms_codes::extract(body);
        let got_subs: Vec<&str> = ext.matches.iter().map(|m| m.slice(body).unwrap()).collect();
        assert_eq!(got_subs, expected_subs, "body={body:?}");
        assert_eq!(ext.buttons, expected_btns, "body={body:?}");
        assert_extraction_and_markup_invariants(
            "Demo · SIM 0001\n01.03.2026 12:00:00 МСК\n\n",
            body,
        );
    }

    let negative_cases = [
        "Your order confirmation number is 849201. Delivery tomorrow.",
        "Booking confirmation number: 492018 for your flight.",
        "Номер бронирования 738291 подтвержден. Никому не передавайте.",
        "Подтверждение заказа №482-910. Никому не передавайте.",
        "Apply promo code 492018 to unlock free shipping.",
        "Provide your account number 592018 when calling support.",
        "Error code E404 on step-2 setup. Try again later.",
        "Model number is 482910. Keep your receipt.",
        "2-step check is now enabled on your account.",
        "Provide reference 482910 for invoice 918273.",
        "Order 482910 -> confirmed for dispatch.",
        "<#> Welcome to SyncDemo! Your profile is ready.\nAb3Cd5Ef7Gh",
        "Карта *4321* заблокирована. Код не требуется.",
        "Ваш номер телефона:\n5550199",
        "Заказ:\n482910\nДоставка завтра.",
        "PayDemo card ****3310 balance $1,420.00.",
    ];

    for body in negative_cases {
        let ext = sms_codes::extract(body);
        assert!(
            ext.matches.is_empty() && ext.buttons.is_empty(),
            "unexpected match for negative body={body:?}: {ext:?}"
        );
    }
}
