#![forbid(unsafe_code)]

use std::collections::BTreeSet;

/// Найденное вхождение кода подтверждения в теле SMS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeMatch {
    /// Начало выделяемого фрагмента в байтах UTF-8 относительно тела SMS.
    pub byte_start: usize,
    /// Конец выделяемого фрагмента в байтах UTF-8 относительно тела SMS.
    pub byte_end: usize,
    /// Значение, которое копируется кнопкой.
    pub copy_value: String,
}

impl CodeMatch {
    pub fn slice<'a>(&self, body: &'a str) -> Option<&'a str> {
        body.get(self.byte_start..self.byte_end)
    }
}

/// Упорядоченный результат разбора тела SMS: все выделения и уникальные кнопки.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Extraction {
    pub matches: Vec<CodeMatch>,
    pub buttons: Vec<String>,
}

/// Один диапазон `type: "code"` в кодовых единицах UTF-16 по итоговому тексту уведомления.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeEntity {
    pub offset: usize,
    pub length: usize,
}

/// Готовое оформление сообщения для Telegram Bot API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMarkup {
    pub entities: Vec<CodeEntity>,
    pub copy_buttons: Vec<String>,
}

/// Извлекает поддерживаемые коды подтверждения только из тела SMS.
///
/// Архитектура разделена на три независимых этапа (разметка исключаемых форматов,
/// поиск кандидатов со строгими границами и независимая проверка контекста), чтобы
/// добавление новых форматов (G-, 3-3 с дефисом, WebOTP, буквенно-цифровых OTP)
/// не затрагивало слой Telegram.
pub fn extract(body: &str) -> Extraction {
    if body.is_empty() {
        return Extraction::default();
    }

    let excluded = excluded_spans(body);
    let standalone = standalone_digital_span(body);
    let candidates = scan_digital_candidates(body, &excluded);

    let mut accepted = vec![false; candidates.len()];
    let mut noise = vec![false; candidates.len()];
    let mut confirmed_values = BTreeSet::new();

    for (idx, &(start, end)) in candidates.iter().enumerate() {
        if standalone == Some((start, end)) {
            accepted[idx] = true;
            confirmed_values.insert(&body[start..end]);
            continue;
        }
        let ctx = build_candidate_context(body, start, end);
        if is_noise_candidate(body, start, end, &ctx) {
            noise[idx] = true;
            continue;
        }
        if has_digital_code_context(body, end, &ctx) {
            accepted[idx] = true;
            confirmed_values.insert(&body[start..end]);
        }
    }

    // Повторное вхождение уже подтверждённого цифрового кода выделяется только при
    // чистых границах и отсутствии непосредственного шумового контекста (сумма, карта, заказ и т.п.).
    if !confirmed_values.is_empty() {
        for (idx, &(start, end)) in candidates.iter().enumerate() {
            if !accepted[idx] && !noise[idx] && confirmed_values.contains(&body[start..end]) {
                accepted[idx] = true;
            }
        }
    }

    let mut matches = Vec::new();
    let mut seen_buttons = BTreeSet::new();
    let mut buttons = Vec::new();
    for (idx, &(start, end)) in candidates.iter().enumerate() {
        if !accepted[idx] {
            continue;
        }
        let value = &body[start..end];
        if seen_buttons.insert(value) {
            buttons.push(value.to_owned());
        }
        matches.push(CodeMatch {
            byte_start: start,
            byte_end: end,
            copy_value: value.to_owned(),
        });
    }

    Extraction { matches, buttons }
}

/// Собирает проверенные диапазоны UTF-16 и уникальные кнопки по итоговому тексту уведомления.
/// При любом нарушении инвариантов возвращает `None`, чтобы отправить обычный текст.
pub fn build_markup(
    final_text: &str,
    body_byte_offset: usize,
    body: &str,
    extraction: &Extraction,
) -> Option<MessageMarkup> {
    if extraction.matches.is_empty() {
        return None;
    }
    if final_text.get(body_byte_offset..body_byte_offset.checked_add(body.len())?) != Some(body) {
        return None;
    }
    let units: Vec<u16> = final_text.encode_utf16().collect();
    let prefix_utf16 = final_text.get(..body_byte_offset)?.encode_utf16().count();

    let mut entities = Vec::with_capacity(extraction.matches.len());
    let mut seen = BTreeSet::new();
    let mut copy_buttons = Vec::new();
    let mut prev_end = 0usize;

    for m in &extraction.matches {
        if m.byte_start < prev_end || m.byte_start >= m.byte_end || m.byte_end > body.len() {
            return None;
        }
        let substring = m.slice(body)?;
        if substring.is_empty() || m.copy_value.is_empty() {
            return None;
        }
        // Telegram Bot API ограничивает текст copy_text 1..=256 символами.
        let copy_len = m.copy_value.encode_utf16().count();
        if !(1..=256).contains(&copy_len) {
            return None;
        }
        let rel_offset = body.get(..m.byte_start)?.encode_utf16().count();
        let length = substring.encode_utf16().count();
        if length == 0 {
            return None;
        }
        let offset = prefix_utf16.checked_add(rel_offset)?;
        let end = offset.checked_add(length)?;
        let slice = units.get(offset..end)?;
        let decoded = String::from_utf16(slice).ok()?;
        if decoded != substring {
            return None;
        }
        entities.push(CodeEntity { offset, length });
        if seen.insert(m.copy_value.as_str()) {
            copy_buttons.push(m.copy_value.clone());
        }
        prev_end = m.byte_end;
    }

    if copy_buttons != extraction.buttons || copy_buttons.is_empty() || copy_buttons.len() > 100 {
        return None;
    }

    Some(MessageMarkup {
        entities,
        copy_buttons,
    })
}

fn standalone_digital_span(body: &str) -> Option<(usize, usize)> {
    let trimmed_start = body.find(|c: char| !c.is_whitespace())?;
    let trimmed_end = body.rfind(|c: char| !c.is_whitespace())?;
    let ch_len = body[trimmed_end..].chars().next()?.len_utf8();
    let end = trimmed_end + ch_len;
    let core = &body[trimmed_start..end];
    ((4..=8).contains(&core.len()) && core.bytes().all(|b| b.is_ascii_digit()))
        .then_some((trimmed_start, end))
}

fn excluded_spans(body: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    collect_url_and_email_spans(body, &mut spans);
    collect_android_hash_span(body, &mut spans);
    collect_masked_card_spans(body, &mut spans);
    collect_phone_spans(body, &mut spans);
    collect_datetime_spans(body, &mut spans);
    spans
}

fn overlaps(spans: &[(usize, usize)], start: usize, end: usize) -> bool {
    spans.iter().any(|&(s, e)| start < e && end > s)
}

fn collect_url_and_email_spans(body: &str, spans: &mut Vec<(usize, usize)>) {
    let mut offset = 0usize;
    for chunk in body.split_inclusive(|c: char| c.is_whitespace()) {
        let token = chunk.trim_end_matches(|c: char| c.is_whitespace());
        if !token.is_empty() {
            let lead = token
                .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '<' | '`'))
                .unwrap_or(token.len());
            let rest = &token[lead..];
            let trimmed = rest.trim_end_matches(|c: char| {
                matches!(
                    c,
                    '.' | ','
                        | ';'
                        | ':'
                        | '!'
                        | '?'
                        | ')'
                        | ']'
                        | '}'
                        | '"'
                        | '\''
                        | '»'
                        | '>'
                        | '`'
                )
            });
            let lower = trimmed.to_ascii_lowercase();
            let is_url = lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("www.")
                || (trimmed.contains('/') && looks_like_domain_prefix(trimmed))
                || (trimmed.contains('?') && looks_like_domain_query(trimmed));
            let is_email = is_email_like(trimmed);
            if is_url || is_email {
                let s = offset + lead;
                let e = s + trimmed.len();
                spans.push((s, e));
            }
        }
        offset += chunk.len();
    }
}

fn looks_like_domain_prefix(token: &str) -> bool {
    let Some((host, _)) = token.split_once('/') else {
        return false;
    };
    is_domain_like(host)
}

fn looks_like_domain_query(token: &str) -> bool {
    let Some((host, _)) = token.split_once('?') else {
        return false;
    };
    is_domain_like(host)
}

fn is_email_like(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty() && !local.contains('@') && is_domain_like(domain)
}

fn is_domain_like(s: &str) -> bool {
    let mut parts = s.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return false;
    }
    let tld = rest[rest.len() - 1];
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && std::iter::once(first)
            .chain(rest.iter().copied())
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn collect_android_hash_span(body: &str, spans: &mut Vec<(usize, usize)>) {
    if !body.contains("<#>") {
        return;
    }
    let Some((end_idx, end_ch)) = body.char_indices().rev().find(|&(_, c)| !c.is_whitespace())
    else {
        return;
    };
    let end = end_idx + end_ch.len_utf8();
    let start = body[..end]
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace())
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let raw = &body[start..end];
    let trimmed = raw.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if trimmed.len() == 11
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        spans.push((start, start + trimmed.len()));
    }
}

struct CardToken<'a> {
    start: usize,
    end: usize,
    text: &'a str,
    has_trailing_break: bool,
}

fn collect_masked_card_spans(body: &str, spans: &mut Vec<(usize, usize)>) {
    // Например: `4000 00** **** 0002` — ищем маску с `*`/`•`/`·`, окружённую группами цифр
    // без разделителей предложений между ними.
    let mut tokens = Vec::new();
    let mut offset = 0usize;
    for chunk in body.split_inclusive(|c: char| c.is_whitespace()) {
        let trimmed = chunk.trim_end_matches(|c: char| c.is_whitespace());
        if !trimmed.is_empty() {
            let core = trimmed.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
            let has_trailing_break = core.len() < trimmed.len();
            let core_lead = core
                .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\''))
                .unwrap_or(core.len());
            let clean = &core[core_lead..];
            if !clean.is_empty() {
                tokens.push(CardToken {
                    start: offset + core_lead,
                    end: offset + core_lead + clean.len(),
                    text: clean,
                    has_trailing_break,
                });
            }
        }
        offset += chunk.len();
    }

    let is_mask_group = |s: &str| {
        let mask_chars = s.chars().filter(|c| matches!(c, '*' | '•' | '·')).count();
        let has_digit = s.bytes().any(|b| b.is_ascii_digit());
        // Одиночная точка `·` или `•` является типографским разделителем, а не маской карты.
        mask_chars >= 1
            && (has_digit || mask_chars >= 2)
            && s.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '*' | '•' | '·' | '-'))
    };

    for i in 0..tokens.len() {
        if is_mask_group(tokens[i].text) {
            spans.push((tokens[i].start, tokens[i].end));
            let mut left = i;
            while left > 0 {
                let prev = &tokens[left - 1];
                if !prev.has_trailing_break
                    && prev.text.len() == 4
                    && prev.text.bytes().all(|b| b.is_ascii_digit())
                {
                    spans.push((prev.start, prev.end));
                    left -= 1;
                } else {
                    break;
                }
            }
            let mut right = i + 1;
            while right < tokens.len() {
                if tokens[right - 1].has_trailing_break {
                    break;
                }
                let next = &tokens[right];
                if next.text.len() == 4 && next.text.bytes().all(|b| b.is_ascii_digit()) {
                    spans.push((next.start, next.end));
                    right += 1;
                } else {
                    break;
                }
            }
        }
    }
}

fn is_horizontal_space(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\n' | '\r')
}

fn collect_phone_spans(body: &str, spans: &mut Vec<(usize, usize)>) {
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (start_byte, ch) = chars[i];
        let starts_plus = ch == '+';
        let prev_is_alnum = i > 0 && chars[i - 1].1.is_alphanumeric();
        let starts_ru = (ch == '8' || ch == '7') && !prev_is_alnum;
        if starts_plus || starts_ru {
            let mut j = if starts_plus { i + 1 } else { i };
            let mut digits = 0usize;
            let mut first_group_len = 0usize;
            let mut finished_first_group = false;
            let mut last_digit_end = start_byte;
            let mut saw_separator = false;
            let mut next_after = i + 1;
            while j < chars.len() {
                let (b, c) = chars[j];
                if c.is_ascii_digit() {
                    digits += 1;
                    if !finished_first_group {
                        first_group_len += 1;
                    }
                    last_digit_end = b + c.len_utf8();
                    j += 1;
                    next_after = j;
                } else if matches!(c, '-' | '(' | ')') || is_horizontal_space(c) {
                    // Не объединяем числа через тире с пробелами вокруг (`748291 - 2026`).
                    if c == '-'
                        && j > 0
                        && is_horizontal_space(chars[j - 1].1)
                        && chars
                            .get(j + 1)
                            .is_some_and(|&(_, next_c)| is_horizontal_space(next_c))
                    {
                        break;
                    }
                    if digits > 0 {
                        finished_first_group = true;
                    }
                    saw_separator = true;
                    j += 1;
                } else {
                    break;
                }
            }
            // Российский телефон с кодом страны/выхода начинается с одной цифры (`7` или `8`)
            // перед разделителем, что не позволяет поглотить код вроде `748291 (1234)`.
            let is_phone = (starts_plus && digits >= 7)
                || (starts_ru
                    && saw_separator
                    && first_group_len == 1
                    && (10..=11).contains(&digits));
            if is_phone {
                spans.push((start_byte, last_digit_end));
                i = next_after;
                continue;
            }
        }
        i += 1;
    }
}

fn collect_datetime_spans(body: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = body.as_bytes();
    let is_digits = |start: usize, len: usize| {
        bytes
            .get(start..start + len)
            .is_some_and(|s| s.iter().all(u8::is_ascii_digit))
    };
    let mut i = 0usize;
    while i < bytes.len() {
        // YYYY-MM-DD / YYYY.MM.DD / YYYY/MM/DD
        if i + 10 <= bytes.len()
            && is_digits(i, 4)
            && matches!(bytes[i + 4], b'-' | b'.' | b'/')
            && is_digits(i + 5, 2)
            && bytes[i + 7] == bytes[i + 4]
            && is_digits(i + 8, 2)
        {
            spans.push((i, i + 10));
            i += 10;
            continue;
        }
        // DD.MM.YYYY / DD/MM/YYYY / DD-MM-YYYY
        if i + 10 <= bytes.len()
            && is_digits(i, 2)
            && matches!(bytes[i + 2], b'-' | b'.' | b'/')
            && is_digits(i + 3, 2)
            && bytes[i + 5] == bytes[i + 2]
            && is_digits(i + 6, 4)
        {
            spans.push((i, i + 10));
            i += 10;
            continue;
        }
        // HH:MM(:SS)
        if i + 5 <= bytes.len() && is_digits(i, 2) && bytes[i + 2] == b':' && is_digits(i + 3, 2) {
            let end = if i + 8 <= bytes.len() && bytes[i + 5] == b':' && is_digits(i + 6, 2) {
                i + 8
            } else {
                i + 5
            };
            spans.push((i, end));
            i = end;
            continue;
        }
        i += 1;
    }
}

fn scan_digital_candidates(body: &str, excluded: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let bytes = body.as_bytes();
    let mut candidates = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let end = i;
        if !(4..=8).contains(&(end - start)) {
            continue;
        }
        if overlaps(excluded, start, end) {
            continue;
        }
        if has_clean_digital_boundaries(body, start, end) {
            candidates.push((start, end));
        }
    }
    candidates
}

fn is_hyphen(ch: char) -> bool {
    matches!(ch, '-' | '\u{2010}' | '\u{2011}' | '\u{2013}' | '\u{2212}')
}

fn is_currency_symbol(ch: char) -> bool {
    matches!(ch, '$' | '€' | '£' | '₽' | '¥')
}

fn has_clean_digital_boundaries(body: &str, start: usize, end: usize) -> bool {
    let before = &body[..start];
    let after = &body[end..];

    let mut before_chars = before.chars().rev();
    if let Some(prev) = before_chars.next() {
        if prev.is_alphanumeric()
            || matches!(prev, '_' | '+' | '*' | '•' | '·' | '#' | '№' | '@' | '%')
            || is_currency_symbol(prev)
            || is_hyphen(prev)
        {
            return false;
        }
        if matches!(prev, '.' | ',' | ':')
            && before_chars.next().is_some_and(|c| c.is_ascii_digit())
        {
            return false;
        }
        if prev == '/'
            && before_chars
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/')
        {
            return false;
        }
    }

    let mut after_chars = after.chars();
    if let Some(next) = after_chars.next() {
        if next.is_alphanumeric()
            || matches!(next, '_' | '*' | '•' | '·' | '@' | '%')
            || is_currency_symbol(next)
        {
            return false;
        }
        if is_hyphen(next) && after_chars.next().is_some_and(|c| c.is_alphanumeric()) {
            return false;
        }
        if matches!(next, '.' | ',' | ':') && after_chars.next().is_some_and(|c| c.is_ascii_digit())
        {
            return false;
        }
        if next == '/'
            && after_chars
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return false;
        }
    }

    true
}

fn normalize_word(raw: &str) -> String {
    raw.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect()
}

struct CandidateContext {
    before_words: Vec<String>,
    after_words: Vec<String>,
}

fn build_candidate_context(body: &str, start: usize, end: usize) -> CandidateContext {
    let before_clause = extract_clause_before(body, start);
    let after_clause = extract_clause_after(body, end);
    CandidateContext {
        before_words: tokenize_words(before_clause),
        after_words: tokenize_words(after_clause),
    }
}

fn extract_clause_before(body: &str, start: usize) -> &str {
    let before = &body[..start];
    let bytes = before.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == b';' {
            return &before[i + 1..];
        }
        if bytes[i] == b'\n' {
            // Сохраняем предыдущую строку только если она явно предваряет код (оканчивается
            // на `:`, `—`, `–`, `-`), чтобы не путать код со следующей строкой суммы/остатка.
            let prev_trimmed = before[..i].trim_end();
            if prev_trimmed.ends_with([':', '—', '–', '-']) {
                continue;
            }
            return &before[i + 1..];
        }
        if matches!(bytes[i], b'.' | b'!' | b'?')
            && let Some(next) = before[i + 1..].chars().next()
            && next.is_whitespace()
        {
            return &before[i + 1..];
        }
    }
    before
}

fn extract_clause_after(body: &str, end: usize) -> &str {
    let after = &body[end..];
    for (idx, ch) in after.char_indices() {
        if matches!(ch, ';' | '\n') {
            return &after[..idx];
        }
        if matches!(ch, '.' | '!' | '?') {
            let rest = &after[idx + ch.len_utf8()..];
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return &after[..idx];
            }
        }
    }
    after
}

fn tokenize_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in segment.chars() {
        if ch.is_alphanumeric() || ch == '-' || is_currency_symbol(ch) {
            current.push(ch);
        } else if !current.is_empty() {
            let cleaned = current.trim_matches('-');
            if !cleaned.is_empty() {
                words.push(normalize_word(cleaned));
            }
            current.clear();
        }
    }
    if !current.is_empty() {
        let cleaned = current.trim_matches('-');
        if !cleaned.is_empty() {
            words.push(normalize_word(cleaned));
        }
    }
    words
}

fn is_currency_or_unit_after(word: &str) -> bool {
    matches!(
        word,
        "₽" | "$"
            | "€"
            | "£"
            | "¥"
            | "rub"
            | "rur"
            | "usd"
            | "eur"
            | "gbp"
            | "kzt"
            | "uah"
            | "byn"
            | "chf"
            | "jpy"
            | "cny"
            | "руб"
            | "рублей"
            | "рубля"
            | "рубл"
            | "р"
            | "коп"
            | "долл"
            | "евро"
            | "год"
            | "года"
            | "году"
            | "year"
            | "years"
            | "yr"
            | "yrs"
            | "annual"
            | "бонус"
            | "бонуса"
            | "бонусов"
            | "балл"
            | "балла"
            | "баллов"
            | "point"
            | "points"
            | "pts"
            | "reward"
            | "rewards"
            | "мин"
            | "минут"
            | "минуты"
            | "sec"
            | "secs"
            | "сек"
            | "секунд"
            | "час"
            | "часа"
            | "часов"
            | "hr"
            | "hrs"
            | "hour"
            | "hours"
            | "day"
            | "days"
            | "дней"
            | "дня"
    )
}

fn is_currency_prefix(word: &str) -> bool {
    matches!(
        word,
        "₽" | "$" | "€" | "£" | "¥" | "rub" | "rur" | "usd" | "eur" | "gbp" | "kzt" | "uah" | "byn"
    )
}

fn is_noise_label_word(word: &str) -> bool {
    matches!(
        word,
        "заказ"
            | "заказа"
            | "заказу"
            | "заказом"
            | "order"
            | "orders"
            | "счет"
            | "счета"
            | "счету"
            | "счете"
            | "счетом"
            | "invoice"
            | "квитанция"
            | "квитанции"
            | "квитанцией"
            | "receipt"
            | "чек"
            | "чека"
            | "чеком"
            | "договор"
            | "договора"
            | "договору"
            | "договором"
            | "contract"
            | "полис"
            | "полиса"
            | "policy"
            | "обращение"
            | "обращения"
            | "обращением"
            | "ref"
            | "reference"
            | "запрос"
            | "запроса"
            | "билет"
            | "билета"
            | "билетом"
            | "ticket"
            | "рейс"
            | "рейса"
            | "рейсом"
            | "flight"
            | "посылка"
            | "посылки"
            | "посылкой"
            | "parcel"
            | "трек"
            | "трек-номер"
            | "tracking"
            | "ячейка"
            | "ячейку"
            | "ячейки"
            | "locker"
            | "улица"
            | "ул"
            | "street"
            | "дом"
            | "квартира"
            | "кв"
            | "офис"
            | "apt"
            | "добавочный"
            | "доб"
            | "ext"
            | "extension"
            | "тел"
            | "телефон"
            | "телефона"
            | "call"
            | "dial"
            | "карта"
            | "карты"
            | "карте"
            | "картой"
            | "карту"
            | "card"
            | "баланс"
            | "баланса"
            | "балансу"
            | "balance"
            | "остаток"
            | "остатка"
            | "остатку"
            | "remaining"
            | "available"
            | "доступно"
            | "сумма"
            | "сумму"
            | "сумме"
            | "amount"
            | "покупка"
            | "покупки"
            | "purchase"
            | "оплата"
            | "оплату"
            | "payment"
            | "списание"
            | "списания"
            | "charge"
            | "debit"
            | "зачисление"
            | "deposit"
            | "комиссия"
            | "комиссию"
            | "fee"
            | "лимит"
            | "limit"
            | "кешбэк"
            | "кэшбэк"
            | "cashback"
            | "выгода"
            | "скидка"
            | "скидки"
            | "discount"
            | "промокод"
            | "промокоду"
            | "промо-код"
            | "промо-коду"
            | "промо"
            | "promo"
            | "promo-code"
            | "купон"
            | "купона"
            | "coupon"
            | "бонус"
            | "бонусов"
            | "начислено"
            | "earned"
            | "spend"
            | "hold"
            | "удержание"
            | "refund"
            | "выход"
            | "gate"
            | "отдел"
            | "отдела"
            | "department"
            | "артикул"
            | "sku"
            | "модель"
            | "model"
            | "этап"
            | "этапа"
            | "step"
            | "год"
            | "года"
            | "дата"
            | "date"
            | "account"
            | "mcc"
            | "cvv"
            | "cvc"
            | "error"
            | "zip"
            | "postal"
            | "area"
    )
}

fn is_strong_code_word(word: &str) -> bool {
    matches!(
        word,
        "код"
            | "кодом"
            | "кода"
            | "коду"
            | "коде"
            | "смс-код"
            | "sms-код"
            | "otp-код"
            | "код-пароль"
            | "код-подтверждение"
            | "пин-код"
            | "пин"
            | "пина"
            | "пароль"
            | "пароля"
            | "паролем"
            | "code"
            | "otp"
            | "totp"
            | "passcode"
            | "passkey"
            | "pin"
            | "password"
            | "token"
            | "3ds"
            | "2fa"
            | "mfa"
    )
}

fn is_support_context_word(word: &str) -> bool {
    matches!(
        word,
        "подтверждения"
            | "подтверждение"
            | "подтвердите"
            | "подтвердить"
            | "проверочный"
            | "проверочное"
            | "проверочным"
            | "проверочная"
            | "проверки"
            | "одноразовый"
            | "одноразовым"
            | "одноразовое"
            | "временный"
            | "секретный"
            | "входа"
            | "войти"
            | "вход"
            | "авторизации"
            | "авторизация"
            | "безопасности"
            | "активации"
            | "активация"
            | "восстановление"
            | "восстановления"
            | "сброса"
            | "сброс"
            | "операции"
            | "списания"
            | "перевода"
            | "платежа"
            | "подпись"
            | "подписания"
            | "привязка"
            | "привязки"
            | "регистрация"
            | "регистрации"
            | "комбинация"
            | "комбинацию"
            | "комбинацией"
            | "verification"
            | "verify"
            | "confirmation"
            | "confirm"
            | "security"
            | "auth"
            | "authentication"
            | "login"
            | "sign-in"
            | "signin"
            | "sign"
            | "one-time"
            | "single-use"
            | "recovery"
            | "approve"
            | "approval"
            | "reset"
            | "identity"
            | "account"
            | "profile"
            | "email"
            | "phone"
            | "device"
            | "session"
            | "payment"
            | "key"
            | "ключ"
            | "число"
    )
}

fn is_entry_verb(word: &str) -> bool {
    matches!(
        word,
        "введите"
            | "ввести"
            | "ввода"
            | "ввод"
            | "наберите"
            | "используйте"
            | "укажите"
            | "enter"
            | "use"
            | "type"
            | "submit"
            | "input"
            | "using"
            | "with"
    )
}

fn is_noise_filler(word: &str) -> bool {
    matches!(
        word,
        "номер"
            | "number"
            | "подтвержден"
            | "подтверждена"
            | "подтверждено"
            | "оформлен"
            | "оформлена"
            | "создан"
            | "готов"
            | "выполнен"
            | "отправлен"
            | "доставлен"
            | "продлен"
            | "обновлен"
            | "изменен"
            | "confirmed"
            | "approved"
            | "issued"
            | "shipped"
            | "delivered"
            | "renewed"
            | "updated"
            | "changed"
            | "logged"
            | "is"
            | "was"
            | "of"
            | "for"
            | "the"
            | "по"
            | "на"
            | "от"
            | "в"
            | "с"
            | "для"
            | "перевода"
            | "перевод"
            | "операции"
            | "операция"
            | "платежа"
            | "платеж"
            | "id"
            | "sku"
    )
}

fn is_promo_or_non_auth_modifier(word: &str) -> bool {
    matches!(
        word,
        "промо"
            | "promo"
            | "discount"
            | "скидки"
            | "скидку"
            | "скидкой"
            | "coupon"
            | "купон"
            | "купона"
            | "bonus"
            | "бонус"
            | "бонусный"
            | "referral"
            | "tracking"
            | "track"
            | "zip"
            | "postal"
            | "area"
            | "error"
            | "status"
            | "department"
    )
}

fn has_modified_non_auth_code_phrase(words: &[String]) -> bool {
    for (i, w) in words.iter().enumerate() {
        if matches!(w.as_str(), "код" | "code" | "кодом" | "кода" | "коду") {
            if i > 0 && is_promo_or_non_auth_modifier(&words[i - 1]) {
                return true;
            }
            if let Some(next) = words.get(i + 1) {
                if is_promo_or_non_auth_modifier(next) {
                    return true;
                }
                if matches!(next.as_str(), "на" | "для" | "for" | "of")
                    && words
                        .get(i + 2)
                        .is_some_and(|w2| is_promo_or_non_auth_modifier(w2))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_noise_candidate(body: &str, start: usize, end: usize, ctx: &CandidateContext) -> bool {
    // 1. Непосредственная валюта/единица измерения/год/бонусы сразу после числа.
    let after_trimmed = body[end..].trim_start_matches(|c: char| c.is_whitespace());
    if after_trimmed.starts_with(is_currency_symbol) || after_trimmed.starts_with('%') {
        return true;
    }
    if let Some(first) = ctx.after_words.first()
        && is_currency_or_unit_after(first)
    {
        return true;
    }
    if first_non_space_is_currency_prefix(body, start) {
        return true;
    }

    // 2. Специальные шумовые конструкции до и после числа: `промокод`, `код скидки`,
    // `код на скидку`, `promo code`, `discount code`.
    if let Some(prev) = ctx.before_words.last()
        && is_currency_prefix(prev)
    {
        return true;
    }
    let before_tail_start = ctx.before_words.len().saturating_sub(4);
    let after_head_end = ctx.after_words.len().min(6);
    if has_modified_non_auth_code_phrase(&ctx.before_words[before_tail_start..])
        || has_modified_non_auth_code_phrase(&ctx.after_words[..after_head_end])
    {
        return true;
    }

    // 3. Ближайшее значимое слово перед кандидатом (пропуская связки и промежуточные слова
    // вроде `номер`, `подтверждён`, `перевода`, `операции`, `is`).
    for word in ctx.before_words.iter().rev().take(6) {
        if is_strong_code_word(word) {
            return false;
        }
        if is_entry_verb(word) {
            return false;
        }
        if is_noise_label_word(word) {
            return true;
        }
        if !is_noise_filler(word) {
            break;
        }
    }

    false
}

fn first_non_space_is_currency_prefix(body: &str, start: usize) -> bool {
    let before = body[..start].trim_end_matches(|c: char| c.is_whitespace());
    before.chars().next_back().is_some_and(is_currency_symbol)
}

fn is_digit_run_word(word: &str) -> bool {
    word.len() >= 4 && word.bytes().all(|b| b.is_ascii_digit())
}

fn has_digital_code_context(body: &str, end: usize, ctx: &CandidateContext) -> bool {
    let before_near: Vec<&str> = ctx
        .before_words
        .iter()
        .rev()
        .take(8)
        .take_while(|w| !is_digit_run_word(w))
        .map(String::as_str)
        .collect();
    let after_near: Vec<&str> = ctx
        .after_words
        .iter()
        .take(6)
        .take_while(|w| !is_digit_run_word(w))
        .map(String::as_str)
        .collect();

    let has_strong_before = before_near.iter().any(|w| is_strong_code_word(w));
    let has_strong_after = after_near.iter().any(|w| is_strong_code_word(w));

    if has_strong_before || has_strong_after {
        return true;
    }

    // Явные составные фразы без слова «код»/«OTP»: «проверочное число», «ключ подтверждения»,
    // «одноразовый ключ», «временный ключ».
    let has_pair_before = before_near.iter().any(|w| {
        matches!(
            *w,
            "число" | "ключ" | "комбинация" | "комбинацию" | "комбинацией"
        )
    }) && before_near.iter().any(|w| is_support_context_word(w));
    if has_pair_before {
        return true;
    }

    // Глагол ввода + контекст подтверждения/входа/операции рядом.
    let has_verb_before = before_near.iter().any(|w| is_entry_verb(w));
    let has_verb_after = after_near.iter().any(|w| is_entry_verb(w));
    let has_support_any = before_near
        .iter()
        .chain(after_near.iter())
        .any(|w| is_support_context_word(w));
    if (has_verb_before || has_verb_after) && has_support_any {
        return true;
    }

    // Явное «Confirm with 61820» / «Подтвердите с помощью 61820».
    if before_near.iter().take(3).any(|w| {
        matches!(
            *w,
            "confirm" | "verify" | "approve" | "подтвердите" | "подтвердить"
        )
    }) {
        return true;
    }

    // Пример: `005921. Это ваш одноразовый код для PostMock.`
    if ctx.before_words.is_empty() && has_demonstrative_code_sentence_after(body, end) {
        return true;
    }

    false
}

fn has_demonstrative_code_sentence_after(body: &str, end: usize) -> bool {
    let after = body[end..].trim_start();
    let Some(rest) = after
        .strip_prefix('.')
        .or_else(|| after.strip_prefix('!'))
        .map(str::trim_start)
    else {
        return false;
    };
    let next_sentence = extract_clause_after(rest, 0);
    let words = tokenize_words(next_sentence);
    let starts_demonstrative = matches!(
        words.first().map(String::as_str),
        Some("это" | "этот" | "ваш" | "this" | "it" | "your")
    );
    starts_demonstrative && words.iter().take(8).any(|w| is_strong_code_word(w))
}
