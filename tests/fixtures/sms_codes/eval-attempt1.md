# Отчёт слепого замера первой попытки (#35)

> Все данные агрегированы. Тексты SMS, выделяемые подстроки, коды и значения кнопок в отчёт не включены. Результаты относятся исключительно к проверенной синтетической выборке и не оценивают все реальные SMS.

## Метаданные замера

- **Ревизия репозитория:** `70758bcc3f5e2bd65c339d0c38c00d2cae93942e` (`70758bc`, `origin/feat/sms-codes`)
- **Контрольная выборка:** `split=holdout`, версия `1.0.0`, 120 синтетических SMS (`60` `ru`, `60` `en`)
- **SHA-256 выборки:** `0b98c94b392307d6079c18e9d0cb71f6f9c3340b522a027a47264f61285f5ab6`
- **Команда воспроизведения:**
  ```sh
  SMS_CODES_EVAL_CORPUS=/root/modem-sms-forwarder/.scratch/sms-codes-holdout/holdout.json \
    cargo test --locked --test sms_codes_eval -- --nocapture
  ```

## Сводные метрики и пороги

| Метрика | Результат | Порог | Статус |
|---|---|---|---|
| Всего кейсов | `120` | — | — |
| Вхождения (`TP / FP / FN`) | `86 / 0 / 12` | — | — |
| Точность (`precision`) | `100.00% (86/86)` | `≥ 99%` | PASS |
| Полнота (`recall`) | `87.76% (86/98)` | `≥ 95%` | **FAIL** |
| Точность `copy_value` для TP | `100.00% (86/86)` | `100%` | PASS |
| Корректность диапазонов `UTF-16` | `100.00% (86/86)` | `100%` | PASS |
| Точное совпадение порядка и уникальности кнопок | `90.83% (109/120)` | — | 11 кейсов с FN |
| Ложные срабатывания на отрицательных (`negative_fp`) | `0` | `0` | PASS |

**Вердикт первой попытки:** порог полноты (`recall ≥ 95%`) **не достигнут** (`87.76%`, `12 FN` в `11` кейсах). Требуются исправления в экстракторе и повторный независимый слепой замер на свежих семействах (`holdout-v2`), при этом данный отчёт первой попытки сохраняется без изменений отдельно от регрессии.

## Разбивка по категориям

| Категория | Кейсы | TP | FP | FN | Precision | Recall | Copy exact | UTF-16 valid | Buttons exact |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `alphanumeric` | 12 | 12 | 0 | 0 | 100.00% | 100.00% | 12/12 | 12/12 | 12/12 |
| `banking_with_noise` | 16 | 16 | 0 | 0 | 100.00% | 100.00% | 16/16 | 16/16 | 16/16 |
| `digital` | 20 | 14 | 0 | 6 | 100.00% | 70.00% | 14/14 | 14/14 | 14/20 |
| `google_and_delimited` | 12 | 10 | 0 | 2 | 100.00% | 83.33% | 10/10 | 10/10 | 10/12 |
| `multi_or_repeat` | 12 | 23 | 0 | 3 | 100.00% | 88.46% | 23/23 | 23/23 | 10/12 |
| `negative` | 36 | 0 | 0 | 0 | 100.00% | 100.00% | 0/0 | 0/0 | 36/36 |
| `webotp_android_intl` | 12 | 11 | 0 | 1 | 100.00% | 91.67% | 11/11 | 11/11 | 11/12 |

## Кейсы с расхождениями (11 кейсов, 12 FN, 0 FP)

| ID | Категория | Семейство | FP | FN | Copy mismatch | UTF-16 invalid | Buttons mismatch |
|---|---|---|---:|---:|---:|---:|---|
| `holdout-005` | `digital` | `holdout-ru-digital-before-noun-8` | 0 | 1 | 0 | 0 | `true` |
| `holdout-009` | `digital` | `holdout-ru-digital-verb-after-6` | 0 | 1 | 0 | 0 | `true` |
| `holdout-011` | `digital` | `holdout-en-digital-type-in-4` | 0 | 1 | 0 | 0 | `true` |
| `holdout-013` | `digital` | `holdout-en-digital-leading-zeros-6` | 0 | 1 | 0 | 0 | `true` |
| `holdout-017` | `digital` | `holdout-en-digital-brackets-4` | 0 | 1 | 0 | 0 | `true` |
| `holdout-019` | `digital` | `holdout-en-digital-after-arrow-6` | 0 | 1 | 0 | 0 | `true` |
| `holdout-026` | `google_and_delimited` | `holdout-ru-delim-parens-tail` | 0 | 1 | 0 | 0 | `true` |
| `holdout-030` | `google_and_delimited` | `holdout-en-delim-inline-prompt` | 0 | 1 | 0 | 0 | `true` |
| `holdout-063` | `multi_or_repeat` | `holdout-ru-multi-case-sensitive-alnum` | 0 | 2 | 0 | 0 | `true` |
| `holdout-072` | `multi_or_repeat` | `holdout-en-multi-two-and-repeat` | 0 | 1 | 0 | 0 | `true` |
| `holdout-080` | `webotp_android_intl` | `holdout-en-android-retriever-session-bind` | 0 | 1 | 0 | 0 | `true` |

## Полная разбивка по семействам (120 семейств)

```text
holdout-en-alnum-before-is: cases=1, TP=1, FP=0, FN=0
holdout-en-alnum-long-10-newline: cases=1, TP=1, FP=0, FN=0
holdout-en-alnum-lower-8: cases=1, TP=1, FP=0, FN=0
holdout-en-alnum-mixed-6: cases=1, TP=1, FP=0, FN=0
holdout-en-alnum-short-4-parens: cases=1, TP=1, FP=0, FN=0
holdout-en-alnum-upper-5: cases=1, TP=1, FP=0, FN=0
holdout-en-android-retriever-session-bind: cases=1, TP=0, FP=0, FN=1
holdout-en-bank-alnum-invoice: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-code-first-wire: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-delim-3ds: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-phone-transfer: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-refund-datetime: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-support-line: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-usd-card-balance: cases=1, TP=1, FP=0, FN=0
holdout-en-bank-wallet-link: cases=1, TP=1, FP=0, FN=0
holdout-en-delim-before-colon: cases=1, TP=1, FP=0, FN=0
holdout-en-delim-inline-prompt: cases=1, TP=0, FP=0, FN=1
holdout-en-delim-parens: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-after-arrow-6: cases=1, TP=0, FP=0, FN=1
holdout-en-digital-before-label-8: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-brackets-4: cases=1, TP=0, FP=0, FN=1
holdout-en-digital-colon-compact-5: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-leading-zeros-6: cases=1, TP=0, FP=0, FN=1
holdout-en-digital-newline-block-7: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-parens-6: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-single-quotes-5: cases=1, TP=1, FP=0, FN=0
holdout-en-digital-type-in-4: cases=1, TP=0, FP=0, FN=1
holdout-en-digital-zero-prefixed-8: cases=1, TP=1, FP=0, FN=0
holdout-en-google-brackets: cases=1, TP=1, FP=0, FN=0
holdout-en-google-inline-mid: cases=1, TP=1, FP=0, FN=0
holdout-en-google-leading-zero-end: cases=1, TP=1, FP=0, FN=0
holdout-en-intl-emoji-surrogates: cases=1, TP=1, FP=0, FN=0
holdout-en-intl-html-plain-text: cases=1, TP=1, FP=0, FN=0
holdout-en-intl-markdown-cyrillic: cases=1, TP=1, FP=0, FN=0
holdout-en-multi-case-sensitive-alnum: cases=1, TP=2, FP=0, FN=0
holdout-en-multi-delim-and-plain-same: cases=1, TP=2, FP=0, FN=0
holdout-en-multi-google-and-plain-same: cases=1, TP=2, FP=0, FN=0
holdout-en-multi-two-and-repeat: cases=1, TP=2, FP=0, FN=1
holdout-en-multi-two-distinct-digital: cases=1, TP=2, FP=0, FN=0
holdout-en-multi-webotp-device-approve: cases=1, TP=2, FP=0, FN=0
holdout-en-neg-amount-balance-only: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-android-hash-no-otp: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-card-mask-statement: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-close-code-expired: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-close-plan-renewal: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-close-session-ended: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-contract-renewal: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-date-time-appt: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-flight-boarding: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-order-delivery: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-phone-hotline: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-promo-alnum: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-promo-discount: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-too-long-10: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-too-short-3: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-trunc-delim-2-3: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-trunc-google-7: cases=1, TP=0, FP=0, FN=0
holdout-en-neg-url-with-numbers: cases=1, TP=0, FP=0, FN=0
holdout-en-user-consent-alnum: cases=1, TP=1, FP=0, FN=0
holdout-en-webotp-sub-origin: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-before-emdash: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-long-10-newline: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-lower-8: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-mixed-6: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-short-4-quotes: cases=1, TP=1, FP=0, FN=0
holdout-ru-alnum-upper-5: cases=1, TP=1, FP=0, FN=0
holdout-ru-android-retriever-hash: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-alnum-wire: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-autopay-mid-code: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-card-bind-balance: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-code-first-noise-after: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-delim-3ds: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-deposit-datetime: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-phone-sbp: cases=1, TP=1, FP=0, FN=0
holdout-ru-bank-usd-limit-support: cases=1, TP=1, FP=0, FN=0
holdout-ru-delim-before-verb: cases=1, TP=1, FP=0, FN=0
holdout-ru-delim-parens-tail: cases=1, TP=0, FP=0, FN=1
holdout-ru-delim-quotes: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-after-newline-7: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-before-noun-8: cases=1, TP=0, FP=0, FN=1
holdout-ru-digital-brackets-4: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-colon-tail-8: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-confirm-tail-4: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-equals-5: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-guillemets-5: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-leading-zero-6: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-parens-6: cases=1, TP=1, FP=0, FN=0
holdout-ru-digital-verb-after-6: cases=1, TP=0, FP=0, FN=1
holdout-ru-google-before-comma: cases=1, TP=1, FP=0, FN=0
holdout-ru-google-multiline-note: cases=1, TP=1, FP=0, FN=0
holdout-ru-google-tail-check: cases=1, TP=1, FP=0, FN=0
holdout-ru-intl-emoji-surrogates: cases=1, TP=1, FP=0, FN=0
holdout-ru-intl-html-plain-text: cases=1, TP=1, FP=0, FN=0
holdout-ru-intl-markdown-nbsp: cases=1, TP=1, FP=0, FN=0
holdout-ru-multi-case-sensitive-alnum: cases=1, TP=0, FP=0, FN=2
holdout-ru-multi-delim-and-plain-same: cases=1, TP=2, FP=0, FN=0
holdout-ru-multi-google-and-plain-same: cases=1, TP=2, FP=0, FN=0
holdout-ru-multi-header-and-body-repeat: cases=1, TP=2, FP=0, FN=0
holdout-ru-multi-triple-repeat: cases=1, TP=3, FP=0, FN=0
holdout-ru-multi-webotp-session-repeat: cases=1, TP=2, FP=0, FN=0
holdout-ru-neg-amount-balance-only: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-android-hash-no-otp: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-card-mask-statement: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-close-bonus-points: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-close-code-expired-no-num: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-close-password-changed: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-contract-signed: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-date-time-visit: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-flight-boarding: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-order-delivery: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-phone-hotline: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-promo-alnum: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-promo-digits: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-too-long-10: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-too-short-3: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-trunc-delim-2-4: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-trunc-google-5: cases=1, TP=0, FP=0, FN=0
holdout-ru-neg-url-with-numbers: cases=1, TP=0, FP=0, FN=0
holdout-ru-user-consent-alnum: cases=1, TP=1, FP=0, FN=0
holdout-ru-webotp-device-change: cases=1, TP=1, FP=0, FN=0
```
