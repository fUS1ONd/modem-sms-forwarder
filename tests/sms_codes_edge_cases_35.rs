#![forbid(unsafe_code)]

use modem_sms_forwarder::sms_codes;

fn subs(body: &str) -> Vec<&str> {
    sms_codes::extract(body)
        .matches
        .iter()
        .map(|m| m.slice(body).unwrap())
        .collect()
}

// --- Красные catching-тесты (Class 1 / Class 2) ---

#[test]
fn own_line_code_after_auth_header_with_crlf_must_be_extracted() {
    // CRLF (`\r\n`) не должен ломать `candidate_is_own_line` после заголовка с двоеточием.
    assert_eq!(
        subs("Подтверждение входа:\r\n841920\r\nДействует 5 минут."),
        vec!["841920"]
    );
    assert_eq!(
        subs("Подтверждение номера телефона:\r\n8419205\r\n"),
        vec!["8419205"]
    );
}

#[test]
fn own_line_asterisk_wrapped_code_after_auth_header_must_be_extracted() {
    // Код в симметричных звёздочках `*...*` на отдельной строке после заголовка с двоеточием
    // должен распознаваться так же, как код без звёздочек.
    assert_eq!(
        subs("Подтверждение входа:\n*841920*\nДействует 5 минут."),
        vec!["841920"]
    );
}

#[test]
fn symmetric_asterisk_wrapped_currency_or_percent_must_not_be_extracted() {
    // Сумма с валютой или процентом снаружи `*...*` в одной фразе с кодом не должна
    // выделяться как код и не должна скрывать настоящий код после себя.
    assert_eq!(
        subs("Код подтверждения операции $*1500*: 5678"),
        vec!["5678"]
    );
    assert_eq!(
        subs("Код подтверждения операции *1500*₽: 5678"),
        vec!["5678"]
    );
    assert_eq!(
        subs("Код подтверждения операции *1500*%: 5678"),
        vec!["5678"]
    );
    assert_eq!(subs("Ваш код: +*1234*"), Vec::<&str>::new());
}

#[test]
fn standalone_3d_without_secure_must_not_trigger_otp_extraction() {
    // Одиночное слово `3D` (без `Secure` / `3DS`) не является маркером 3-D Secure и не должно
    // вызывать ложные срабатывания для буквенно-цифровых токенов, стрелок и заголовков.
    assert_eq!(subs("3D модель X4b9K2 готова к печати"), Vec::<&str>::new());
    assert_eq!(subs("3D печать -> 482910"), Vec::<&str>::new());
    assert_eq!(subs("Студия 3D:\n482910"), Vec::<&str>::new());
}

#[test]
fn english_phone_label_must_exclude_phone_number_near_code() {
    // Английское слово `phone` без контекста подтверждения телефона должно отсеивать
    // телефонный номер рядом с кодом и не пропускать `phone confirmation number`.
    assert_eq!(
        subs("Support phone 5551234 for your verification code 987654"),
        vec!["987654"]
    );
    assert_eq!(
        subs("Phone confirmation number: 5551234"),
        Vec::<&str>::new()
    );
}

#[test]
fn auth_number_phrase_must_not_match_order_suffix_or_ssn() {
    // `confirmation number for order` и `social security number` не являются OTP-кодами.
    assert_eq!(
        subs("849201 is your confirmation number for order"),
        Vec::<&str>::new()
    );
    assert_eq!(subs("Social security number: 123456"), Vec::<&str>::new());
}

// --- Тесты-убийцы выживших diff-only мутантов (M1, M3–M7) ---

#[test]
fn four_digit_symmetric_asterisk_code_is_not_treated_as_card_mask() {
    // Убивает M1: 4-значный код `*0042*` (len == 6) не должен отбрасываться как маска карты.
    assert_eq!(subs("Код подтверждения: *0042*"), vec!["0042"]);
}

#[test]
fn double_leading_asterisk_alnum_token_is_not_symmetric_markdown_wrap() {
    // Убивает M3: `**A7b9X2*` с лишней звёздочкой слева не проходит `is_symmetric_asterisk_wrapped`.
    assert_eq!(subs("Ваш OTP: **A7b9X2*"), Vec::<&str>::new());
}

#[test]
fn unhyphenated_3d_secure_phrase_extracts_digital_code() {
    // Убивает M4: `3D Secure` (без дефиса) должен подтверждать цифровой код.
    assert_eq!(subs("BankDemo 3D Secure: 618294"), vec!["618294"]);
}

#[test]
fn auth_header_without_colon_does_not_confirm_own_line_number() {
    // Убивает M5: заголовок без двоеточия на предыдущей строке не подтверждает число без глагола ввода.
    assert_eq!(
        subs("Подтверждение входа выполнено\n841920"),
        Vec::<&str>::new()
    );
}

#[test]
fn non_own_line_number_after_auth_header_with_colon_is_not_extracted() {
    // Убивает M6: число не на отдельной строке после заголовка с двоеточием не подтверждается.
    assert_eq!(
        subs("Подтверждение входа:\nПопытка 841920 отклонена"),
        Vec::<&str>::new()
    );
}

#[test]
fn noise_label_three_words_before_confirmation_number_excludes_candidate() {
    // Убивает M7: шумовой ярлык в окне 3 слов перед `confirmation number` отсеивает кандидата.
    assert_eq!(
        subs("Order for your confirmation number: 849201"),
        Vec::<&str>::new()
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
fn pbt_new_context_rules_determinism_crlf_invariance_and_utf16_roundtrip() {
    // Проверяет детерминизм, инвариантность LF <-> CRLF и точный UTF-16 roundtrip
    // под заголовками с эмодзи/суррогатными парами для новых контекстных правил тикета #35.
    let mut rng = SplitMix64(0x35ed_9eca_5e00_0001);
    let headers = [
        "🔐 Auth · SIM 0001\n01.03.2026 12:00:00 МСК\n\n",
        "👨‍👩‍👧‍👦 Bank 🚀 · SIM 0002\n01.03.2026 12:00:00 МСК\n\n",
    ];
    let arrows = ["->", "→", "=>", "⇒"];

    for _ in 0..250 {
        let header = headers[rng.range(headers.len())];
        let len = 4 + rng.range(5);
        let code = rng.digits(len);
        let arrow = arrows[rng.range(arrows.len())];

        let body_lf = match rng.range(5) {
            0 => format!("Подтверждение входа:\n{code}\nДействует 5 минут."),
            1 => format!("🔐 Demo: код подтверждения *{code}* — не сообщайте."),
            2 => format!("BankDemo 3-D Secure: {code} confirms payment."),
            3 => format!("AppDemo 2-step check {arrow} {code}"),
            _ => format!("VaultDemo security number: {code}.\nDo not share this."),
        };
        let body_crlf = body_lf.replace('\n', "\r\n");

        let ext_lf = sms_codes::extract(&body_lf);
        let ext_crlf = sms_codes::extract(&body_crlf);
        assert_eq!(ext_lf, sms_codes::extract(&body_lf), "детерминизм LF");
        assert_eq!(ext_crlf, sms_codes::extract(&body_crlf), "детерминизм CRLF");

        let subs_lf: Vec<&str> = ext_lf
            .matches
            .iter()
            .map(|m| m.slice(&body_lf).unwrap())
            .collect();
        let subs_crlf: Vec<&str> = ext_crlf
            .matches
            .iter()
            .map(|m| m.slice(&body_crlf).unwrap())
            .collect();

        assert_eq!(subs_lf, vec![code.as_str()], "body_lf={body_lf:?}");
        assert_eq!(
            subs_crlf, subs_lf,
            "LF и CRLF должны давать одинаковые совпадения: body_crlf={body_crlf:?}"
        );
        assert_eq!(ext_crlf.buttons, ext_lf.buttons);

        let full = format!("{header}{body_crlf}");
        let markup = sms_codes::build_markup(&full, header.len(), &body_crlf, &ext_crlf)
            .expect("build_markup должен быть валиден");
        let units: Vec<u16> = full.encode_utf16().collect();
        let mut prev_end = 0usize;
        for (entity, expected) in markup.entities.iter().zip(subs_crlf.iter()) {
            assert!(entity.length > 0);
            assert!(entity.offset >= prev_end);
            prev_end = entity.offset + entity.length;
            let decoded = String::from_utf16(&units[entity.offset..prev_end]).unwrap();
            assert_eq!(decoded, *expected);
        }
        assert_eq!(markup.copy_buttons, ext_crlf.buttons);
    }
}

#[test]
fn pbt_new_noise_and_qualifier_rules_isolate_codes_from_noise() {
    // Проверяет изоляцию новых шумовых ярлыков (бронь/booking/reservation, маски карт)
    // от реальных кодов (3D Secure, секретное число, step-2 alnum, 2-step ->).
    let mut rng = SplitMix64(0x35ed_9eca_5e00_0002);

    for _ in 0..250 {
        let code = rng.digits(6);
        let alnum = rng.alnum(6);
        let noise_num = rng.digits(6);
        let card_last4 = rng.digits(4);

        let (body, expected) = match rng.range(4) {
            0 => (
                format!("Бронь {noise_num}. {code} — секретное число для подтверждения операции."),
                vec![code],
            ),
            1 => (
                format!(
                    "Booking {noise_num} on card ****{card_last4}. BankDemo 3D Secure: {code}."
                ),
                vec![code],
            ),
            2 => (
                format!("Reservation {noise_num}. GateDemo step-2 code: {alnum}."),
                vec![alnum],
            ),
            _ => (
                format!("Booking confirmation number: {noise_num}. 2-step check -> {code}."),
                vec![code],
            ),
        };

        let ext = sms_codes::extract(&body);
        let got: Vec<String> = ext
            .matches
            .iter()
            .map(|m| m.slice(&body).unwrap().to_owned())
            .collect();
        assert_eq!(got, expected, "body={body:?}");
        assert_eq!(ext.buttons, expected, "body={body:?}");
    }
}
