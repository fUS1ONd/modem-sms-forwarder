#![forbid(unsafe_code)]

use modem_sms_forwarder::sms_codes;

fn subs(body: &str) -> Vec<&str> {
    sms_codes::extract(body)
        .matches
        .iter()
        .map(|m| m.slice(body).unwrap())
        .collect()
}

// --- Красные catching-тесты (Class 1) ---

#[test]
fn noise_number_between_label_and_code_must_not_hide_real_code() {
    // Постороннее число (сумма, маска карты, номер заказа) между фразой «Код подтверждения»
    // и настоящим кодом не должно обрывать окно контекста и скрывать код.
    assert_eq!(
        subs("Код подтверждения оплаты 1500 ₽: 012345"),
        vec!["012345"]
    );
    assert_eq!(subs("Код подтверждения по карте *4321: 5678"), vec!["5678"]);
    assert_eq!(subs("Код подтверждения заказа 918273: 5678"), vec!["5678"]);
}

#[test]
fn device_or_service_name_with_digits_must_not_be_extracted_or_hide_real_code() {
    // Название устройства или сервиса с цифрами перед двоеточием и настоящим кодом
    // не должно выделяться как буквенно-цифровой OTP и не должно скрывать цифровой код.
    assert_eq!(subs("Ваш код входа с iPhone15: 012345"), vec!["012345"]);
    assert_eq!(subs("Your OTP for Office365: 012345"), vec!["012345"]);
}

#[test]
fn noise_label_immediately_after_number_in_same_clause_as_code_is_excluded() {
    // Шумовой ярлык сразу после числа («номер заказа» / «order number») в одном предложении
    // с настоящим кодом должен отсеивать это число для цифровых и буквенно-цифровых форматов.
    assert_eq!(
        subs("918273 — номер заказа, ваш код: 012345"),
        vec!["012345"]
    );
    assert_eq!(
        subs("918273 is your order number, your code is 012345"),
        vec!["012345"]
    );
    assert_eq!(
        subs("A7b9X2 — номер заказа, ваш код входа: 012345"),
        vec!["012345"]
    );
}

#[test]
fn plus_and_equals_delimiters_must_not_produce_partial_code_matches() {
    // Неизвестные разделители `+` и `=` не должны давать частичное выделение одной половины токена.
    assert_eq!(subs("Ваш код подтверждения: 1234+5678"), Vec::<&str>::new());
    assert_eq!(subs("Ваш код подтверждения: 1234=5678"), Vec::<&str>::new());
    assert_eq!(subs("@example.com #1234+5678"), Vec::<&str>::new());
    assert_eq!(subs("@example.com #1234=5678"), Vec::<&str>::new());
}

#[test]
fn android_hash_with_plus_in_parentheses_must_not_leak_partial_alnum_code() {
    // 11-символьный хеш Android SMS Retriever в скобках с `+` не должен отдавать
    // часть до `+` как буквенно-цифровой код подтверждения.
    assert_eq!(
        subs("<#> 419283 — ваш код входа (9qCX9VSu+FA)"),
        vec!["419283"]
    );
}

#[test]
fn url_with_port_or_glued_prefix_must_not_leak_query_code() {
    // Порт и параметр query внутри URL (с портом или без пробела после `URL:`)
    // не должны извлекаться как коды подтверждения.
    assert_eq!(
        subs("Код: 0042. Ссылка: example.com:8080?code=123456"),
        vec!["0042"]
    );
    assert_eq!(
        subs("Код: 0042. URL:https://example.com/p?code=123456"),
        vec!["0042"]
    );
}

#[test]
fn em_dash_between_digit_groups_must_not_produce_partial_match() {
    // Длинное тире (U+2014) между двумя группами цифр не должно давать частичное совпадение.
    assert_eq!(subs("Ваш код: 1234—5678"), Vec::<&str>::new());
}

// --- Тесты-убийцы выживших мутантов (M2, M3, M4, M5, M6) ---

#[test]
fn twin_digital_and_delimited33_without_entry_verb_are_not_confirmed() {
    // Убивает M2: пара `908172` и `908-172` без глагола ввода и без контекста кода не подтверждается.
    assert_eq!(subs("Сравните 908172 и 908-172"), Vec::<&str>::new());
}

#[test]
fn webotp_rejects_double_at_prefix_before_domain() {
    // Убивает M3: `@@example.com #123456` не проходит проверку `valid_before`.
    assert_eq!(subs("@@example.com #123456"), Vec::<&str>::new());
}

#[test]
fn webotp_rejects_newline_between_domain_and_hash_code() {
    // Убивает M4: перенос строки между `@domain` и `#code` нарушает формат WebOTP.
    assert_eq!(subs("@example.com\n#123456"), Vec::<&str>::new());
}

#[test]
fn alphanumeric_domain_label_inside_otp_clause_is_excluded() {
    // Убивает M5: доменная метка `a1b2.org` внутри OTP-контекста не выделяется как код.
    assert_eq!(subs("Ваш код входа на a1b2.org"), Vec::<&str>::new());
}

#[test]
fn android_retriever_sms_ending_with_10_char_alnum_otp_is_not_swallowed_as_hash() {
    // Убивает M6: 10-символьный буквенно-цифровой OTP в конце `<#>` SMS не считается 11-символьным хешем.
    assert_eq!(
        subs("<#> Код подтверждения: A7b9X2k4M8"),
        vec!["A7b9X2k4M8"]
    );
}

// --- Property-based tests (воспроизводимый seed, без внешних зависимостей) ---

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

#[test]
fn pbt_cross_format_dedup_order_and_utf16_roundtrip() {
    // Проверяет дедупликацию кнопок по точному значению вставки (с учётом регистра)
    // для пар `G-XXXXXX`/`XXXXXX`, `XXX-YYY`/`XXXYYY` и WebOTP в обоих порядках
    // при произвольных UTF-8/эмодзи/CRLF/NBSP границах.
    let mut rng = SplitMix64(0x34ed_9eca_5e00_0001);
    let headers = [
        "Bank 🚀 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
        "👨‍👩‍👧‍👦 OTP · SIM 0012\n01.03.2026 13:00:00 МСК\n\n",
    ];
    let pads = ["", "🔑 ", "\u{00a0}", "🚀\r\n"];
    let domains = ["example.com", "sub.auth-demo.org", "m.login.net"];

    for _ in 0..300 {
        let header = headers[rng.range(headers.len())];
        let pad = pads[rng.range(pads.len())];
        let domain = domains[rng.range(domains.len())];
        let left = rng.digits(3);
        let right = rng.digits(3);
        let plain = format!("{left}{right}");
        let dashed = format!("{left}-{right}");

        let (body, expected_subs, expected_btns) = match rng.range(5) {
            0 => (
                format!("{pad}Код: {plain}. Повтор: {dashed}"),
                vec![plain.clone(), dashed],
                vec![plain],
            ),
            1 => (
                format!("{pad}Код: {dashed}. Повтор: {plain}"),
                vec![dashed, plain.clone()],
                vec![plain],
            ),
            2 => (
                format!("{pad}Повтор: {plain}. G-{plain} is your Google verification code."),
                vec![plain.clone(), plain.clone()],
                vec![plain],
            ),
            3 => (
                format!("{pad}Код входа: {dashed}\r\n@{domain} #{plain}\r\n"),
                vec![dashed, plain.clone()],
                vec![plain],
            ),
            _ => {
                let code = rng.alnum(6);
                let upper = code.to_ascii_uppercase();
                let lower = code.to_ascii_lowercase();
                (
                    format!("{pad}OTP: {upper}. Резерв OTP: {lower}\n@{domain} #{upper}"),
                    vec![upper.clone(), lower.clone(), upper.clone()],
                    vec![upper, lower],
                )
            }
        };

        let ext = sms_codes::extract(&body);
        assert_eq!(ext, sms_codes::extract(&body), "детерминированность");
        let got_subs: Vec<String> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap().to_owned())
            .collect();
        assert_eq!(got_subs, expected_subs, "body={body:?}");
        assert_eq!(ext.buttons, expected_btns, "body={body:?}");

        let full = format!("{header}{body}");
        let markup = sms_codes::build_markup(&full, header.len(), &body, &ext)
            .expect("build_markup должен быть валиден");
        let units: Vec<u16> = full.encode_utf16().collect();
        let recovered: Vec<String> = markup
            .entities
            .iter()
            .map(|e| String::from_utf16(&units[e.offset..e.offset + e.length]).unwrap())
            .collect();
        assert_eq!(recovered, expected_subs);
        assert_eq!(markup.copy_buttons, expected_btns);
    }
}

#[test]
fn pbt_android_hashes_and_out_of_range_tokens_never_extracted() {
    // Проверяет, что 11-символьные хеши Android (включая чисто буквенно-цифровые),
    // слишком короткие/длинные токены и чисто буквенные слова никогда не выделяются.
    let mut rng = SplitMix64(0x34ed_9eca_5e00_0002);
    let pure_alpha = ["AbCdEf", "QWERTY", "PassWd", "VerifyMe"];

    for _ in 0..300 {
        let code = rng.digits(6);
        let pure_alnum_hash = rng.alnum(11);
        let special_hash = format!("{}+{}={}", rng.alnum(4), rng.alnum(4), rng.digits(1));
        let hash = if rng.range(2) == 0 {
            pure_alnum_hash
        } else {
            special_hash
        };
        let short_alnum = rng.alnum(3);
        let long_alnum = rng.alnum(11);
        let long_digits = rng.digits(9);
        let alpha = pure_alpha[rng.range(pure_alpha.len())];

        let body = format!(
            "<#> Ваш код подтверждения: {code}. Не коды: {short_alnum}, {long_alnum}, {long_digits}, {alpha}, G-{}, g-{code}.\n{hash}",
            rng.digits(5),
        );

        let ext = sms_codes::extract(&body);
        let got_subs: Vec<&str> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap())
            .collect();
        assert_eq!(got_subs, vec![code.as_str()], "body={body:?}");
        assert_eq!(ext.buttons, vec![code]);
    }
}
