#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "support/sms_codes_corpus.rs"]
mod corpus;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;

use corpus::{CorpusFile, CorpusMatch, CorpusSource};
use modem_sms_forwarder::sms_codes;

const SYNTHETIC_HEADER: &str = "Bank 🚀 · SIM 0012\n01.03.2026 13:00:00 МСК\n\n";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CategoryCounts {
    cases: usize,
    tp: usize,
    fp: usize,
    fn_count: usize,
    copy_exact: usize,
    copy_total: usize,
    utf16_valid: usize,
    utf16_total: usize,
    btn_exact: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct FamilyCounts {
    cases: usize,
    tp: usize,
    fp: usize,
    fn_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ErrorRecord {
    id: String,
    category: String,
    family: String,
    fp: usize,
    fn_count: usize,
    copy_mismatch: usize,
    utf16_invalid: usize,
    buttons_mismatch: bool,
}

/// Агрегированный отчёт без текстов SMS, подстрок, кодов и значений кнопок.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EvalReport {
    split: String,
    version: String,
    total_cases: usize,
    tp: usize,
    fp: usize,
    fn_count: usize,
    copy_exact: usize,
    copy_total: usize,
    utf16_valid: usize,
    utf16_total: usize,
    btn_exact: usize,
    negative_fp: usize,
    by_category: BTreeMap<String, CategoryCounts>,
    by_family: BTreeMap<String, FamilyCounts>,
    errors: Vec<ErrorRecord>,
}

impl EvalReport {
    fn precision_pct(&self) -> f64 {
        pct(self.tp, self.tp + self.fp)
    }

    fn recall_pct(&self) -> f64 {
        pct(self.tp, self.tp + self.fn_count)
    }

    fn copy_accuracy_pct(&self) -> f64 {
        pct(self.copy_exact, self.copy_total)
    }

    fn utf16_accuracy_pct(&self) -> f64 {
        pct(self.utf16_valid, self.utf16_total)
    }

    fn btn_accuracy_pct(&self) -> f64 {
        pct(self.btn_exact, self.total_cases)
    }
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        100.0
    } else {
        num as f64 * 100.0 / den as f64
    }
}

impl fmt::Display for EvalReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "SMS codes evaluation report (split={}, version={}, total_cases={})",
            self.split, self.version, self.total_cases
        )?;
        writeln!(
            f,
            "  occurrences: TP={}, FP={}, FN={}",
            self.tp, self.fp, self.fn_count
        )?;
        writeln!(
            f,
            "  precision: {:.2}% ({}/{})",
            self.precision_pct(),
            self.tp,
            self.tp + self.fp
        )?;
        writeln!(
            f,
            "  recall: {:.2}% ({}/{})",
            self.recall_pct(),
            self.tp,
            self.tp + self.fn_count
        )?;
        writeln!(
            f,
            "  copy_value_exact: {:.2}% ({}/{})",
            self.copy_accuracy_pct(),
            self.copy_exact,
            self.copy_total
        )?;
        writeln!(
            f,
            "  utf16_valid: {:.2}% ({}/{})",
            self.utf16_accuracy_pct(),
            self.utf16_valid,
            self.utf16_total
        )?;
        writeln!(
            f,
            "  buttons_exact: {:.2}% ({}/{})",
            self.btn_accuracy_pct(),
            self.btn_exact,
            self.total_cases
        )?;
        writeln!(f, "  negative_fp: {}", self.negative_fp)?;
        writeln!(f, "  by_category:")?;
        for (cat, stats) in &self.by_category {
            writeln!(
                f,
                "    {cat}: cases={}, TP={}, FP={}, FN={}, precision={:.2}%, recall={:.2}%, copy={}/{}, utf16={}/{}, buttons={}/{}",
                stats.cases,
                stats.tp,
                stats.fp,
                stats.fn_count,
                pct(stats.tp, stats.tp + stats.fp),
                pct(stats.tp, stats.tp + stats.fn_count),
                stats.copy_exact,
                stats.copy_total,
                stats.utf16_valid,
                stats.utf16_total,
                stats.btn_exact,
                stats.cases,
            )?;
        }
        writeln!(f, "  by_family:")?;
        for (family, stats) in &self.by_family {
            writeln!(
                f,
                "    {family}: cases={}, TP={}, FP={}, FN={}",
                stats.cases, stats.tp, stats.fp, stats.fn_count
            )?;
        }
        writeln!(f, "  errors ({}):", self.errors.len())?;
        for err in &self.errors {
            writeln!(
                f,
                "    id={} category={} family={} fp={} fn={} copy_mismatch={} utf16_invalid={} buttons_mismatch={}",
                err.id,
                err.category,
                err.family,
                err.fp,
                err.fn_count,
                err.copy_mismatch,
                err.utf16_invalid,
                err.buttons_mismatch
            )?;
        }
        Ok(())
    }
}

fn evaluate_corpus(corpus_file: &CorpusFile) -> EvalReport {
    let mut report = EvalReport {
        split: corpus_file.split.clone(),
        version: corpus_file.version.clone(),
        total_cases: corpus_file.cases.len(),
        tp: 0,
        fp: 0,
        fn_count: 0,
        copy_exact: 0,
        copy_total: 0,
        utf16_valid: 0,
        utf16_total: 0,
        btn_exact: 0,
        negative_fp: 0,
        by_category: BTreeMap::new(),
        by_family: BTreeMap::new(),
        errors: Vec::new(),
    };

    for case in &corpus_file.cases {
        let ext = sms_codes::extract(&case.text);
        let cat = report.by_category.entry(case.category.clone()).or_default();
        cat.cases += 1;

        let expected_by_span: BTreeMap<(usize, usize, &str), &str> = case
            .matches
            .iter()
            .map(|m| {
                (
                    (m.byte_start, m.byte_end, m.substring.as_str()),
                    m.copy_value.as_str(),
                )
            })
            .collect();

        let mut matched_expected = BTreeSet::new();
        let mut case_tp = 0usize;
        let mut case_fp = 0usize;
        let mut case_copy_exact = 0usize;
        let mut case_copy_mismatch = 0usize;

        for m in &ext.matches {
            let Some(sub) = m.slice(&case.text) else {
                case_fp += 1;
                continue;
            };
            let key = (m.byte_start, m.byte_end, sub);
            if let Some(&expected_copy) = expected_by_span.get(&key)
                && matched_expected.insert(key)
            {
                case_tp += 1;
                if m.copy_value == expected_copy {
                    case_copy_exact += 1;
                } else {
                    case_copy_mismatch += 1;
                }
            } else {
                case_fp += 1;
            }
        }

        let case_fn = case.matches.len().saturating_sub(matched_expected.len());

        // Проверяем корректность UTF-16 диапазонов через штатную сборку разметки.
        let full = format!("{SYNTHETIC_HEADER}{}", case.text);
        let full_units: Vec<u16> = full.encode_utf16().collect();
        let case_utf16_total = ext.matches.len();
        let mut case_utf16_valid = 0usize;
        if case_utf16_total > 0
            && let Some(markup) =
                sms_codes::build_markup(&full, SYNTHETIC_HEADER.len(), &case.text, &ext)
            && markup.entities.len() == ext.matches.len()
        {
            for (entity, m) in markup.entities.iter().zip(&ext.matches) {
                if let (Some(sub), Some(slice)) = (
                    m.slice(&case.text),
                    full_units.get(entity.offset..entity.offset + entity.length),
                ) && String::from_utf16(slice).ok().as_deref() == Some(sub)
                {
                    case_utf16_valid += 1;
                }
            }
        }
        let case_utf16_invalid = case_utf16_total.saturating_sub(case_utf16_valid);

        let buttons_exact = ext.buttons == case.expected_buttons;

        report.tp += case_tp;
        report.fp += case_fp;
        report.fn_count += case_fn;
        report.copy_exact += case_copy_exact;
        report.copy_total += case_tp;
        report.utf16_valid += case_utf16_valid;
        report.utf16_total += case_utf16_total;
        if buttons_exact {
            report.btn_exact += 1;
        }
        if case.category == "negative" {
            report.negative_fp += case_fp;
        }

        cat.tp += case_tp;
        cat.fp += case_fp;
        cat.fn_count += case_fn;
        cat.copy_exact += case_copy_exact;
        cat.copy_total += case_tp;
        cat.utf16_valid += case_utf16_valid;
        cat.utf16_total += case_utf16_total;
        if buttons_exact {
            cat.btn_exact += 1;
        }

        let fam = report.by_family.entry(case.family.clone()).or_default();
        fam.cases += 1;
        fam.tp += case_tp;
        fam.fp += case_fp;
        fam.fn_count += case_fn;

        if case_fp > 0
            || case_fn > 0
            || case_copy_mismatch > 0
            || case_utf16_invalid > 0
            || !buttons_exact
        {
            report.errors.push(ErrorRecord {
                id: case.id.clone(),
                category: case.category.clone(),
                family: case.family.clone(),
                fp: case_fp,
                fn_count: case_fn,
                copy_mismatch: case_copy_mismatch,
                utf16_invalid: case_utf16_invalid,
                buttons_mismatch: !buttons_exact,
            });
        }
    }

    report
}

#[test]
fn eval_configured_or_main_corpus() {
    let external_path = std::env::var_os("SMS_CODES_EVAL_CORPUS");
    let (raw, is_external) = match external_path {
        Some(path) => (
            fs::read_to_string(&path).expect("failed to read SMS_CODES_EVAL_CORPUS file"),
            true,
        ),
        None => (
            include_str!("fixtures/sms_codes/corpus.json").to_owned(),
            false,
        ),
    };

    let corpus_file: CorpusFile =
        serde_json::from_str(&raw).expect("evaluation corpus must be valid CorpusFile JSON");
    corpus::validate_corpus(&corpus_file).unwrap_or_else(|errs| {
        panic!("invalid evaluation corpus ({} errors)", errs.len());
    });

    let report = evaluate_corpus(&corpus_file);
    print!("{report}");

    if !is_external {
        assert_eq!(report.total_cases, 492);
        assert_eq!(report.fp, 0);
        assert_eq!(report.fn_count, 0);
        assert_eq!(report.copy_exact, report.copy_total);
        assert_eq!(report.utf16_valid, report.utf16_total);
        assert_eq!(report.btn_exact, report.total_cases);
        assert_eq!(report.negative_fp, 0);
        assert!(report.errors.is_empty());
    }
}

#[test]
fn evaluator_counts_metrics_accurately_and_never_leaks_sms_content() {
    let src = CorpusSource {
        id: "synthetic".into(),
        name: "Synthetic".into(),
        url: "https://example.invalid".into(),
    };

    // 1. TP с совпавшим copy_value.
    let t1 = "SECRET_MARKER_ONE Код входа: 012-345";
    let p1 = t1.find("012-345").unwrap();
    // 2. TP по границам, но с намеренно отличающимся эталоном copy_value (проверка copy_mismatch).
    let t2 = "SECRET_MARKER_TWO G-884210";
    let p2 = t2.find("884210").unwrap();
    // 3. FN: ожидается код в строке без контекста (экстрактор вернёт пусто).
    let t3 = "SECRET_MARKER_THREE просто текст 994411";
    let p3 = t3.find("994411").unwrap();
    // 4. Negative с намеренным FP (для проверки negative_fp и precision).
    let t4 = "SECRET_MARKER_FOUR Код подтверждения: 775533";

    let synthetic = CorpusFile {
        version: "test-1".into(),
        split: "holdout".into(),
        sources: vec![src],
        cases: vec![
            corpus::CorpusCase {
                id: "ev-01".into(),
                lang: "ru".into(),
                family: "fam-tp-ok".into(),
                category: "google_and_delimited".into(),
                source: "synthetic".into(),
                text: t1.into(),
                matches: vec![CorpusMatch {
                    byte_start: p1,
                    byte_end: p1 + 7,
                    substring: "012-345".into(),
                    copy_value: "012345".into(),
                }],
                expected_buttons: vec!["012345".into()],
            },
            corpus::CorpusCase {
                id: "ev-02".into(),
                lang: "ru".into(),
                family: "fam-copy-diff".into(),
                category: "google_and_delimited".into(),
                source: "synthetic".into(),
                text: t2.into(),
                matches: vec![CorpusMatch {
                    byte_start: p2,
                    byte_end: p2 + 6,
                    substring: "884210".into(),
                    copy_value: "WRONG_COPY_SECRET".into(),
                }],
                expected_buttons: vec!["WRONG_COPY_SECRET".into()],
            },
            corpus::CorpusCase {
                id: "ev-03".into(),
                lang: "ru".into(),
                family: "fam-fn".into(),
                category: "digital".into(),
                source: "synthetic".into(),
                text: t3.into(),
                matches: vec![CorpusMatch {
                    byte_start: p3,
                    byte_end: p3 + 6,
                    substring: "994411".into(),
                    copy_value: "994411".into(),
                }],
                expected_buttons: vec!["994411".into()],
            },
            corpus::CorpusCase {
                id: "ev-04".into(),
                lang: "ru".into(),
                family: "fam-neg-fp".into(),
                category: "negative".into(),
                source: "synthetic".into(),
                text: t4.into(),
                matches: vec![],
                expected_buttons: vec![],
            },
        ],
    };

    let report = evaluate_corpus(&synthetic);
    assert_eq!(report.total_cases, 4);
    assert_eq!(report.tp, 2);
    assert_eq!(report.fp, 1);
    assert_eq!(report.fn_count, 1);
    assert_eq!(report.copy_exact, 1);
    assert_eq!(report.copy_total, 2);
    assert_eq!(report.utf16_valid, 3);
    assert_eq!(report.utf16_total, 3);
    assert_eq!(report.btn_exact, 1);
    assert_eq!(report.negative_fp, 1);
    assert!((report.precision_pct() - (200.0 / 3.0)).abs() < 0.01);
    assert!((report.recall_pct() - (200.0 / 3.0)).abs() < 0.01);
    assert_eq!(report.errors.len(), 3);
    assert_eq!(report.by_family.len(), 4);
    assert_eq!(
        report.by_family.get("fam-tp-ok"),
        Some(&FamilyCounts {
            cases: 1,
            tp: 1,
            fp: 0,
            fn_count: 0,
        })
    );
    assert_eq!(
        report.by_family.get("fam-neg-fp"),
        Some(&FamilyCounts {
            cases: 1,
            tp: 0,
            fp: 1,
            fn_count: 0,
        })
    );

    let rendered = report.to_string();
    assert!(rendered.contains("by_family:"));
    assert!(rendered.contains("fam-tp-ok: cases=1, TP=1, FP=0, FN=0"));
    assert!(rendered.contains("fam-neg-fp: cases=1, TP=0, FP=1, FN=0"));
    for secret in [
        "SECRET_MARKER_ONE",
        "SECRET_MARKER_TWO",
        "SECRET_MARKER_THREE",
        "SECRET_MARKER_FOUR",
        "WRONG_COPY_SECRET",
        "012-345",
        "012345",
        "884210",
        "994411",
        "775533",
    ] {
        assert!(
            !rendered.contains(secret),
            "утечка {secret:?} в отчёте оценщика:\n{rendered}"
        );
    }
    assert!(rendered.contains("id=ev-02"));
    assert!(rendered.contains("family=fam-copy-diff"));
    assert!(rendered.contains("id=ev-03"));
    assert!(rendered.contains("id=ev-04"));
}
