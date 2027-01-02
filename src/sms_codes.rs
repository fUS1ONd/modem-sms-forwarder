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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateKind {
    Digital,
    Google,
    Delimited33,
    Alphanumeric,
    WebOtp,
}

struct Candidate {
    start: usize,
    end: usize,
    copy_value: String,
    kind: CandidateKind,
}

/// Извлекает поддерживаемые коды подтверждения только из тела SMS.
///
/// Архитектура разделена на три независимых этапа (разметка исключаемых форматов,
/// поиск кандидатов со строгими границами и независимая проверка контекста), чтобы
/// все форматы (цифровые 4–8, Google G-, 3-3 с дефисом, буквенно-цифровые 4–10 и WebOTP)
/// обрабатывались единообразно без изменений в слое Telegram.
pub fn extract(body: &str) -> Extraction {
    if body.is_empty() {
        return Extraction::default();
    }

    let excluded = excluded_spans(body);
    let standalone = standalone_digital_span(body);
    let mut candidates = Vec::new();
    scan_webotp_candidates(body, &excluded, &mut candidates);
    scan_google_candidates(body, &excluded, &mut candidates);
    scan_delimited_3_3_candidates(body, &excluded, &mut candidates);
    scan_digital_candidates(body, &excluded, &mut candidates);
    scan_alphanumeric_candidates(body, &excluded, &mut candidates);
    candidates.sort_by_key(|c| (c.start, c.end));

    // Детерминированно устраняем возможные пересечения при приоритете более раннего начала.
    let mut deduped: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut prev_end = 0usize;
    for cand in candidates {
        if cand.start >= prev_end {
            prev_end = cand.end;
            deduped.push(cand);
        }
    }
    let candidates = deduped;

    let mut accepted = vec![false; candidates.len()];
    let mut noise = vec![false; candidates.len()];
    let mut contexts = Vec::with_capacity(candidates.len());
    let mut confirmed_values: BTreeSet<String> = BTreeSet::new();

    // Этап 1: базовый разбор контекста и явная разметка standalone, WebOTP и шумовых кандидатов.
    for (idx, cand) in candidates.iter().enumerate() {
        // Для Google G- контекст считаем до префикса `G-`, чтобы не терять `Заказ G-...`.
        let ctx_start = candidate_context_start(cand);
        let ctx = build_candidate_context(body, ctx_start, cand.end);
        let is_standalone =
            cand.kind == CandidateKind::Digital && standalone == Some((cand.start, cand.end));
        if is_standalone || cand.kind == CandidateKind::WebOtp {
            accepted[idx] = true;
            confirmed_values.insert(cand.copy_value.clone());
        } else if is_noise_candidate(body, ctx_start, cand.end, &ctx)
            || has_noise_label_immediately_after(body, cand.end, &ctx)
        {
            noise[idx] = true;
        }
        contexts.push(ctx);
    }

    // Названия устройств и сервисов с цифрами перед `: <кандидат>` (например, `iPhone15: 012345`,
    // `Office365: 012345`) являются метками, а не кодами подтверждения.
    for idx in 0..candidates.len() {
        if !accepted[idx]
            && !noise[idx]
            && is_label_before_colon_candidate(body, &candidates, &noise, idx)
        {
            noise[idx] = true;
        }
    }

    // Этап 2: проверка контекста с остановкой только на соседних не-шумовых кандидатах,
    // чтобы суммы, карты, заказы и названия устройств между ярлыком и кодом не скрывали код.
    for (idx, cand) in candidates.iter().enumerate() {
        if accepted[idx] || noise[idx] {
            continue;
        }
        let ctx_start = candidate_context_start(cand);
        let before_clause = extract_clause_before(body, ctx_start);
        let clause_start = ctx_start - before_clause.len();
        let effective_before_start = candidates
            .iter()
            .enumerate()
            .take(idx)
            .filter(|&(j, other)| !noise[j] && other.end > clause_start && other.end <= ctx_start)
            .map(|(_, other)| other.end)
            .max()
            .unwrap_or(clause_start);
        let after_clause = extract_clause_after(body, cand.end);
        let clause_end = cand.end + after_clause.len();
        let effective_after_end = candidates
            .iter()
            .enumerate()
            .skip(idx + 1)
            .filter(|&(j, other)| !noise[j] && other.start >= cand.end && other.start < clause_end)
            .map(|(_, other)| other.start)
            .min()
            .unwrap_or(clause_end);
        let scoped_ctx = CandidateContext {
            before_words: tokenize_words(&body[effective_before_start..ctx_start]),
            after_words: tokenize_words(&body[cand.end..effective_after_end]),
        };

        let ok = match cand.kind {
            CandidateKind::Google => true,
            CandidateKind::Digital | CandidateKind::Delimited33 => {
                has_digital_code_context(body, cand.start, cand.end, &scoped_ctx)
            }
            CandidateKind::Alphanumeric => has_alnum_otp_context(&scoped_ctx),
            CandidateKind::WebOtp => unreachable!(),
        };
        if ok {
            accepted[idx] = true;
            confirmed_values.insert(cand.copy_value.clone());
        }
        contexts[idx] = scoped_ctx;
    }

    // Взаимное подтверждение пары «6 цифр + 3-3 с дефисом» с одним и тем же значением
    // при наличии глагола ввода (например, «Введите 908172 или 908-172»).
    for i in 0..candidates.len() {
        if accepted[i] || noise[i] {
            continue;
        }
        let ci = &candidates[i];
        if !matches!(ci.kind, CandidateKind::Digital | CandidateKind::Delimited33)
            || ci.copy_value.len() != 6
        {
            continue;
        }
        let has_opposite_twin = candidates.iter().enumerate().any(|(j, cj)| {
            j != i
                && !noise[j]
                && cj.copy_value == ci.copy_value
                && matches!(
                    (ci.kind, cj.kind),
                    (CandidateKind::Digital, CandidateKind::Delimited33)
                        | (CandidateKind::Delimited33, CandidateKind::Digital)
                )
        });
        if has_opposite_twin && has_entry_verb_in_clause(&contexts[i]) {
            confirmed_values.insert(ci.copy_value.clone());
        }
    }

    // Повторное вхождение уже подтверждённого кода выделяется только при чистых границах
    // и отсутствии непосредственного шумового контекста (сумма, карта, заказ и т.п.).
    // Сравнение учитывает регистр, поэтому `Ab12Cd` не подтверждает `ab12cd`.
    if !confirmed_values.is_empty() {
        for (idx, cand) in candidates.iter().enumerate() {
            if !accepted[idx] && !noise[idx] && confirmed_values.contains(cand.copy_value.as_str())
            {
                accepted[idx] = true;
            }
        }
    }

    let mut matches = Vec::new();
    let mut seen_buttons: BTreeSet<&str> = BTreeSet::new();
    let mut buttons = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if !accepted[idx] {
            continue;
        }
        if seen_buttons.insert(cand.copy_value.as_str()) {
            buttons.push(cand.copy_value.clone());
        }
        matches.push(CodeMatch {
            byte_start: cand.start,
            byte_end: cand.end,
            copy_value: cand.copy_value.clone(),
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
            let mut s = offset + lead;
            let trimmed_lower = trimmed.to_ascii_lowercase();
            // Обрабатываем приклеенный префикс вроде `URL:https://example.com/...`.
            let candidate_slice = if !trimmed_lower.starts_with("http://")
                && !trimmed_lower.starts_with("https://")
                && let Some(pos) = trimmed_lower.find("://")
            {
                let scheme_start = trimmed_lower[..pos]
                    .char_indices()
                    .rev()
                    .find(|&(_, c)| !c.is_ascii_alphabetic())
                    .map_or(0, |(idx, ch)| idx + ch.len_utf8());
                let scheme = &trimmed_lower[scheme_start..pos];
                if scheme == "http" || scheme == "https" {
                    s += scheme_start;
                    &trimmed[scheme_start..]
                } else {
                    trimmed
                }
            } else {
                trimmed
            };
            let lower = candidate_slice.to_ascii_lowercase();
            let is_url = lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("www.")
                || (candidate_slice.contains('/') && looks_like_domain_prefix(candidate_slice))
                || (candidate_slice.contains('?') && looks_like_domain_query(candidate_slice));
            let is_email = is_email_like(candidate_slice);
            if is_url || is_email {
                let e = s + candidate_slice.len();
                spans.push((s, e));
            }
        }
        offset += chunk.len();
    }
}

fn strip_optional_port(host: &str) -> &str {
    if let Some((name, port)) = host.rsplit_once(':')
        && !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return name;
    }
    host
}

fn looks_like_domain_prefix(token: &str) -> bool {
    let Some((host, _)) = token.split_once('/') else {
        return false;
    };
    is_domain_like(strip_optional_port(host))
}

fn looks_like_domain_query(token: &str) -> bool {
    let Some((host, _)) = token.split_once('?') else {
        return false;
    };
    is_domain_like(strip_optional_port(host))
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
    let lead = raw
        .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`'))
        .unwrap_or(raw.len());
    let rest = &raw[lead..];
    let trimmed = rest.trim_end_matches([
        '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'', '»', '`',
    ]);
    if trimmed.len() == 11
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        spans.push((start + lead, start + lead + trimmed.len()));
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

    let is_symmetric_markdown_wrap = |s: &str| {
        s.len() >= 6
            && s.starts_with('*')
            && s.ends_with('*')
            && s[1..s.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-')
    };
    let is_mask_group = |s: &str| {
        if is_symmetric_markdown_wrap(s) {
            return false;
        }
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

fn is_delimited_3_3_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 7
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b'-'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
}

fn is_delimited_3_3(s: &str) -> bool {
    is_delimited_3_3_bytes(s.as_bytes())
}

fn is_mixed_alnum_4_10(s: &str) -> bool {
    (4..=10).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
        && s.bytes().any(|b| b.is_ascii_digit())
}

fn scan_google_candidates(
    body: &str,
    excluded: &[(usize, usize)],
    candidates: &mut Vec<Candidate>,
) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        if bytes[i] == b'G'
            && bytes[i + 1] == b'-'
            && bytes[i + 2..i + 8].iter().all(u8::is_ascii_digit)
        {
            let digits_start = i + 2;
            let digits_end = i + 8;
            if !overlaps(excluded, i, digits_end)
                && has_clean_prefix_before_google(body, i)
                && has_clean_after_boundary(body, digits_end)
            {
                let value = &body[digits_start..digits_end];
                candidates.push(Candidate {
                    start: digits_start,
                    end: digits_end,
                    copy_value: value.to_owned(),
                    kind: CandidateKind::Google,
                });
                i = digits_end;
                continue;
            }
        }
        i += 1;
    }
}

fn has_clean_prefix_before_google(body: &str, g_pos: usize) -> bool {
    let Some(prev) = body[..g_pos].chars().next_back() else {
        return true;
    };
    !(prev.is_alphanumeric()
        || matches!(
            prev,
            '_' | '/' | '@' | '#' | '№' | '*' | '•' | '·' | '%' | '+'
        )
        || is_currency_symbol(prev)
        || is_hyphen(prev))
}

fn scan_webotp_candidates(
    body: &str,
    excluded: &[(usize, usize)],
    candidates: &mut Vec<Candidate>,
) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }
        let at_pos = i;
        let valid_before = body[..at_pos].chars().next_back().is_none_or(|c| {
            c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`')
        });
        if !valid_before {
            i += 1;
            continue;
        }
        let domain_start = at_pos + 1;
        let mut d_end = domain_start;
        while d_end < bytes.len()
            && (bytes[d_end].is_ascii_alphanumeric() || matches!(bytes[d_end], b'.' | b'-'))
        {
            d_end += 1;
        }
        let domain = &body[domain_start..d_end];
        if !is_domain_like(domain) {
            i = d_end.max(at_pos + 1);
            continue;
        }

        // Между `@domain` и `#code` допускаются только горизонтальные пробелы в той же строке.
        let mut ws_end = d_end;
        let mut saw_space = false;
        for (rel, ch) in body[d_end..].char_indices() {
            if is_horizontal_space(ch) {
                saw_space = true;
                ws_end = d_end + rel + ch.len_utf8();
            } else {
                break;
            }
        }
        if !saw_space || ws_end >= bytes.len() || bytes[ws_end] != b'#' {
            i = d_end;
            continue;
        }

        let code_start = ws_end + 1;
        let mut code_end = code_start;
        if code_start + 7 <= bytes.len()
            && is_delimited_3_3_bytes(&bytes[code_start..code_start + 7])
        {
            code_end = code_start + 7;
        } else {
            while code_end < bytes.len() && bytes[code_end].is_ascii_alphanumeric() {
                code_end += 1;
            }
        }

        if code_end > code_start {
            let raw = &body[code_start..code_end];
            let valid_code = is_delimited_3_3(raw)
                || ((4..=8).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_digit()))
                || is_mixed_alnum_4_10(raw);
            if valid_code
                && !overlaps(excluded, at_pos, code_end)
                && has_clean_after_boundary(body, code_end)
            {
                let copy_value = if is_delimited_3_3(raw) {
                    format!("{}{}", &raw[..3], &raw[4..7])
                } else {
                    raw.to_owned()
                };
                candidates.push(Candidate {
                    start: code_start,
                    end: code_end,
                    copy_value,
                    kind: CandidateKind::WebOtp,
                });
                i = code_end;
                continue;
            }
        }

        i = d_end;
    }
}

fn scan_delimited_3_3_candidates(
    body: &str,
    excluded: &[(usize, usize)],
    candidates: &mut Vec<Candidate>,
) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i + 7 <= bytes.len() {
        if is_delimited_3_3_bytes(&bytes[i..i + 7]) {
            let start = i;
            let end = i + 7;
            if !overlaps(excluded, start, end) && has_clean_digital_boundaries(body, start, end) {
                candidates.push(Candidate {
                    start,
                    end,
                    copy_value: format!("{}{}", &body[start..start + 3], &body[start + 4..end]),
                    kind: CandidateKind::Delimited33,
                });
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

fn scan_digital_candidates(
    body: &str,
    excluded: &[(usize, usize)],
    candidates: &mut Vec<Candidate>,
) {
    let bytes = body.as_bytes();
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
            candidates.push(Candidate {
                start,
                end,
                copy_value: body[start..end].to_owned(),
                kind: CandidateKind::Digital,
            });
        }
    }
}

fn scan_alphanumeric_candidates(
    body: &str,
    excluded: &[(usize, usize)],
    candidates: &mut Vec<Candidate>,
) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let end = i;
        let token = &body[start..end];
        if !is_mixed_alnum_4_10(token) {
            continue;
        }
        if overlaps(excluded, start, end) {
            continue;
        }
        // Отсекаем доменные метки вроде `a1b2.org` и суффиксы URL/почты.
        let followed_by_domain_dot = body[end..]
            .strip_prefix('.')
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| c.is_ascii_alphabetic());
        if followed_by_domain_dot {
            continue;
        }
        if has_clean_digital_boundaries(body, start, end) {
            candidates.push(Candidate {
                start,
                end,
                copy_value: token.to_owned(),
                kind: CandidateKind::Alphanumeric,
            });
        }
    }
}

fn is_hyphen(ch: char) -> bool {
    matches!(ch, '-' | '\u{2010}' | '\u{2011}' | '\u{2013}' | '\u{2212}')
}

fn is_currency_symbol(ch: char) -> bool {
    matches!(ch, '$' | '€' | '£' | '₽' | '¥')
}

fn is_symmetric_asterisk_wrapped(body: &str, start: usize, end: usize) -> bool {
    let before = &body[..start];
    let after = &body[end..];
    let Some(before_star) = before.strip_suffix('*') else {
        return false;
    };
    let Some(after_star) = after.strip_prefix('*') else {
        return false;
    };
    let clean_outer_left = before_star
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '*');
    let clean_outer_right = after_star
        .chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric() && c != '*');
    clean_outer_left && clean_outer_right
}

fn has_clean_digital_boundaries(body: &str, start: usize, end: usize) -> bool {
    if is_symmetric_asterisk_wrapped(body, start, end) {
        return has_clean_before_boundary(body, start - 1)
            && has_clean_after_boundary(body, end + 1);
    }
    has_clean_before_boundary(body, start) && has_clean_after_boundary(body, end)
}

fn has_clean_before_boundary(body: &str, start: usize) -> bool {
    let mut before_chars = body[..start].chars().rev();
    if let Some(prev) = before_chars.next() {
        if prev.is_alphanumeric()
            || matches!(prev, '_' | '+' | '*' | '•' | '·' | '#' | '№' | '@' | '%')
            || is_currency_symbol(prev)
            || is_hyphen(prev)
        {
            return false;
        }
        // `code=7582940` допустим, а `1234=5678` — неизвестный разделитель между цифрами.
        if prev == '=' && before_chars.next().is_some_and(|c| c.is_ascii_digit()) {
            return false;
        }
        if prev == '—' && before_chars.next().is_some_and(|c| c.is_ascii_digit()) {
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
    true
}

fn has_clean_after_boundary(body: &str, end: usize) -> bool {
    let mut after_chars = body[end..].chars();
    if let Some(next) = after_chars.next() {
        if next.is_alphanumeric()
            || matches!(next, '_' | '+' | '=' | '*' | '•' | '·' | '@' | '%')
            || is_currency_symbol(next)
        {
            return false;
        }
        if next == '—' && after_chars.next().is_some_and(|c| c.is_ascii_digit()) {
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
        "rub" | "rur" | "usd" | "eur" | "gbp" | "kzt" | "uah" | "byn"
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
            | "бронь"
            | "брони"
            | "бронирование"
            | "бронирования"
            | "booking"
            | "reservation"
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
            | "phone"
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

fn is_otp_marker_word(word: &str) -> bool {
    matches!(
        word,
        "otp"
            | "totp"
            | "otp-код"
            | "otp-code"
            | "2fa"
            | "mfa"
            | "3ds"
            | "3d-secure"
            | "3-d-secure"
            | "2fa-код"
            | "2fa-code"
            | "sms-otp"
            | "смс-otp"
    )
}

fn has_3d_secure_phrase(words: &[String]) -> bool {
    words
        .windows(2)
        .any(|w| matches!(w[0].as_str(), "3-d" | "3d") && w[1] == "secure")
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
            | "otp-code"
            | "2fa-код"
            | "2fa-code"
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
            | "проверочного"
            | "проверочной"
            | "проверочное"
            | "проверочным"
            | "проверочная"
            | "проверки"
            | "одноразовый"
            | "одноразового"
            | "одноразовой"
            | "одноразовым"
            | "одноразовое"
            | "одноразовую"
            | "временный"
            | "временного"
            | "временной"
            | "временное"
            | "временную"
            | "секретный"
            | "секретного"
            | "секретной"
            | "секретное"
            | "секретную"
            | "секретным"
            | "секретная"
            | "проверочную"
            | "контрольный"
            | "контрольного"
            | "контрольной"
            | "контрольное"
            | "двухфакторный"
            | "двухфакторного"
            | "двухфакторной"
            | "двухфакторная"
            | "двухфакторное"
            | "двухэтапный"
            | "двухэтапного"
            | "двухэтапной"
            | "двухэтапная"
            | "двухэтапное"
            | "входа"
            | "войти"
            | "вход"
            | "доступ"
            | "доступа"
            | "доступом"
            | "доступе"
            | "авторизации"
            | "авторизация"
            | "авторизовать"
            | "безопасности"
            | "активации"
            | "активация"
            | "активировать"
            | "восстановление"
            | "восстановления"
            | "восстановить"
            | "сброса"
            | "сброс"
            | "сбросить"
            | "разблокировка"
            | "разблокировки"
            | "разблокировать"
            | "операции"
            | "списания"
            | "перевода"
            | "платежа"
            | "подпись"
            | "подписания"
            | "подписать"
            | "привязка"
            | "привязки"
            | "привязать"
            | "отвязать"
            | "сопряжение"
            | "сопряжения"
            | "регистрация"
            | "регистрации"
            | "аккаунт"
            | "аккаунта"
            | "профиль"
            | "профиля"
            | "устройство"
            | "устройства"
            | "сессия"
            | "сессии"
            | "сессию"
            | "почту"
            | "почты"
            | "e-mail"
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
            | "authenticate"
            | "authorization"
            | "authorize"
            | "activation"
            | "activate"
            | "login"
            | "access"
            | "unlock"
            | "unlocking"
            | "link"
            | "linking"
            | "bind"
            | "binding"
            | "pair"
            | "pairing"
            | "sign-in"
            | "signin"
            | "sign"
            | "one-time"
            | "single-use"
            | "temporary"
            | "secret"
            | "two-factor"
            | "2-factor"
            | "two-step"
            | "2-step"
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
            | "вводя"
            | "ввода"
            | "ввод"
            | "впишите"
            | "подставьте"
            | "продублируйте"
            | "примените"
            | "наберите"
            | "используйте"
            | "используя"
            | "укажите"
            | "указав"
            | "enter"
            | "entering"
            | "use"
            | "using"
            | "type"
            | "typing"
            | "submit"
            | "submitting"
            | "input"
            | "inputting"
            | "provide"
            | "providing"
            | "apply"
            | "applying"
            | "insert"
            | "inserting"
            | "fill"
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
            | "sale"
            | "акции"
            | "акционный"
            | "referral"
            | "tracking"
            | "track"
            | "zip"
            | "postal"
            | "area"
            | "error"
            | "ошибка"
            | "ошибки"
            | "status"
            | "department"
            | "артикул"
            | "товара"
            | "модели"
    )
}

fn has_noise_label_immediately_after(body: &str, end: usize, ctx: &CandidateContext) -> bool {
    let trimmed_after = body[end..].trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '»' | '`')
    });
    if trimmed_after.starts_with(['·', '•', '|', ',']) {
        return false;
    }
    for word in ctx.after_words.iter().take(5) {
        if is_strong_code_word(word) || is_support_context_word(word) {
            return false;
        }
        if is_noise_label_word(word) {
            return true;
        }
        if !matches!(
            word.as_str(),
            "is" | "was" | "your" | "the" | "a" | "an" | "это" | "ваш" | "номер" | "number"
        ) {
            break;
        }
    }
    false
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
    // 1. Непосредственная валюта/единица измерения/год/бонусы сразу после числа
    // (включая случаи снаружи симметричной обёртки `*...*`).
    let (eff_start, eff_end) = if is_symmetric_asterisk_wrapped(body, start, end) {
        (start - 1, end + 1)
    } else {
        (start, end)
    };
    let after_trimmed = body[eff_end..].trim_start_matches(|c: char| c.is_whitespace());
    if after_trimmed.starts_with(is_currency_symbol) || after_trimmed.starts_with('%') {
        return true;
    }
    if let Some(first) = ctx.after_words.first()
        && is_currency_or_unit_after(first)
    {
        return true;
    }
    if first_non_space_is_currency_prefix(body, eff_start) {
        return true;
    }

    // 2. Специальные шумовые конструкции до и после числа: `промокод`, `код скидки`,
    // `код на скидку`, `promo code`, `discount code`.
    if !body[..start].trim_end().ends_with(':')
        && let Some(prev) = ctx.before_words.last()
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
    for (offset, word) in ctx.before_words.iter().rev().take(6).enumerate() {
        if is_strong_code_word(word) {
            return false;
        }
        if is_entry_verb(word) {
            return false;
        }
        // Фразы вида «Код 1 этапа: 102-304» обозначают порядковый этап проверки, а не шум.
        if matches!(word.as_str(), "этап" | "этапа" | "step") {
            let has_code_before_stage = ctx
                .before_words
                .iter()
                .rev()
                .skip(offset + 1)
                .take(3)
                .take_while(|w| !is_code_boundary_word(w))
                .any(|w| is_strong_code_word(w));
            if has_code_before_stage {
                return false;
            }
        }
        // Фразы вида «Подтверждение номера телефона:\n8419205» обозначают подтверждаемый
        // телефон, а не метку телефонного номера.
        if matches!(word.as_str(), "телефон" | "телефона" | "phone") {
            let has_verify_before_phone = ctx
                .before_words
                .iter()
                .rev()
                .skip(offset + 1)
                .take(3)
                .take_while(|w| !is_code_boundary_word(w))
                .any(|w| {
                    matches!(
                        w.as_str(),
                        "подтверждение"
                            | "подтверждения"
                            | "привязка"
                            | "привязки"
                            | "смена"
                            | "смены"
                            | "проверка"
                            | "проверки"
                            | "verification"
                            | "verify"
                            | "confirmation"
                            | "confirm"
                    )
                });
            if has_verify_before_phone {
                return false;
            }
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

fn is_code_boundary_word(word: &str) -> bool {
    (word.len() >= 4 && word.bytes().all(|b| b.is_ascii_digit()))
        || is_delimited_3_3(word)
        || is_mixed_alnum_4_10(word)
}

fn candidate_context_start(cand: &Candidate) -> usize {
    if cand.kind == CandidateKind::Google {
        cand.start.saturating_sub(2)
    } else {
        cand.start
    }
}

fn is_label_before_colon_candidate(
    body: &str,
    candidates: &[Candidate],
    noise: &[bool],
    idx: usize,
) -> bool {
    let cand = &candidates[idx];
    if cand.kind != CandidateKind::Alphanumeric {
        return false;
    }
    let Some((next_idx, next)) = candidates
        .iter()
        .enumerate()
        .skip(idx + 1)
        .find(|&(j, _)| !noise[j])
    else {
        return false;
    };
    let next_start = candidate_context_start(&candidates[next_idx]);
    let between = &body[cand.end..next_start.min(next.start)];
    let Some(after_colon) = between.strip_prefix(':') else {
        return false;
    };
    after_colon
        .chars()
        .all(|c| is_horizontal_space(c) || matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`'))
}

fn near_words<'a>(words: impl Iterator<Item = &'a String>, limit: usize) -> Vec<&'a str> {
    words.take(limit).map(String::as_str).collect()
}

fn has_entry_verb_in_clause(ctx: &CandidateContext) -> bool {
    near_words(ctx.before_words.iter().rev(), 6)
        .into_iter()
        .any(is_entry_verb)
}

fn previous_line_is_auth_header_line(body: &str, start: usize, require_colon: bool) -> bool {
    let before = &body[..start];
    let Some(nl_pos) = before.rfind('\n') else {
        return false;
    };
    let prev_part = before[..nl_pos].trim_end();
    if require_colon && !prev_part.ends_with(':') {
        return false;
    }
    let prev_line = prev_part
        .rfind('\n')
        .map_or(prev_part, |idx| &prev_part[idx + 1..]);
    let words = tokenize_words(prev_line);
    if words.is_empty() || words.len() > 8 {
        return false;
    }
    let has_auth_word =
        words.iter().any(|w| is_auth_step_marker(w)) || has_3d_secure_phrase(&words);
    if !has_auth_word {
        return false;
    }
    if words.iter().any(|w| {
        if is_currency_or_unit_after(w) {
            return true;
        }
        // В заголовке «Подтверждение номера телефона:» слово «телефона» — объект проверки.
        if matches!(w.as_str(), "телефон" | "телефона" | "phone") {
            return false;
        }
        is_noise_label_word(w)
    }) {
        return false;
    }
    true
}

fn candidate_is_own_line(body: &str, start: usize, end: usize) -> bool {
    let (eff_start, eff_end) = if is_symmetric_asterisk_wrapped(body, start, end) {
        (start - 1, end + 1)
    } else {
        (start, end)
    };
    let line_before = body[..eff_start]
        .rsplit('\n')
        .next()
        .unwrap_or(&body[..eff_start]);
    let line_after = body[eff_end..]
        .split('\n')
        .next()
        .unwrap_or(&body[eff_end..])
        .trim_end_matches('\r');
    line_before
        .chars()
        .all(|c| is_horizontal_space(c) || matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`'))
        && line_after
            .trim_matches(|c: char| {
                is_horizontal_space(c)
                    || matches!(
                        c,
                        '.' | ',' | ';' | '!' | '?' | ')' | ']' | '}' | '"' | '\'' | '»' | '`'
                    )
            })
            .is_empty()
}

fn is_backtick_wrapped(body: &str, start: usize, end: usize) -> bool {
    body[..start].ends_with('`') && body[end..].starts_with('`')
}

fn is_code_role_qualifier(word: &str) -> bool {
    if matches!(
        word,
        "step"
            | "шаг"
            | "шага"
            | "этап"
            | "этапа"
            | "primary"
            | "secondary"
            | "backup"
            | "reserve"
            | "основной"
            | "основного"
            | "резервный"
            | "резервного"
    ) {
        return true;
    }
    for prefix in ["step-", "шаг-", "этап-"] {
        if let Some(rest) = word.strip_prefix(prefix) {
            return rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit());
        }
    }
    false
}

fn has_alnum_otp_context(ctx: &CandidateContext) -> bool {
    let before_near = near_words(ctx.before_words.iter().rev(), 10);
    let after_near = near_words(ctx.after_words.iter(), 6);

    if before_near.iter().any(|w| is_otp_marker_word(w))
        || after_near.iter().any(|w| is_otp_marker_word(w))
        || has_3d_secure_phrase(&ctx.before_words[ctx.before_words.len().saturating_sub(10)..])
        || has_3d_secure_phrase(&ctx.after_words[..ctx.after_words.len().min(6)])
    {
        return true;
    }

    let has_strong_before = before_near.iter().any(|w| is_strong_code_word(w));
    let has_strong_after = after_near.iter().any(|w| is_strong_code_word(w));
    let has_support = before_near
        .iter()
        .chain(after_near.iter())
        .any(|w| is_support_context_word(w) || is_code_role_qualifier(w));

    (has_strong_before || has_strong_after) && has_support
}

fn has_code_noun_pair(words: &[&str]) -> bool {
    words.iter().any(|w| {
        matches!(
            *w,
            "число" | "ключ" | "комбинация" | "комбинацию" | "комбинацией"
        )
    }) && words.iter().any(|w| is_support_context_word(w))
}

fn is_auth_number_qualifier(word: &str) -> bool {
    matches!(
        word,
        "confirmation"
            | "verification"
            | "security"
            | "one-time"
            | "single-use"
            | "temporary"
            | "secret"
            | "auth"
            | "authentication"
            | "two-factor"
            | "2-factor"
            | "two-step"
            | "2-step"
            | "login"
            | "sign-in"
            | "signin"
            | "access"
    )
}

fn has_auth_number_phrase(words: &[String]) -> bool {
    for (i, w) in words.iter().enumerate() {
        if w == "number" && i > 0 && is_auth_number_qualifier(&words[i - 1]) {
            let is_ssn = words[i - 1] == "security" && i >= 2 && words[i - 2] == "social";
            let noise_before = words[..i - 1]
                .iter()
                .rev()
                .take(3)
                .any(|prev| is_noise_label_word(prev));
            let noise_after = words[i + 1..]
                .iter()
                .take(3)
                .any(|next| is_noise_label_word(next));
            if !is_ssn && !noise_before && !noise_after {
                return true;
            }
        }
    }
    false
}

fn is_auth_step_marker(word: &str) -> bool {
    is_otp_marker_word(word)
        || matches!(
            word,
            "2-step"
                | "two-step"
                | "2-factor"
                | "two-factor"
                | "двухэтапный"
                | "двухэтапного"
                | "двухэтапной"
                | "двухэтапная"
                | "двухэтапное"
                | "двухфакторный"
                | "двухфакторного"
                | "двухфакторной"
                | "двухфакторная"
                | "двухфакторное"
                | "verification"
                | "confirmation"
                | "auth"
                | "authentication"
                | "login"
                | "sign-in"
                | "signin"
                | "проверка"
                | "проверки"
                | "подтверждение"
                | "подтверждения"
                | "авторизация"
                | "авторизации"
                | "вход"
                | "входа"
        )
}

fn is_auth_arrow_prompt(body: &str, start: usize, before_words: &[String]) -> bool {
    let before_trimmed = body[..start].trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`')
    });
    let ends_with_arrow = ["->", "→", "=>", "⇒"]
        .iter()
        .any(|arrow| before_trimmed.ends_with(arrow));
    let tail = &before_words[before_words.len().saturating_sub(8)..];
    ends_with_arrow && (tail.iter().any(|w| is_auth_step_marker(w)) || has_3d_secure_phrase(tail))
}

fn is_secrecy_warning_clause(words: &[String]) -> bool {
    let has_phrase = |pat: &[&str]| {
        words
            .windows(pat.len())
            .any(|w| w.iter().map(String::as_str).eq(pat.iter().copied()))
    };
    has_phrase(&["никому", "не", "передавайте"])
        || has_phrase(&["никому", "не", "сообщайте"])
        || has_phrase(&["не", "передавайте", "никому"])
        || has_phrase(&["не", "сообщайте", "никому"])
        || has_phrase(&["не", "делитесь"])
        || has_phrase(&["храните", "в", "тайне"])
        || has_phrase(&["do", "not", "share"])
        || has_phrase(&["don", "t", "share"])
        || has_phrase(&["dont", "share"])
        || has_phrase(&["never", "share"])
        || has_phrase(&["keep", "it", "private"])
        || has_phrase(&["keep", "this", "private"])
        || has_phrase(&["keep", "it", "secret"])
        || has_phrase(&["keep", "this", "secret"])
}

fn has_secrecy_warning_after(body: &str, end: usize) -> bool {
    let after = &body[end..];
    let clause = extract_clause_after(after, 0);
    if is_secrecy_warning_clause(&tokenize_words(clause)) {
        return true;
    }
    let rest = after[clause.len()..].trim_start_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '.' | '!' | '?' | ';' | ')' | ']' | '}' | '"' | '\'' | '»'
            )
    });
    if rest.is_empty() {
        return false;
    }
    let next_clause = extract_clause_after(rest, 0);
    is_secrecy_warning_clause(&tokenize_words(next_clause))
}

fn has_digital_code_context(body: &str, start: usize, end: usize, ctx: &CandidateContext) -> bool {
    let before_near = near_words(ctx.before_words.iter().rev(), 8);
    let after_near = near_words(ctx.after_words.iter(), 8);

    let has_strong_before = before_near.iter().any(|w| is_strong_code_word(w));
    let has_strong_after = after_near.iter().any(|w| is_strong_code_word(w));

    if has_strong_before || has_strong_after {
        return true;
    }

    // Двухсловное наименование стандарта `3-D Secure` / `3D Secure` рядом с кодом.
    let before_tail_start = ctx.before_words.len().saturating_sub(8);
    let after_head_end = ctx.after_words.len().min(8);
    if has_3d_secure_phrase(&ctx.before_words[before_tail_start..])
        || has_3d_secure_phrase(&ctx.after_words[..after_head_end])
    {
        return true;
    }

    // Явные составные фразы без слова «код»/«OTP»: «проверочное число», «секретное число»,
    // «ключ подтверждения», «одноразовый ключ», «временный ключ» (до или после кода).
    if has_code_noun_pair(&before_near) || has_code_noun_pair(&after_near) {
        return true;
    }

    // Сочетания вида `confirmation number` / `security number` без шумового существительного
    // (`order`, `booking`, `flight` и т.п.) непосредственно перед определителем.
    if has_auth_number_phrase(&ctx.before_words[before_tail_start..])
        || has_auth_number_phrase(&ctx.after_words[..after_head_end])
    {
        return true;
    }

    // Стрелочный разделитель после заголовка проверки (`2-step check -> 490173`).
    if is_auth_arrow_prompt(body, start, &ctx.before_words) {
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

    // Контекст подтверждения/проверки в сочетании с предупреждением о неразглашении после кода.
    if has_support_any && has_secrecy_warning_after(body, end) {
        return true;
    }

    // Короткий заголовок авторизации на предыдущей строке (`MedDemo 2FA\nEnter 942-018`)
    // либо отдельная строка с кодом сразу после заголовка с двоеточием.
    if (has_verb_before && previous_line_is_auth_header_line(body, start, false))
        || (candidate_is_own_line(body, start, end)
            && previous_line_is_auth_header_line(body, start, true))
    {
        return true;
    }

    // Явно выделенное обратными кавычками число после глагола ввода (`enter `573820``).
    if has_verb_before && is_backtick_wrapped(body, start, end) {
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
