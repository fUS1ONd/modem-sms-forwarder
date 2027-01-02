#![forbid(unsafe_code)]

use modem_sms_forwarder::sms_codes::{self, CodeMatch, Extraction};

fn subs(body: &str) -> Vec<&str> {
    sms_codes::extract(body)
        .matches
        .iter()
        .map(|m| m.slice(body).unwrap())
        .collect()
}

// --- Красные catching-тесты (Class 1) ---

#[test]
fn phone_span_must_not_swallow_real_code_starting_with_7_or_8() {
    // Код подтверждения на 7 или 8 рядом с годом или числом в скобках не должен
    // поглощаться детектором российских номеров телефона (10-11 цифр с разделителем).
    assert_eq!(subs("Ваш код 748291 - 2026"), vec!["748291"]);
    assert_eq!(subs("Ваш код 812345 (1234)"), vec!["812345"]);
}

#[test]
fn nbsp_inside_phone_number_must_not_leak_tail_digits_as_code() {
    // Телефон с неразрывными пробелами рядом с кодом не должен отдавать последние 4 цифры как код.
    assert_eq!(
        subs("Ваш код: 0042, телефон 8\u{00a0}800\u{00a0}555\u{00a0}0100"),
        vec!["0042"]
    );
    assert_eq!(
        subs("Ваш код: 0042, поддержка +7\u{00a0}900\u{00a0}123\u{00a0}4567"),
        vec!["0042"]
    );
}

#[test]
fn promo_and_discount_codes_after_number_or_with_preposition_are_excluded() {
    // Промокод и код скидки после числа или с предлогом «на» не являются кодами подтверждения.
    assert_eq!(subs("123456 is your promo code"), Vec::<&str>::new());
    assert_eq!(subs("123456 is your discount code"), Vec::<&str>::new());
    assert_eq!(subs("123456 — код скидки"), Vec::<&str>::new());
    assert_eq!(subs("123456 — ваш промо код"), Vec::<&str>::new());
    assert_eq!(subs("Код на скидку: 123456"), Vec::<&str>::new());
}

#[test]
fn ruble_abbreviation_after_transfer_amount_is_excluded() {
    // Сумма перевода с сокращением «р.» не должна приниматься за код подтверждения.
    assert_eq!(subs("Код 0042 для перевода 5000 р."), vec!["0042"]);
}

#[test]
fn en_dash_delimited_number_does_not_produce_partial_matches() {
    // Разделённый коротким тире (U+2013) формат не должен давать частичных совпадений.
    assert_eq!(subs("Ваш код: 1234\u{2013}5678"), Vec::<&str>::new());
}

#[test]
fn schemeless_url_with_query_does_not_leak_code_param() {
    // Число внутри URL без схемы и пути (только query) не должно извлекаться.
    assert_eq!(
        subs("Ваш код: 0042. Ссылка: example.com?code=123456"),
        vec!["0042"]
    );
}

// --- Тесты-убийцы выживших мутантов (M1, M2, M4, M10b) ---

#[test]
fn build_markup_respects_100_button_and_256_utf16_copy_text_limits() {
    // Убивает M1 (>100 кнопок) и M2 (>256 UTF-16 единиц copy_text).
    let mut body = String::new();
    let mut matches = Vec::new();
    let mut buttons = Vec::new();
    for i in 0..101u32 {
        let start = body.len();
        let code = format!("{i:04}");
        body.push_str(&code);
        let end = body.len();
        body.push(' ');
        matches.push(CodeMatch {
            byte_start: start,
            byte_end: end,
            copy_value: code.clone(),
        });
        buttons.push(code);
    }
    let ext_101 = Extraction { matches, buttons };
    assert!(sms_codes::build_markup(&body, 0, &body, &ext_101).is_none());

    let ext_100 = Extraction {
        matches: ext_101.matches[..100].to_vec(),
        buttons: ext_101.buttons[..100].to_vec(),
    };
    assert!(sms_codes::build_markup(&body, 0, &body, &ext_100).is_some());

    let ok_256 = "a".repeat(256);
    let ext_256 = Extraction {
        matches: vec![CodeMatch {
            byte_start: 0,
            byte_end: 4,
            copy_value: ok_256.clone(),
        }],
        buttons: vec![ok_256],
    };
    assert!(sms_codes::build_markup("1234", 0, "1234", &ext_256).is_some());

    let bad_257 = "a".repeat(257);
    let ext_257 = Extraction {
        matches: vec![CodeMatch {
            byte_start: 0,
            byte_end: 4,
            copy_value: bad_257.clone(),
        }],
        buttons: vec![bad_257],
    };
    assert!(sms_codes::build_markup("1234", 0, "1234", &ext_257).is_none());
}

#[test]
fn yo_normalization_excludes_schet_noise_near_code() {
    // Убивает M4 (удаление нормализации ё -> е в normalize_word).
    assert_eq!(subs("Ваш код: 0042, счёт 123456"), vec!["0042"]);
    assert_eq!(subs("КОД: 0042, СЧЁТ 654321"), vec!["0042"]);
}

#[test]
fn spaced_percent_after_number_is_excluded_as_noise() {
    // Убивает M10b (удаление проверки after_trimmed.starts_with('%')).
    assert_eq!(subs("Ваш код: 0042, ставка 1000 %"), vec!["0042"]);
}

// --- Property-based tests (воспроизводимый seed, без внешних зависимостей) ---

struct Rng(u64);

impl Rng {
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

#[test]
fn pbt_utf16_entities_roundtrip_under_arbitrary_emoji_and_cyrillic_headers() {
    let mut rng = Rng(0xeded_0033_u64 ^ 0x1234_5678_9abc_def0);
    let header_chunks = [
        "Банк ",
        "Код: 999999 ",
        "OTP 123456 ",
        "🚀",
        "👨‍👩‍👧‍👦",
        "🔑",
        "Счёт №4321 ",
        "Ёлка ",
        "\u{00a0}",
    ];
    let labels = [
        "Ваш код: ",
        "OTP: ",
        "Код подтверждения:\n",
        "Verification code: ",
        "Пароль входа — ",
    ];
    let spacers = [" ", "\n", " 🚀 ", "\u{00a0}", " — ", ". "];

    for _ in 0..300 {
        let mut sender = String::new();
        for _ in 0..(1 + rng.range(12)) {
            sender.push_str(header_chunks[rng.range(header_chunks.len())]);
        }
        let header = format!("{sender} · SIM 0012\n01.03.2026 13:00:00 МСК\n\n");
        let header_u16_len = header.encode_utf16().count();

        let count = 1 + rng.range(3);
        let mut body = String::new();
        for i in 0..count {
            if i > 0 {
                body.push_str(spacers[rng.range(spacers.len())]);
            }
            body.push_str(labels[rng.range(labels.len())]);
            let code_len = 4 + rng.range(5);
            let code = rng.digits(code_len);
            body.push_str(&code);
            if rng.range(3) == 0 {
                body.push_str(". Повтор: ");
                body.push_str(&code);
            }
        }

        let ext = sms_codes::extract(&body);
        assert_eq!(
            ext,
            sms_codes::extract(&body),
            "нарушена детерминированность"
        );
        assert!(
            !ext.matches.is_empty(),
            "ожидался хотя бы один код в {body:?}"
        );

        let full = format!("{header}{body}");
        let markup = sms_codes::build_markup(&full, header.len(), &body, &ext)
            .expect("build_markup должен принимать корректное извлечение");
        assert_eq!(markup.entities.len(), ext.matches.len());
        assert_eq!(markup.copy_buttons, ext.buttons);

        let units: Vec<u16> = full.encode_utf16().collect();
        let mut prev_end = header_u16_len;
        for (entity, m) in markup.entities.iter().zip(&ext.matches) {
            assert!(
                entity.offset >= prev_end,
                "entity залезла в шапку или перекрылась: offset={} prev_end={prev_end}",
                entity.offset
            );
            let decoded = String::from_utf16(&units[entity.offset..entity.offset + entity.length])
                .expect("UTF-16 диапазон не должен разрывать суррогатную пару");
            assert_eq!(decoded, m.slice(&body).unwrap());
            prev_end = entity.offset + entity.length;
        }
    }
}

#[test]
fn pbt_noise_collision_invariance_preserves_code_and_excludes_noise() {
    // Даже если шумовое число совпадает по цифрам с настоящим кодом, выделяется только код.
    let mut rng = Rng(0x5eed_c0de_0033_7777);
    let noise_templates = [
        |n: &str| format!("Сумма {n} ₽."),
        |n: &str| format!("Баланс {n} RUB."),
        |n: &str| format!("Карта *{n}."),
        |n: &str| format!("Заказ №{n}."),
        |n: &str| format!("Счёт {n}."),
        |n: &str| format!("Ссылка: https://example.org/p/{n}."),
    ];
    let code_templates = [
        |c: &str| format!("Ваш код: {c}"),
        |c: &str| format!("OTP: {c}"),
        |c: &str| format!("{c} — код подтверждения"),
        |c: &str| format!("Verification code is {c}"),
    ];

    for _ in 0..250 {
        let len = 4 + rng.range(5);
        let code = rng.digits(len);
        let noise_val = if rng.range(2) == 0 {
            code.clone()
        } else {
            let noise_len = 4 + rng.range(5);
            rng.digits(noise_len)
        };
        let noise = noise_templates[rng.range(noise_templates.len())](&noise_val);
        let code_part = code_templates[rng.range(code_templates.len())](&code);
        let body = if rng.range(2) == 0 {
            format!("{noise} {code_part}")
        } else {
            format!("{code_part}. {noise}")
        };

        let ext = sms_codes::extract(&body);
        let got: Vec<&str> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap())
            .collect();
        assert_eq!(got, vec![code.as_str()], "body={body:?}");
        assert_eq!(ext.buttons, vec![code]);
    }
}
