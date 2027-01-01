use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const VALID_SPLITS: &[&str] = &["main", "holdout"];
pub const VALID_LANGS: &[&str] = &["ru", "en"];
pub const VALID_CATEGORIES: &[&str] = &[
    "digital",
    "google_and_delimited",
    "alphanumeric",
    "banking_with_noise",
    "multi_or_repeat",
    "webotp_android_intl",
    "negative",
];

pub const COMBINED_MIN_TOTAL: usize = 320;
pub const COMBINED_MAX_TOTAL: usize = 500;
pub const COMBINED_CATEGORY_MINS: &[(&str, usize)] = &[
    ("digital", 60),
    ("google_and_delimited", 30),
    ("alphanumeric", 30),
    ("banking_with_noise", 40),
    ("multi_or_repeat", 30),
    ("webotp_android_intl", 30),
    ("negative", 100),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusFile {
    pub version: String,
    pub split: String,
    pub sources: Vec<CorpusSource>,
    pub cases: Vec<CorpusCase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusSource {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusCase {
    pub id: String,
    pub lang: String,
    pub family: String,
    pub category: String,
    pub source: String,
    pub text: String,
    pub matches: Vec<CorpusMatch>,
    pub expected_buttons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorpusMatch {
    pub byte_start: usize,
    pub byte_end: usize,
    pub substring: String,
    pub copy_value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utf16Span {
    pub offset: usize,
    pub length: usize,
}

pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn byte_span_to_utf16(
    text: &str,
    byte_start: usize,
    byte_end: usize,
) -> Result<Utf16Span, String> {
    if byte_start >= byte_end || byte_end > text.len() {
        return Err("invalid byte bounds".to_string());
    }
    if !text.is_char_boundary(byte_start) || !text.is_char_boundary(byte_end) {
        return Err("range splits UTF-8 boundary".to_string());
    }

    let expected = &text[byte_start..byte_end];
    let offset = text[..byte_start].encode_utf16().count();
    let length = expected.encode_utf16().count();
    let units: Vec<u16> = text.encode_utf16().collect();
    let Some(slice) = units.get(offset..offset + length) else {
        return Err("UTF-16 range out of bounds".to_string());
    };
    let decoded =
        String::from_utf16(slice).map_err(|_| "UTF-16 range splits surrogate pair".to_string())?;
    if decoded != expected {
        return Err("UTF-16 round-trip mismatch".to_string());
    }

    Ok(Utf16Span { offset, length })
}

pub fn is_delimited_3_3(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 7
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b'-'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
}

pub fn expected_buttons_for(matches: &[CorpusMatch]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut buttons = Vec::new();
    for m in matches {
        if seen.insert(m.copy_value.as_str()) {
            buttons.push(m.copy_value.clone());
        }
    }
    buttons
}

pub fn validate_corpus(corpus: &CorpusFile) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    if corpus.version.trim().is_empty() {
        errors.push("version must not be empty".to_string());
    }
    if !VALID_SPLITS.contains(&corpus.split.as_str()) {
        errors.push(format!("invalid split: {}", corpus.split));
    }
    if corpus.sources.is_empty() {
        errors.push("sources must not be empty".to_string());
    }
    if corpus.cases.is_empty() {
        errors.push("cases must not be empty".to_string());
    }

    let mut source_ids = BTreeSet::new();
    for (idx, src) in corpus.sources.iter().enumerate() {
        if src.id.trim().is_empty() {
            errors.push(format!("source[{idx}]: id must not be empty"));
        } else if !source_ids.insert(src.id.as_str()) {
            errors.push(format!("duplicate source id: {}", src.id));
        }
        if src.name.trim().is_empty() {
            errors.push(format!("source[{idx}]: name must not be empty"));
        }
        if src.url.trim().is_empty() {
            errors.push(format!("source[{idx}]: url must not be empty"));
        }
    }

    let mut case_ids = BTreeSet::new();
    let mut case_families = BTreeSet::new();
    let mut seen_texts = BTreeMap::<String, &str>::new();
    for (idx, case) in corpus.cases.iter().enumerate() {
        let label = if case.id.trim().is_empty() {
            format!("case[{idx}]")
        } else {
            case.id.trim().to_string()
        };

        if case.id.trim().is_empty() {
            errors.push(format!("{label}: id must not be empty"));
        } else {
            if case.id != case.id.trim() {
                errors.push(format!(
                    "{label}: id must not have leading or trailing whitespace"
                ));
            }
            if !case_ids.insert(case.id.trim()) {
                errors.push(format!("{label}: duplicate id"));
            }
        }
        if case.family.trim().is_empty() {
            errors.push(format!("{label}: family must not be empty"));
        } else {
            if case.family != case.family.trim() {
                errors.push(format!(
                    "{label}: family must not have leading or trailing whitespace"
                ));
            }
            if !case_families.insert(case.family.trim()) {
                errors.push(format!("{label}: duplicate family"));
            }
        }
        if !VALID_LANGS.contains(&case.lang.as_str()) {
            errors.push(format!("{label}: invalid lang: {}", case.lang));
        }
        if !VALID_CATEGORIES.contains(&case.category.as_str()) {
            errors.push(format!("{label}: invalid category: {}", case.category));
        }
        if !source_ids.contains(case.source.as_str()) {
            errors.push(format!("{label}: unknown source: {}", case.source));
        }
        if case.text.trim().is_empty() {
            errors.push(format!("{label}: text must not be empty"));
        } else {
            let norm = collapse_whitespace(&case.text);
            if let Some(prev_id) = seen_texts.insert(norm, label_ref(&case.id)) {
                errors.push(format!("{label}: duplicate text (matches {prev_id})"));
            }
        }

        let mut prev_end: Option<usize> = None;
        for (m_idx, m) in case.matches.iter().enumerate() {
            if let Some(prev) = prev_end
                && m.byte_start < prev
            {
                errors.push(format!(
                    "{label}: match[{m_idx}] overlaps or precedes previous match ({} < {prev})",
                    m.byte_start
                ));
            }
            prev_end = Some(m.byte_end);

            if m.byte_start >= m.byte_end || m.byte_end > case.text.len() {
                errors.push(format!(
                    "{label}: match[{m_idx}] invalid byte bounds ({}..{}, len={})",
                    m.byte_start,
                    m.byte_end,
                    case.text.len()
                ));
                continue;
            }
            if !case.text.is_char_boundary(m.byte_start) || !case.text.is_char_boundary(m.byte_end)
            {
                errors.push(format!(
                    "{label}: match[{m_idx}] splits UTF-8 boundary ({}..{})",
                    m.byte_start, m.byte_end
                ));
                continue;
            }

            let actual = &case.text[m.byte_start..m.byte_end];
            if actual != m.substring {
                errors.push(format!(
                    "{label}: match[{m_idx}] substring does not match text slice at {}..{}",
                    m.byte_start, m.byte_end
                ));
            }
            if m.substring.is_empty() || m.copy_value.is_empty() {
                errors.push(format!(
                    "{label}: match[{m_idx}] substring and copy_value must not be empty"
                ));
            }
            if let Err(err) = byte_span_to_utf16(&case.text, m.byte_start, m.byte_end) {
                errors.push(format!("{label}: match[{m_idx}] {err}"));
            }

            if is_google_prefixed_code(&m.substring) {
                errors.push(format!(
                    "{label}: match[{m_idx}] Google code substring must exclude 'G-' prefix"
                ));
            } else if is_delimited_3_3(&m.substring) {
                let expected_copy = format!("{}{}", &m.substring[..3], &m.substring[4..7]);
                if m.copy_value != expected_copy {
                    errors.push(format!(
                        "{label}: match[{m_idx}] delimited 3-3 copy_value must strip hyphen"
                    ));
                }
            } else if m.copy_value != m.substring {
                errors.push(format!(
                    "{label}: match[{m_idx}] invalid copy_value normalization"
                ));
            }
        }

        let expected_btns = expected_buttons_for(&case.matches);
        if case.expected_buttons != expected_btns {
            errors.push(format!(
                "{label}: expected_buttons mismatch (got {} items, expected {} items)",
                case.expected_buttons.len(),
                expected_btns.len()
            ));
        }

        if case.category == "negative" {
            if !case.matches.is_empty() || !case.expected_buttons.is_empty() {
                errors.push(format!(
                    "{label}: negative category must have empty matches and expected_buttons"
                ));
            }
        } else if VALID_CATEGORIES.contains(&case.category.as_str()) {
            if case.matches.is_empty() || case.expected_buttons.is_empty() {
                errors.push(format!(
                    "{label}: category {} must have non-empty matches and expected_buttons",
                    case.category
                ));
            }
            if case.category == "multi_or_repeat" && case.matches.len() < 2 {
                errors.push(format!(
                    "{label}: multi_or_repeat category requires at least 2 matches"
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn is_google_prefixed_code(s: &str) -> bool {
    let Some(digits) = s.strip_prefix("G-") else {
        return false;
    };
    digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit())
}

fn label_ref(id: &str) -> &str {
    if id.trim().is_empty() {
        "<empty-id>"
    } else {
        id
    }
}

/// Нормализует переменные внутри текста SMS, чтобы выявлять совпадающие
/// формулировки между основной и контрольной выборками и считать число
/// уникальных шаблонов в отчёте о покрытии.
pub fn normalize_template(text: &str) -> String {
    let has_hash_tag = text.contains("<#>");
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let last_idx = tokens.len().saturating_sub(1);

    let mut out = Vec::with_capacity(tokens.len());
    for (idx, raw) in tokens.iter().enumerate() {
        if has_hash_tag && idx == last_idx && is_android_hash_token(raw) {
            out.push("<HASH>".to_string());
            continue;
        }
        out.push(normalize_token(raw));
    }

    collapse_amount_tokens(&out)
}

fn is_android_hash_token(token: &str) -> bool {
    let trimmed = token.trim_matches(['.', ',', ';', ':', '!', '?']);
    trimmed.len() == 11
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
}

fn normalize_token(raw: &str) -> String {
    if raw == "<#>" {
        return "<#>".to_string();
    }

    let leading_len = raw
        .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\'' | '«' | '`'))
        .unwrap_or(raw.len());
    let leading = &raw[..leading_len];
    let rest = &raw[leading_len..];
    let trimmed = rest.trim_end_matches([
        '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'', '»', '`',
    ]);
    let trailing = &rest[trimmed.len()..];

    let core = if trimmed.is_empty() {
        return raw.to_lowercase();
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        "<URL>".to_string()
    } else if let Some(domain) = trimmed.strip_prefix('@')
        && is_domain_like(domain)
    {
        "@<DOMAIN>".to_string()
    } else if is_domain_like(trimmed) {
        "<DOMAIN>".to_string()
    } else if is_card_mask(trimmed) {
        "<CARD>".to_string()
    } else if let Some(digits) = trimmed.strip_prefix("G-")
        && digits.len() >= 4
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        "<G_CODE>".to_string()
    } else if is_delimited_3_3(trimmed) {
        "<DELIM_CODE>".to_string()
    } else if is_currency_prefixed_number(trimmed) {
        "<AMOUNT>".to_string()
    } else if is_mixed_alnum_code(trimmed) {
        "<ALNUM>".to_string()
    } else {
        replace_digit_runs(trimmed)
    };

    format!(
        "{}{core}{}",
        leading.to_lowercase(),
        trailing.to_lowercase()
    )
}

fn is_domain_like(s: &str) -> bool {
    if !s.contains('.') || s.contains('/') || s.contains('?') {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    let tld = parts[parts.len() - 1];
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn is_card_mask(s: &str) -> bool {
    let mut stars = 0usize;
    let mut dots = 0usize;
    let mut digits = 0usize;
    let mut only_mask = true;
    for ch in s.chars() {
        match ch {
            '*' => stars += 1,
            '•' | '·' => dots += 1,
            c if c.is_ascii_digit() => digits += 1,
            '-' => {}
            _ => {
                only_mask = false;
                break;
            }
        }
    }
    only_mask && (stars >= 1 || dots >= 1) && (digits >= 4 || stars >= 4 || dots >= 4)
}

fn is_currency_prefixed_number(s: &str) -> bool {
    let rest = s
        .strip_prefix('$')
        .or_else(|| s.strip_prefix('€'))
        .or_else(|| s.strip_prefix('£'))
        .or_else(|| s.strip_prefix('₽'));
    let Some(rest) = rest else {
        return false;
    };
    !rest.is_empty()
        && rest.bytes().any(|b| b.is_ascii_digit())
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b','))
}

fn is_mixed_alnum_code(s: &str) -> bool {
    let core = s.strip_prefix('#').unwrap_or(s);
    if !(4..=12).contains(&core.len()) {
        return false;
    }
    let has_letter = core.bytes().any(|b| b.is_ascii_alphabetic());
    let has_digit = core.bytes().any(|b| b.is_ascii_digit());
    let valid_chars = core.bytes().all(|b| b.is_ascii_alphanumeric());
    has_letter && has_digit && valid_chars
}

fn replace_digit_runs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_digits = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push_str("<NUM>");
                in_digits = true;
            }
        } else {
            in_digits = false;
            out.extend(ch.to_lowercase());
        }
    }
    out
}

fn is_currency_word(s: &str) -> bool {
    let clean = s.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
    matches!(
        clean,
        "₽" | "$" | "€" | "£" | "rub" | "usd" | "eur" | "gbp" | "руб"
    )
}

fn is_num_like_token(s: &str) -> bool {
    let clean = s.trim_start_matches('(');
    clean == "<NUM>" || clean == "<NUM>.<NUM>" || clean == "<NUM>,<NUM>"
}

fn collapse_amount_tokens(tokens: &[String]) -> String {
    let mut merged = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "<AMOUNT>" {
            merged.push("<AMOUNT>".to_string());
            i += 1;
            continue;
        }
        if i + 1 < tokens.len() && is_num_like_token(&tokens[i]) && is_currency_word(&tokens[i + 1])
        {
            let lead = if tokens[i].starts_with('(') { "(" } else { "" };
            let trail = tokens[i + 1].trim_start_matches(|c: char| {
                !matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')')
            });
            merged.push(format!("{lead}<AMOUNT>{trail}"));
            i += 2;
            continue;
        }
        merged.push(tokens[i].clone());
        i += 1;
    }
    merged.join(" ")
}

struct AggregatedCounts {
    total: usize,
    by_lang: BTreeMap<String, usize>,
    by_category: BTreeMap<String, usize>,
    by_source: BTreeMap<String, usize>,
    unique_families: usize,
    unique_templates: usize,
}

fn aggregate_cases<'a>(cases: impl IntoIterator<Item = &'a CorpusCase>) -> AggregatedCounts {
    let mut by_lang = BTreeMap::new();
    let mut by_category = BTreeMap::new();
    let mut by_source = BTreeMap::new();
    let mut families = BTreeSet::new();
    let mut templates = BTreeSet::new();
    let mut total = 0usize;

    for lang in VALID_LANGS {
        by_lang.insert((*lang).to_string(), 0);
    }
    for cat in VALID_CATEGORIES {
        by_category.insert((*cat).to_string(), 0);
    }

    for case in cases {
        total += 1;
        *by_lang.entry(case.lang.clone()).or_insert(0) += 1;
        *by_category.entry(case.category.clone()).or_insert(0) += 1;
        *by_source.entry(case.source.clone()).or_insert(0) += 1;
        families.insert(case.family.as_str());
        templates.insert(normalize_template(&case.text));
    }

    AggregatedCounts {
        total,
        by_lang,
        by_category,
        by_source,
        unique_families: families.len(),
        unique_templates: templates.len(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitStats {
    pub split: String,
    pub total: usize,
    pub by_lang: BTreeMap<String, usize>,
    pub by_category: BTreeMap<String, usize>,
    pub by_source: BTreeMap<String, usize>,
    pub unique_families: usize,
    pub unique_templates: usize,
}

impl SplitStats {
    pub fn from_corpus(corpus: &CorpusFile) -> Self {
        let counts = aggregate_cases(&corpus.cases);
        Self {
            split: corpus.split.clone(),
            total: counts.total,
            by_lang: counts.by_lang,
            by_category: counts.by_category,
            by_source: counts.by_source,
            unique_families: counts.unique_families,
            unique_templates: counts.unique_templates,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageReport {
    pub main: SplitStats,
    pub holdout: Option<SplitStats>,
    pub total: usize,
    pub combined_by_lang: BTreeMap<String, usize>,
    pub combined_by_category: BTreeMap<String, usize>,
    pub combined_by_source: BTreeMap<String, usize>,
    pub combined_unique_families: usize,
    pub combined_unique_templates: usize,
}

impl CoverageReport {
    pub fn build(main: &CorpusFile, holdout: Option<&CorpusFile>) -> Self {
        let main_stats = SplitStats::from_corpus(main);
        let holdout_stats = holdout.map(SplitStats::from_corpus);
        let combined = aggregate_cases(
            std::iter::once(main)
                .chain(holdout)
                .flat_map(|corpus| corpus.cases.iter()),
        );

        Self {
            main: main_stats,
            holdout: holdout_stats,
            total: combined.total,
            combined_by_lang: combined.by_lang,
            combined_by_category: combined.by_category,
            combined_by_source: combined.by_source,
            combined_unique_families: combined.unique_families,
            combined_unique_templates: combined.unique_templates,
        }
    }
}

impl fmt::Display for CoverageReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "SMS codes corpus coverage report")?;
        writeln!(
            f,
            "  main: total={}, families={}, unique_templates={}",
            self.main.total, self.main.unique_families, self.main.unique_templates
        )?;
        if let Some(h) = &self.holdout {
            writeln!(
                f,
                "  holdout: total={}, families={}, unique_templates={}",
                h.total, h.unique_families, h.unique_templates
            )?;
        } else {
            writeln!(f, "  holdout: not provided")?;
        }
        writeln!(
            f,
            "  combined: total={}, families={}, unique_templates={}",
            self.total, self.combined_unique_families, self.combined_unique_templates
        )?;
        writeln!(f, "  by_lang:")?;
        for lang in VALID_LANGS {
            let m = self.main.by_lang.get(*lang).copied().unwrap_or(0);
            let h = self
                .holdout
                .as_ref()
                .and_then(|s| s.by_lang.get(*lang).copied())
                .unwrap_or(0);
            let c = self.combined_by_lang.get(*lang).copied().unwrap_or(0);
            writeln!(f, "    {lang}: main={m}, holdout={h}, total={c}")?;
        }
        writeln!(f, "  by_category:")?;
        for cat in VALID_CATEGORIES {
            let m = self.main.by_category.get(*cat).copied().unwrap_or(0);
            let h = self
                .holdout
                .as_ref()
                .and_then(|s| s.by_category.get(*cat).copied())
                .unwrap_or(0);
            let c = self.combined_by_category.get(*cat).copied().unwrap_or(0);
            writeln!(f, "    {cat}: main={m}, holdout={h}, total={c}")?;
        }
        writeln!(f, "  by_source:")?;
        for (src, total_count) in &self.combined_by_source {
            let m = self.main.by_source.get(src).copied().unwrap_or(0);
            let h = self
                .holdout
                .as_ref()
                .and_then(|s| s.by_source.get(src).copied())
                .unwrap_or(0);
            writeln!(f, "    {src}: main={m}, holdout={h}, total={total_count}")?;
        }
        Ok(())
    }
}

pub fn validate_combined(
    main: &CorpusFile,
    holdout: &CorpusFile,
) -> Result<CoverageReport, Vec<String>> {
    let mut errors = Vec::new();

    if let Err(mut e) = validate_corpus(main) {
        errors.append(&mut e);
    }
    if let Err(mut e) = validate_corpus(holdout) {
        errors.append(&mut e);
    }
    if main.split != "main" {
        errors.push(format!(
            "expected main split to be 'main', got '{}'",
            main.split
        ));
    }
    if holdout.split != "holdout" {
        errors.push(format!(
            "expected holdout split to be 'holdout', got '{}'",
            holdout.split
        ));
    }

    let main_ids: BTreeSet<&str> = main.cases.iter().map(|c| c.id.as_str()).collect();
    let main_families: BTreeSet<&str> = main.cases.iter().map(|c| c.family.as_str()).collect();
    let main_texts: BTreeMap<String, &str> = main
        .cases
        .iter()
        .map(|c| (collapse_whitespace(&c.text), c.id.as_str()))
        .collect();
    let main_templates: BTreeMap<String, &str> = main
        .cases
        .iter()
        .map(|c| (normalize_template(&c.text), c.id.as_str()))
        .collect();

    for case in &holdout.cases {
        if main_ids.contains(case.id.as_str()) {
            errors.push(format!("{}: id overlaps with main", case.id));
        }
        if main_families.contains(case.family.as_str()) {
            errors.push(format!(
                "{}: family '{}' overlaps with main",
                case.id, case.family
            ));
        }
        let norm_text = collapse_whitespace(&case.text);
        if let Some(main_id) = main_texts.get(&norm_text) {
            errors.push(format!(
                "{}: text overlaps with main case {main_id}",
                case.id
            ));
        }
        let norm_tpl = normalize_template(&case.text);
        if let Some(main_id) = main_templates.get(&norm_tpl) {
            errors.push(format!(
                "{}: normalized template overlaps with main case {main_id}",
                case.id
            ));
        }
    }

    let report = CoverageReport::build(main, Some(holdout));
    if !(COMBINED_MIN_TOTAL..=COMBINED_MAX_TOTAL).contains(&report.total) {
        errors.push(format!(
            "combined total {} is outside {COMBINED_MIN_TOTAL}..={COMBINED_MAX_TOTAL}",
            report.total
        ));
    }
    for (cat, min_count) in COMBINED_CATEGORY_MINS {
        let actual = report.combined_by_category.get(*cat).copied().unwrap_or(0);
        if actual < *min_count {
            errors.push(format!(
                "combined category {cat} count {actual} is below minimum {min_count}"
            ));
        }
    }

    if errors.is_empty() {
        Ok(report)
    } else {
        Err(errors)
    }
}
