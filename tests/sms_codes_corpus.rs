#[path = "support/sms_codes_corpus.rs"]
mod corpus;

use corpus::{
    CorpusCase, CorpusFile, CorpusMatch, CorpusSource, CoverageReport, normalize_template,
    validate_combined, validate_corpus,
};

fn sample_source() -> CorpusSource {
    CorpusSource {
        id: "sms-ru".to_string(),
        name: "SMS.RU".to_string(),
        url: "https://sms.ru/articles/shablony-sms".to_string(),
    }
}

fn sample_case(id: &str, family: &str, category: &str, text: &str) -> CorpusCase {
    CorpusCase {
        id: id.to_string(),
        lang: "ru".to_string(),
        family: family.to_string(),
        category: category.to_string(),
        source: "sms-ru".to_string(),
        text: text.to_string(),
        matches: Vec::new(),
        expected_buttons: Vec::new(),
    }
}

fn sample_corpus(split: &str, cases: Vec<CorpusCase>) -> CorpusFile {
    CorpusFile {
        version: "1.0.0".to_string(),
        split: split.to_string(),
        sources: vec![sample_source()],
        cases,
    }
}

#[test]
fn rejects_metadata_and_duplicate_id_errors() {
    let mut file = sample_corpus(
        "invalid",
        vec![
            sample_case("c-1", "fam-1", "negative", "Заказ 12345 подтверждён"),
            sample_case("c-1", "fam-2", "negative", "Доставка завтра к обеду"),
        ],
    );
    file.version = "   ".to_string();
    file.cases[1].lang = "de".to_string();
    file.cases[1].category = "unknown".to_string();
    file.cases[1].source = "missing".to_string();
    file.cases[1].family = String::new();

    let errors = validate_corpus(&file).expect_err("must reject invalid metadata");
    let joined = errors.join("\n");
    assert!(joined.contains("version"), "{joined}");
    assert!(joined.contains("split"), "{joined}");
    assert!(joined.contains("duplicate id"), "{joined}");
    assert!(joined.contains("lang"), "{joined}");
    assert!(joined.contains("category"), "{joined}");
    assert!(joined.contains("source"), "{joined}");
    assert!(joined.contains("family"), "{joined}");
}

#[test]
fn rejects_duplicate_text_after_whitespace_normalization() {
    let file = sample_corpus(
        "main",
        vec![
            sample_case("c-1", "fam-1", "negative", "Ваш   заказ\nготов"),
            sample_case("c-2", "fam-2", "negative", "  Ваш заказ готов  "),
        ],
    );

    let errors = validate_corpus(&file).expect_err("must reject duplicate text");
    assert!(
        errors.iter().any(|e| e.contains("duplicate text")),
        "{errors:?}"
    );
}

#[test]
fn rejects_unknown_json_fields() {
    let raw = r#"{
      "version": "1.0.0",
      "split": "main",
      "extra": true,
      "sources": [],
      "cases": []
    }"#;
    assert!(serde_json::from_str::<CorpusFile>(raw).is_err());
}

fn matched_case(
    id: &str,
    family: &str,
    category: &str,
    text: &str,
    matches: Vec<CorpusMatch>,
    expected_buttons: Vec<&str>,
) -> CorpusCase {
    CorpusCase {
        id: id.to_string(),
        lang: "ru".to_string(),
        family: family.to_string(),
        category: category.to_string(),
        source: "sms-ru".to_string(),
        text: text.to_string(),
        matches,
        expected_buttons: expected_buttons.into_iter().map(str::to_string).collect(),
    }
}

#[test]
fn rejects_invalid_byte_bounds_and_utf8_boundary_split() {
    let text = "Код: 012345";
    let file = sample_corpus(
        "main",
        vec![
            matched_case(
                "c-oob",
                "fam-1",
                "digital",
                text,
                vec![CorpusMatch {
                    byte_start: 8,
                    byte_end: 99,
                    substring: "012345".to_string(),
                    copy_value: "012345".to_string(),
                }],
                vec!["012345"],
            ),
            matched_case(
                "c-utf8",
                "fam-2",
                "digital",
                "Код: 012345",
                vec![CorpusMatch {
                    byte_start: 1,
                    byte_end: 4,
                    substring: "о".to_string(),
                    copy_value: "о".to_string(),
                }],
                vec!["о"],
            ),
            matched_case(
                "c-empty-range",
                "fam-3",
                "digital",
                "Code 012345",
                vec![CorpusMatch {
                    byte_start: 5,
                    byte_end: 5,
                    substring: String::new(),
                    copy_value: String::new(),
                }],
                vec![""],
            ),
        ],
    );

    let errors = validate_corpus(&file).expect_err("must reject invalid bounds");
    let joined = errors.join("\n");
    assert!(
        joined.contains("c-oob") && joined.contains("bounds"),
        "{joined}"
    );
    assert!(
        joined.contains("c-utf8") && joined.contains("UTF-8 boundary"),
        "{joined}"
    );
    assert!(
        joined.contains("c-empty-range") && joined.contains("bounds"),
        "{joined}"
    );
}

#[test]
fn rejects_substring_mismatch_and_overlapping_or_unordered_matches() {
    let text = "Code 123456 and 654321";
    let file = sample_corpus(
        "main",
        vec![
            matched_case(
                "c-sub",
                "fam-1",
                "digital",
                text,
                vec![CorpusMatch {
                    byte_start: 5,
                    byte_end: 11,
                    substring: "999999".to_string(),
                    copy_value: "999999".to_string(),
                }],
                vec!["999999"],
            ),
            matched_case(
                "c-overlap",
                "fam-2",
                "multi_or_repeat",
                text,
                vec![
                    CorpusMatch {
                        byte_start: 5,
                        byte_end: 11,
                        substring: "123456".to_string(),
                        copy_value: "123456".to_string(),
                    },
                    CorpusMatch {
                        byte_start: 10,
                        byte_end: 11,
                        substring: "6".to_string(),
                        copy_value: "6".to_string(),
                    },
                ],
                vec!["123456", "6"],
            ),
            matched_case(
                "c-order",
                "fam-3",
                "multi_or_repeat",
                text,
                vec![
                    CorpusMatch {
                        byte_start: 16,
                        byte_end: 22,
                        substring: "654321".to_string(),
                        copy_value: "654321".to_string(),
                    },
                    CorpusMatch {
                        byte_start: 5,
                        byte_end: 11,
                        substring: "123456".to_string(),
                        copy_value: "123456".to_string(),
                    },
                ],
                vec!["654321", "123456"],
            ),
        ],
    );

    let errors = validate_corpus(&file).expect_err("must reject mismatch and overlap");
    let joined = errors.join("\n");
    assert!(
        joined.contains("c-sub") && joined.contains("substring"),
        "{joined}"
    );
    assert!(
        joined.contains("c-overlap") && joined.contains("overlap"),
        "{joined}"
    );
    assert!(
        joined.contains("c-order") && joined.contains("overlap"),
        "{joined}"
    );
}

#[test]
fn rejects_invalid_copy_value_normalization_and_accepts_delimited_3_3() {
    let valid_text = "Your code is 012-345";
    let valid = sample_corpus(
        "main",
        vec![matched_case(
            "c-valid-delim",
            "fam-1",
            "google_and_delimited",
            valid_text,
            vec![CorpusMatch {
                byte_start: 13,
                byte_end: 20,
                substring: "012-345".to_string(),
                copy_value: "012345".to_string(),
            }],
            vec!["012345"],
        )],
    );
    validate_corpus(&valid).expect("DDD-DDD -> DDDDDD must be accepted");

    let invalid = sample_corpus(
        "main",
        vec![
            matched_case(
                "c-bad-g",
                "fam-1",
                "google_and_delimited",
                "G-012345 is your code",
                vec![CorpusMatch {
                    byte_start: 0,
                    byte_end: 8,
                    substring: "G-012345".to_string(),
                    copy_value: "012345".to_string(),
                }],
                vec!["012345"],
            ),
            matched_case(
                "c-bad-delim",
                "fam-2",
                "google_and_delimited",
                "Your code: 12-3456",
                vec![CorpusMatch {
                    byte_start: 11,
                    byte_end: 18,
                    substring: "12-3456".to_string(),
                    copy_value: "123456".to_string(),
                }],
                vec!["123456"],
            ),
        ],
    );

    let errors = validate_corpus(&invalid).expect_err("must reject non-3-3 normalization");
    let joined = errors.join("\n");
    assert!(
        joined.contains("c-bad-g") && joined.contains("copy_value"),
        "{joined}"
    );
    assert!(
        joined.contains("c-bad-delim") && joined.contains("copy_value"),
        "{joined}"
    );
}

#[test]
fn rejects_button_mismatch_and_category_inconsistency() {
    let text = "Код: Ab12Cd и ab12cd и 012-345";
    let file = sample_corpus(
        "main",
        vec![
            matched_case(
                "c-btn",
                "fam-1",
                "multi_or_repeat",
                text,
                vec![
                    CorpusMatch {
                        byte_start: 8,
                        byte_end: 14,
                        substring: "Ab12Cd".to_string(),
                        copy_value: "Ab12Cd".to_string(),
                    },
                    CorpusMatch {
                        byte_start: 18,
                        byte_end: 24,
                        substring: "ab12cd".to_string(),
                        copy_value: "ab12cd".to_string(),
                    },
                ],
                vec!["Ab12Cd"],
            ),
            matched_case(
                "c-neg-with-match",
                "fam-2",
                "negative",
                "Заказ 12345",
                vec![CorpusMatch {
                    byte_start: 11,
                    byte_end: 16,
                    substring: "12345".to_string(),
                    copy_value: "12345".to_string(),
                }],
                vec!["12345"],
            ),
            matched_case(
                "c-pos-empty",
                "fam-3",
                "digital",
                "Просто текст",
                vec![],
                vec![],
            ),
            matched_case(
                "c-multi-one",
                "fam-4",
                "multi_or_repeat",
                "Код 98765",
                vec![CorpusMatch {
                    byte_start: 7,
                    byte_end: 12,
                    substring: "98765".to_string(),
                    copy_value: "98765".to_string(),
                }],
                vec!["98765"],
            ),
        ],
    );

    let errors = validate_corpus(&file).expect_err("must reject button and category errors");
    let joined = errors.join("\n");
    assert!(
        joined.contains("c-btn") && joined.contains("expected_buttons"),
        "{joined}"
    );
    assert!(
        joined.contains("c-neg-with-match") && joined.contains("negative"),
        "{joined}"
    );
    assert!(
        joined.contains("c-pos-empty") && joined.contains("digital"),
        "{joined}"
    );
    assert!(
        joined.contains("c-multi-one") && joined.contains("multi_or_repeat"),
        "{joined}"
    );
}

#[test]
fn verifies_utf16_offset_and_length_with_emoji() {
    let text = "🔐 Код: 0042";
    let byte_start = text.find("0042").unwrap();
    let byte_end = byte_start + 4;
    let span = corpus::byte_span_to_utf16(text, byte_start, byte_end).expect("valid utf-16 span");
    // «🔐» занимает 2 единицы UTF-16, « Код: » — 6 единиц -> offset 8, length 4
    assert_eq!(span.offset, 8);
    assert_eq!(span.length, 4);

    let file = sample_corpus(
        "main",
        vec![matched_case(
            "c-emoji",
            "fam-1",
            "webotp_android_intl",
            text,
            vec![CorpusMatch {
                byte_start,
                byte_end,
                substring: "0042".to_string(),
                copy_value: "0042".to_string(),
            }],
            vec!["0042"],
        )],
    );
    validate_corpus(&file).expect("emoji case must validate cleanly");
}

#[test]
fn normalizes_variable_tokens_into_stable_templates() {
    assert_eq!(
        normalize_template("Ваш код: 012345"),
        normalize_template("  ваш   код:\n998877  ")
    );
    assert_eq!(
        normalize_template("Списано 1500 ₽ с карты *4321. См. https://example.com/a/12"),
        normalize_template("Списано 290 USD с карты **9876. См. https://shop.example/b?x=9")
    );
    assert_eq!(
        normalize_template("G-012345 — код Google @example.com"),
        normalize_template("G-987654 — код Google @login.example.org")
    );
    assert_eq!(
        normalize_template("Your code is 012-345 (A7b9X2)"),
        normalize_template("Your code is 987-654 (K3mP8z)")
    );
    assert_eq!(
        normalize_template("<#> Code: 123456\nFA+9qCX9VSu"),
        normalize_template("<#> Code: 654321\naB3dE5fG7hJ")
    );
    assert_ne!(
        normalize_template("Ваш код входа: 123456"),
        normalize_template("Пароль для подтверждения: 123456")
    );
}

#[test]
fn rejects_combined_overlap_and_quota_shortfalls_without_leaking_text() {
    let main = sample_corpus(
        "main",
        vec![
            sample_case("m-1", "main-fam-shared", "negative", "Заказ 111222 готов"),
            sample_case("m-2", "main-fam-tpl", "negative", "Оплата 500 ₽ прошла"),
            sample_case("m-3", "main-fam-text", "negative", "SECRET_MARKER_SMS_TEXT"),
        ],
    );
    let holdout = sample_corpus(
        "holdout",
        vec![
            sample_case("m-1", "hold-fam-1", "negative", "Билет 333444 оформлен"),
            sample_case(
                "h-2",
                "main-fam-shared",
                "negative",
                "Скидка действует до завтра",
            ),
            sample_case("h-3", "hold-fam-3", "negative", "Оплата 900 USD прошла"),
            sample_case("h-4", "hold-fam-4", "negative", "SECRET_MARKER_SMS_TEXT"),
        ],
    );

    let errors = validate_combined(&main, &holdout).expect_err("must reject overlap and quotas");
    let joined = errors.join("\n");
    assert!(joined.contains("id overlaps with main"), "{joined}");
    assert!(
        joined.contains("family 'main-fam-shared' overlaps"),
        "{joined}"
    );
    assert!(joined.contains("text overlaps with main"), "{joined}");
    assert!(
        joined.contains("normalized template overlaps with main"),
        "{joined}"
    );
    assert!(joined.contains("outside 320..=500"), "{joined}");
    assert!(joined.contains("below minimum"), "{joined}");
    assert!(!joined.contains("SECRET_MARKER_SMS_TEXT"), "{joined}");

    let report = CoverageReport::build(&main, Some(&holdout)).to_string();
    assert!(report.contains("main: total=3"), "{report}");
    assert!(report.contains("holdout: total=4"), "{report}");
    assert!(report.contains("combined: total=7"), "{report}");
    assert!(!report.contains("SECRET_MARKER_SMS_TEXT"), "{report}");
}

fn load_corpus(path: &std::path::Path) -> CorpusFile {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!("failed to read corpus file {}: {e}", path.display());
    });
    serde_json::from_str(&raw).unwrap_or_else(|e| {
        panic!("failed to parse corpus file {}: {e}", path.display());
    })
}

fn main_corpus_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("sms_codes")
        .join("corpus.json")
}

#[test]
fn main_corpus_is_valid() {
    let main = load_corpus(&main_corpus_path());
    assert_eq!(main.split, "main");
    if let Err(errors) = validate_corpus(&main) {
        panic!("main corpus validation failed:\n{}", errors.join("\n"));
    }

    let report = CoverageReport::build(&main, None);
    println!("{report}");

    assert_eq!(report.main.total, 492);
    assert!((corpus::COMBINED_MIN_TOTAL..=corpus::COMBINED_MAX_TOTAL).contains(&report.main.total));
    assert_eq!(report.main.by_lang.get("ru").copied(), Some(246));
    assert_eq!(report.main.by_lang.get("en").copied(), Some(246));
    assert_eq!(report.main.by_category.get("digital").copied(), Some(88));
    assert_eq!(
        report.main.by_category.get("google_and_delimited").copied(),
        Some(48)
    );
    assert_eq!(
        report.main.by_category.get("alphanumeric").copied(),
        Some(48)
    );
    assert_eq!(
        report.main.by_category.get("banking_with_noise").copied(),
        Some(62)
    );
    assert_eq!(
        report.main.by_category.get("multi_or_repeat").copied(),
        Some(48)
    );
    assert_eq!(
        report.main.by_category.get("webotp_android_intl").copied(),
        Some(48)
    );
    assert_eq!(report.main.by_category.get("negative").copied(), Some(150));
    for &(cat, min_count) in corpus::COMBINED_CATEGORY_MINS {
        let count = report.main.by_category.get(cat).copied().unwrap_or(0);
        assert!(
            count >= min_count,
            "category {cat} below minimum {min_count}: {count}"
        );
    }
    assert_eq!(report.main.unique_families, 492);
}

#[test]
fn combined_corpus_with_optional_holdout() {
    let main = load_corpus(&main_corpus_path());
    match std::env::var_os("SMS_CODES_HOLDOUT_PATH") {
        Some(holdout_path) => {
            let holdout = load_corpus(std::path::Path::new(&holdout_path));
            let report = match validate_combined(&main, &holdout) {
                Ok(report) => report,
                Err(errors) => {
                    panic!("combined corpus validation failed:\n{}", errors.join("\n"));
                }
            };
            println!("{report}");
        }
        None => {
            if let Err(errors) = validate_corpus(&main) {
                panic!("main corpus validation failed:\n{}", errors.join("\n"));
            }
            let report = CoverageReport::build(&main, None);
            println!("{report}");
        }
    }
}

#[test]
fn rejects_holdout_split_mismatch_in_combined_validation() {
    let main = sample_corpus(
        "holdout",
        vec![sample_case(
            "m-1",
            "fam-m",
            "negative",
            "Уведомление без кода",
        )],
    );
    let holdout = sample_corpus(
        "main",
        vec![sample_case(
            "h-1",
            "fam-h",
            "negative",
            "Другое сообщение без числа",
        )],
    );
    let errors = validate_combined(&main, &holdout).expect_err("must reject swapped splits");
    let joined = errors.join("\n");
    assert!(joined.contains("expected main split"), "{joined}");
    assert!(joined.contains("expected holdout split"), "{joined}");
}
