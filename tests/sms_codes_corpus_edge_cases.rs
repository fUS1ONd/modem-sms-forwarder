#[path = "support/sms_codes_corpus.rs"]
mod corpus;

use corpus::{
    COMBINED_CATEGORY_MINS, COMBINED_MAX_TOTAL, COMBINED_MIN_TOTAL, CorpusCase, CorpusFile,
    CorpusMatch, CorpusSource, CoverageReport, byte_span_to_utf16, expected_buttons_for,
    normalize_template, validate_combined, validate_corpus,
};
use std::collections::{BTreeMap, BTreeSet};

const PBT_SEED: u64 = 0x5EED_C0DE_0032_2027;

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn sample_source(id: &str) -> CorpusSource {
    CorpusSource {
        id: id.to_string(),
        name: "Synthetic Source".to_string(),
        url: "https://example.com/source".to_string(),
    }
}

fn make_case(
    id: &str,
    family: &str,
    category: &str,
    text: &str,
    matches: Vec<CorpusMatch>,
    expected_buttons: Vec<&str>,
) -> CorpusCase {
    CorpusCase {
        id: id.to_string(),
        lang: "en".to_string(),
        family: family.to_string(),
        category: category.to_string(),
        source: "src-1".to_string(),
        text: text.to_string(),
        matches,
        expected_buttons: expected_buttons.into_iter().map(str::to_string).collect(),
    }
}

fn make_corpus(split: &str, cases: Vec<CorpusCase>) -> CorpusFile {
    CorpusFile {
        version: "1.0.0".to_string(),
        split: split.to_string(),
        sources: vec![sample_source("src-1")],
        cases,
    }
}

fn build_synthetic_case(prefix: &str, idx: usize, category: &str) -> CorpusCase {
    let id = format!("{prefix}-{idx:04}");
    let family = format!("{prefix}-fam-{idx:04}");
    // Уникальное буквенное слово-маркер предотвращает совпадение нормализованных шаблонов.
    let mut tag = String::new();
    let mut n = idx;
    for _ in 0..4 {
        tag.push((b'a' + (n % 26) as u8) as char);
        n /= 26;
    }

    match category {
        "negative" => make_case(
            &id,
            &family,
            "negative",
            &format!("Synthetic notice {prefix} {tag} delivered"),
            vec![],
            vec![],
        ),
        "multi_or_repeat" => {
            let text = format!("Synthetic multi {prefix} {tag} codes 112233 and 445566");
            let s1 = text.find("112233").unwrap();
            let s2 = text.find("445566").unwrap();
            make_case(
                &id,
                &family,
                "multi_or_repeat",
                &text,
                vec![
                    CorpusMatch {
                        byte_start: s1,
                        byte_end: s1 + 6,
                        substring: "112233".to_string(),
                        copy_value: "112233".to_string(),
                    },
                    CorpusMatch {
                        byte_start: s2,
                        byte_end: s2 + 6,
                        substring: "445566".to_string(),
                        copy_value: "445566".to_string(),
                    },
                ],
                vec!["112233", "445566"],
            )
        }
        other => {
            let text = format!("Synthetic {other} {prefix} {tag} code 012345");
            let s = text.find("012345").unwrap();
            make_case(
                &id,
                &family,
                other,
                &text,
                vec![CorpusMatch {
                    byte_start: s,
                    byte_end: s + 6,
                    substring: "012345".to_string(),
                    copy_value: "012345".to_string(),
                }],
                vec!["012345"],
            )
        }
    }
}

fn build_split_pair(main_total: usize, holdout_total: usize) -> (CorpusFile, CorpusFile) {
    let mut categories = Vec::with_capacity(main_total + holdout_total);
    for (cat, min_count) in COMBINED_CATEGORY_MINS {
        for _ in 0..*min_count {
            categories.push(*cat);
        }
    }
    while categories.len() < main_total + holdout_total {
        categories.push("negative");
    }
    categories.truncate(main_total + holdout_total);

    let main_cases = categories[..main_total]
        .iter()
        .enumerate()
        .map(|(idx, cat)| build_synthetic_case("main", idx, cat))
        .collect();
    let holdout_cases = categories[main_total..]
        .iter()
        .enumerate()
        .map(|(idx, cat)| build_synthetic_case("holdout", idx, cat))
        .collect();

    (
        make_corpus("main", main_cases),
        make_corpus("holdout", holdout_cases),
    )
}

// --- Красные catching-тесты ---

#[test]
fn rejects_delimited_3_3_when_copy_value_keeps_hyphen() {
    let text = "Your code is 012-345";
    let start = text.find("012-345").unwrap();
    let corpus = make_corpus(
        "main",
        vec![make_case(
            "c-delim-unstripped",
            "fam-delim-unstripped",
            "google_and_delimited",
            text,
            vec![CorpusMatch {
                byte_start: start,
                byte_end: start + 7,
                substring: "012-345".to_string(),
                copy_value: "012-345".to_string(),
            }],
            vec!["012-345"],
        )],
    );

    let errors = validate_corpus(&corpus)
        .expect_err("DDD-DDD match with unstripped hyphen in copy_value violates spec #29");
    assert!(
        errors.iter().any(|e| e.contains("copy_value")),
        "expected copy_value error, got: {errors:?}"
    );
}

#[test]
fn rejects_empty_cases_in_corpus_and_empty_holdout_in_combined() {
    let empty_corpus = make_corpus("holdout", vec![]);
    assert!(
        validate_corpus(&empty_corpus).is_err(),
        "corpus with zero cases must be rejected"
    );

    let (full_main, empty_holdout) = build_split_pair(COMBINED_MIN_TOTAL, 0);
    assert!(
        validate_combined(&full_main, &empty_holdout).is_err(),
        "validate_combined must not pass when holdout has zero cases"
    );
}

#[test]
fn rejects_untrimmed_id_and_family_bypassing_overlap_checks() {
    let main = make_corpus(
        "main",
        vec![make_case(
            "m-1",
            "shared-family",
            "negative",
            "First unique synthetic message",
            vec![],
            vec![],
        )],
    );
    let holdout = make_corpus(
        "holdout",
        vec![make_case(
            " m-1 ",
            " shared-family ",
            "negative",
            "Second completely different synthetic notice",
            vec![],
            vec![],
        )],
    );

    let errors = validate_combined(&main, &holdout).expect_err("must reject untrimmed overlap");
    let joined = errors.join("\n");
    assert!(
        joined.contains("id") && joined.contains("family"),
        "untrimmed id/family must not bypass overlap or metadata checks: {joined}"
    );
}

#[test]
fn normalizes_currency_amount_with_trailing_dot_and_parentheses_consistently() {
    assert_eq!(
        normalize_template("Charged $15.00. Code: 123456"),
        normalize_template("Charged 15.00 USD. Code: 654321"),
        "prefix and suffix currency amounts before a period must normalize identically"
    );
    assert_eq!(
        normalize_template("Charged ($15.00) for order"),
        normalize_template("Charged (15.00 USD) for order"),
        "parenthesized currency amounts must preserve opening parenthesis"
    );
}

// --- Детерминированные PBT-тесты (без внешних крейтов) ---

#[test]
fn pbt_byte_span_to_utf16_roundtrips_and_rejects_invalid_bounds() {
    let alphabet = [
        "a",
        "Z",
        "0",
        " ",
        "\r\n",
        "\u{00A0}",
        "\u{200B}",
        "Д",
        "я",
        "₽",
        "—",
        "🔐",
        "🚀",
        "👨‍👩‍👧",
    ];
    let mut rng = XorShift64::new(PBT_SEED);

    for _ in 0..80 {
        let count = 1 + rng.gen_range(12);
        let mut text = String::new();
        for _ in 0..count {
            text.push_str(alphabet[rng.gen_range(alphabet.len())]);
        }

        let units: Vec<u16> = text.encode_utf16().collect();
        let boundaries: Vec<usize> = text
            .char_indices()
            .map(|(idx, _)| idx)
            .chain(std::iter::once(text.len()))
            .collect();

        for &start in &boundaries {
            // Пустой диапазон обязан отклоняться.
            assert!(byte_span_to_utf16(&text, start, start).is_err());

            for &end in &boundaries {
                if start < end {
                    let span = byte_span_to_utf16(&text, start, end)
                        .expect("valid UTF-8 char boundaries must produce valid UTF-16 span");
                    assert!(span.length > 0);
                    assert!(span.offset + span.length <= units.len());
                    let decoded =
                        String::from_utf16(&units[span.offset..span.offset + span.length])
                            .expect("UTF-16 slice must not split surrogate pairs");
                    assert_eq!(decoded, &text[start..end]);
                } else {
                    assert!(byte_span_to_utf16(&text, start, end).is_err());
                }
            }
        }

        for byte_idx in 0..text.len() {
            if !text.is_char_boundary(byte_idx) {
                assert!(byte_span_to_utf16(&text, byte_idx, text.len()).is_err());
                if byte_idx > 0 {
                    assert!(byte_span_to_utf16(&text, 0, byte_idx).is_err());
                }
            }
        }
        assert!(byte_span_to_utf16(&text, 0, text.len() + 1).is_err());
    }
}

#[test]
fn pbt_expected_buttons_for_preserves_first_seen_order_and_case_sensitive_uniqueness() {
    let pool = [
        "0042", "012345", "Ab12Cd", "ab12cd", "AB12CD", "987654", "A7b9X2",
    ];
    let mut rng = XorShift64::new(PBT_SEED ^ 0xA5A5_5A5A);

    for _ in 0..200 {
        let len = rng.gen_range(10);
        let mut matches = Vec::with_capacity(len);
        for i in 0..len {
            let val = pool[rng.gen_range(pool.len())];
            matches.push(CorpusMatch {
                byte_start: i * 10,
                byte_end: i * 10 + val.len(),
                substring: val.to_string(),
                copy_value: val.to_string(),
            });
        }

        let buttons = expected_buttons_for(&matches);

        // Инвариант 1: все кнопки уникальны с учётом регистра.
        let unique: BTreeSet<&str> = buttons.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), buttons.len());

        // Инвариант 2: множество кнопок совпадает со множеством copy_value во входе.
        let input_set: BTreeSet<&str> = matches.iter().map(|m| m.copy_value.as_str()).collect();
        assert_eq!(unique, input_set);

        // Инвариант 3: порядок кнопок строго возрастает по индексу первого появления.
        let mut first_pos = BTreeMap::new();
        for (idx, m) in matches.iter().enumerate() {
            first_pos.entry(m.copy_value.as_str()).or_insert(idx);
        }
        for pair in buttons.windows(2) {
            assert!(first_pos[pair[0].as_str()] < first_pos[pair[1].as_str()]);
        }

        // Инвариант 4: идемпотентность на уже дедуплицированном списке.
        let rebuilt: Vec<CorpusMatch> = buttons
            .iter()
            .enumerate()
            .map(|(i, b)| CorpusMatch {
                byte_start: i * 10,
                byte_end: i * 10 + b.len(),
                substring: b.clone(),
                copy_value: b.clone(),
            })
            .collect();
        assert_eq!(expected_buttons_for(&rebuilt), buttons);
    }
}

#[test]
fn pbt_validate_corpus_and_combined_never_leak_sms_text_or_codes() {
    let mut rng = XorShift64::new(PBT_SEED ^ 0xDEAD_BEEF);

    for iter in 0..40 {
        let secret_body = format!("SENTINEL_BODY_{iter}_{:08x}", rng.next_u64() as u32);
        let secret_code = format!("SENTINEL_CODE_{iter}_{:06x}", rng.next_u64() as u32);
        let secret_btn = format!("SENTINEL_BTN_{iter}_{:06x}", rng.next_u64() as u32);

        let text = format!("Prefix {secret_body} value {secret_code}");
        let start = text.find(&secret_code).unwrap();
        let bad_main = make_corpus(
            "main",
            vec![
                make_case(
                    "m-1",
                    "fam-1",
                    "digital",
                    &text,
                    vec![CorpusMatch {
                        byte_start: start,
                        byte_end: start + secret_code.len(),
                        substring: format!("{secret_code}_WRONG"),
                        copy_value: secret_btn.clone(),
                    }],
                    vec![&secret_btn, &secret_code],
                ),
                make_case("m-2", "fam-2", "negative", &text, vec![], vec![]),
            ],
        );
        let bad_holdout = make_corpus(
            "holdout",
            vec![make_case("h-1", "fam-1", "negative", &text, vec![], vec![])],
        );

        let single_errs = validate_corpus(&bad_main).unwrap_err().join("\n");
        let combined_errs = validate_combined(&bad_main, &bad_holdout)
            .unwrap_err()
            .join("\n");
        let report = CoverageReport::build(&bad_main, Some(&bad_holdout)).to_string();

        for output in [&single_errs, &combined_errs, &report] {
            assert!(!output.contains(&secret_body), "leaked SMS body: {output}");
            assert!(!output.contains(&secret_code), "leaked code: {output}");
            assert!(!output.contains(&secret_btn), "leaked button: {output}");
        }
    }
}

// --- Минимальные тесты-убийцы выживших мутантов (M1-M6) ---

#[test]
fn validate_combined_enforces_exact_total_and_category_boundaries() {
    // 320 с точными минимумами по всем категориям -> Ok (убивает M2).
    let (main_320, holdout_320) = build_split_pair(280, COMBINED_MIN_TOTAL - 280);
    let report = validate_combined(&main_320, &holdout_320)
        .expect("exact 320 total with exact category minimums must pass");
    assert_eq!(report.total, COMBINED_MIN_TOTAL);

    // 319 -> Err.
    let (main_319, holdout_319) = build_split_pair(280, COMBINED_MIN_TOTAL - 281);
    assert!(validate_combined(&main_319, &holdout_319).is_err());

    // 500 -> Ok.
    let (main_500, holdout_500) = build_split_pair(280, COMBINED_MAX_TOTAL - 280);
    let report_500 =
        validate_combined(&main_500, &holdout_500).expect("exact 500 combined total must pass");
    assert_eq!(report_500.total, COMBINED_MAX_TOTAL);

    // 501 -> Err (убивает M1).
    let (main_501, holdout_501) = build_split_pair(280, COMBINED_MAX_TOTAL + 1 - 280);
    let errs = validate_combined(&main_501, &holdout_501)
        .expect_err("501 combined total must be rejected");
    assert!(errs.iter().any(|e| e.contains("outside 320..=500")));
}

#[test]
fn validate_corpus_rejects_empty_sources_duplicate_source_id_and_blank_text() {
    // Пустой список sources (убивает M3).
    let mut no_sources = make_corpus("main", vec![]);
    no_sources.sources.clear();
    let errs = validate_corpus(&no_sources).expect_err("empty sources must fail");
    assert!(errs.iter().any(|e| e.contains("sources must not be empty")));

    // Дубликат source.id и пробельный text (убивает M4 и M5).
    let mut dup_and_blank = make_corpus(
        "main",
        vec![make_case(
            "c-blank",
            "fam-blank",
            "negative",
            "  \t\r\n\u{00A0}  ",
            vec![],
            vec![],
        )],
    );
    dup_and_blank.sources.push(sample_source("src-1"));
    let errs =
        validate_corpus(&dup_and_blank).expect_err("duplicate source and blank text must fail");
    let joined = errs.join("\n");
    assert!(joined.contains("duplicate source id"), "{joined}");
    assert!(joined.contains("text must not be empty"), "{joined}");
}

#[test]
fn validate_corpus_rejects_non_hyphen_delimited_3_3_copy_normalization() {
    for (idx, sub) in ["012 345", "012_345", "012\u{2013}345", "٠١٢-٣٤٥"]
        .iter()
        .enumerate()
    {
        let text = format!("Code: {sub}");
        let start = text.find(sub).unwrap();
        let corpus = make_corpus(
            "main",
            vec![make_case(
                &format!("c-sep-{idx}"),
                &format!("fam-sep-{idx}"),
                "google_and_delimited",
                &text,
                vec![CorpusMatch {
                    byte_start: start,
                    byte_end: start + sub.len(),
                    substring: (*sub).to_string(),
                    copy_value: "012345".to_string(),
                }],
                vec!["012345"],
            )],
        );
        let errs = validate_corpus(&corpus)
            .expect_err("only ASCII DDD-DDD with '-' may strip separator in copy_value");
        assert!(
            errs.iter().any(|e| e.contains("copy_value")),
            "expected copy_value error for {sub:?}, got {errs:?}"
        );
    }
}
