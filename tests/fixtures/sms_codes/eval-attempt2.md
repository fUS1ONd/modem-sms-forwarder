# Отчёт слепого замера второй попытки (#35)

> Все данные агрегированы. Тексты SMS, выделяемые подстроки, коды и значения кнопок в отчёт не включены. Результаты относятся исключительно к проверенной синтетической выборке и не оценивают все реальные SMS. Отчёт первой попытки (`70758bc`, `holdout.json` 1.0.0) сохранён отдельно без изменений.

## Метаданные замера

- **Ревизия репозитория:** `22281d3814da4146e5e595b68dc479dd40942efc` (`22281d3`)
- **Контрольная выборка:** `split=holdout`, версия `2.0.0` (свежие независимые семейства, `0` пересечений с `main` и `holdout` 1.0.0), 80 синтетических SMS (`40` `ru`, `40` `en`)
- **SHA-256 выборки:** `b5e519a44db32b776dacf9d543509a5a848092bec58e6ed751b3f9b9427eb6dc`
- **Команда воспроизведения:**
  ```sh
  SMS_CODES_EVAL_CORPUS=/root/modem-sms-forwarder/.scratch/sms-codes-holdout/holdout-v2.json \
    cargo test --locked --test sms_codes_eval -- --nocapture
  ```

## Сводные метрики и пороги

| Метрика | Результат | Порог | Статус |
|---|---|---|---|
| Всего кейсов | `80` | — | — |
| Вхождения (`TP / FP / FN`) | `62 / 0 / 3` | — | — |
| Точность (`precision`) | `100.00% (62/62)` | `≥ 99%` | **PASS** |
| Полнота (`recall`) | `95.38% (62/65)` | `≥ 95%` | **PASS** |
| Точность `copy_value` для TP | `100.00% (62/62)` | `100%` | **PASS** |
| Корректность диапазонов `UTF-16` | `100.00% (62/62)` | `100%` | **PASS** |
| Точное совпадение порядка и уникальности кнопок | `96.25% (77/80)` | — | 3 кейса с FN |
| Ложные срабатывания на отрицательных (`negative_fp`) | `0` | `0` | **PASS** |

**Вердикт второй попытки:** **PASS** — все пороги спецификации #29 и тикета #35 достигнуты на свежих независимых семействах (`precision = 100.00%`, `recall = 95.38%`, `copy_value = 100%`, `UTF-16 = 100%`, `negative_fp = 0`).

## Разбивка по категориям

| Категория | Кейсы | TP | FP | FN | Precision | Recall | Copy exact | UTF-16 valid | Buttons exact |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `alphanumeric` | 8 | 8 | 0 | 0 | 100.00% | 100.00% | 8/8 | 8/8 | 8/8 |
| `banking_with_noise` | 10 | 9 | 0 | 1 | 100.00% | 90.00% | 9/9 | 9/9 | 9/10 |
| `digital` | 14 | 13 | 0 | 1 | 100.00% | 92.86% | 13/13 | 13/13 | 13/14 |
| `google_and_delimited` | 8 | 8 | 0 | 0 | 100.00% | 100.00% | 8/8 | 8/8 | 8/8 |
| `multi_or_repeat` | 8 | 17 | 0 | 0 | 100.00% | 100.00% | 17/17 | 17/17 | 8/8 |
| `negative` | 24 | 0 | 0 | 0 | 100.00% | 100.00% | 0/0 | 0/0 | 24/24 |
| `webotp_android_intl` | 8 | 7 | 0 | 1 | 100.00% | 87.50% | 7/7 | 7/7 | 7/8 |

## Кейсы с расхождениями (3 кейса, 3 FN, 0 FP)

| ID | Категория | Семейство | FP | FN | Copy mismatch | UTF-16 invalid | Buttons mismatch |
|---|---|---|---:|---:|---:|---:|---|
| `holdout2-005` | `digital` | `holdout2-ru-digital-citybus-multiline-7` | 0 | 1 | 0 | 0 | `true` |
| `holdout2-038` | `banking_with_noise` | `holdout2-en-bank-paydemo-hotline-balance` | 0 | 1 | 0 | 0 | `true` |
| `holdout2-051` | `webotp_android_intl` | `holdout2-ru-emoji-unicode-markup` | 0 | 1 | 0 | 0 | `true` |

## Полная разбивка по семействам (80 семейств)

```text
holdout2-en-alnum-cloudtest-6-mixed: cases=1, TP=1, FP=0, FN=0
holdout2-en-alnum-meddemo-8-upper: cases=1, TP=1, FP=0, FN=0
holdout2-en-alnum-nordshop-9-mixed: cases=1, TP=1, FP=0, FN=0
holdout2-en-alnum-voltmail-5-leading: cases=1, TP=1, FP=0, FN=0
holdout2-en-android-retriever-hash: cases=1, TP=1, FP=0, FN=0
holdout2-en-bank-autopay-setup-8digit: cases=1, TP=1, FP=0, FN=0
holdout2-en-bank-card-usd-purchase: cases=1, TP=1, FP=0, FN=0
holdout2-en-bank-order-ref-noise: cases=1, TP=1, FP=0, FN=0
holdout2-en-bank-paydemo-hotline-balance: cases=1, TP=0, FP=0, FN=1
holdout2-en-bank-wire-eur-time-noise: cases=1, TP=1, FP=0, FN=0
holdout2-en-delimited-nordshop-hyphen: cases=1, TP=1, FP=0, FN=0
holdout2-en-delimited-paydemo-multiline: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-citybus-multiline-8: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-cloudtest-prefix-6: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-finlab-parens-4: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-meddemo-colon-7: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-nordshop-5digit-phone: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-postmock-recovery-6: cases=1, TP=1, FP=0, FN=0
holdout2-en-digital-voltmail-signin-4: cases=1, TP=1, FP=0, FN=0
holdout2-en-emoji-unicode-markdown: cases=1, TP=1, FP=0, FN=0
holdout2-en-google-inline-signin: cases=1, TP=1, FP=0, FN=0
holdout2-en-google-prefix-account: cases=1, TP=1, FP=0, FN=0
holdout2-en-multi-google-and-plain-repeat: cases=1, TP=2, FP=0, FN=0
holdout2-en-multi-repeat-same-digital: cases=1, TP=2, FP=0, FN=0
holdout2-en-multi-two-distinct-codes: cases=1, TP=2, FP=0, FN=0
holdout2-en-multi-webotp-repeat-body: cases=1, TP=2, FP=0, FN=0
holdout2-en-neg-android-hash-no-otp: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-balance-statement: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-card-mask-refund: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-date-time-maintenance: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-login-notice-no-code: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-order-tracking: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-promo-coupon: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-support-phone: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-too-long-9digits: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-too-short-3digits: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-truncated-delimited: cases=1, TP=0, FP=0, FN=0
holdout2-en-neg-url-with-numeric-id: cases=1, TP=0, FP=0, FN=0
holdout2-en-user-consent-4digit: cases=1, TP=1, FP=0, FN=0
holdout2-en-webotp-shop-domain: cases=1, TP=1, FP=0, FN=0
holdout2-ru-alnum-cloudtest-6-mixed: cases=1, TP=1, FP=0, FN=0
holdout2-ru-alnum-finlab-4-short: cases=1, TP=1, FP=0, FN=0
holdout2-ru-alnum-postmock-10-long: cases=1, TP=1, FP=0, FN=0
holdout2-ru-alnum-voltmail-8-upper: cases=1, TP=1, FP=0, FN=0
holdout2-ru-android-retriever-hash: cases=1, TP=1, FP=0, FN=0
holdout2-ru-bank-3ds-leading-otp: cases=1, TP=1, FP=0, FN=0
holdout2-ru-bank-order-and-card-noise: cases=1, TP=1, FP=0, FN=0
holdout2-ru-bank-payment-card-sum-otp: cases=1, TP=1, FP=0, FN=0
holdout2-ru-bank-sbp-hotline-noise: cases=1, TP=1, FP=0, FN=0
holdout2-ru-bank-transfer-balance-date: cases=1, TP=1, FP=0, FN=0
holdout2-ru-delimited-cloudtest-dash: cases=1, TP=1, FP=0, FN=0
holdout2-ru-delimited-voltmail-leading: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-citybus-multiline-7: cases=1, TP=0, FP=0, FN=1
holdout2-ru-digital-cloudtest-leading-code-6: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-finlab-quotes-4: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-meddemo-brackets-6: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-nordshop-signup-5: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-postmock-8digit-confirm: cases=1, TP=1, FP=0, FN=0
holdout2-ru-digital-voltmail-login-4: cases=1, TP=1, FP=0, FN=0
holdout2-ru-emoji-unicode-markup: cases=1, TP=0, FP=0, FN=1
holdout2-ru-google-inline-auth: cases=1, TP=1, FP=0, FN=0
holdout2-ru-google-prefix-recovery: cases=1, TP=1, FP=0, FN=0
holdout2-ru-multi-delimited-and-plain-same: cases=1, TP=2, FP=0, FN=0
holdout2-ru-multi-repeat-same-digital: cases=1, TP=2, FP=0, FN=0
holdout2-ru-multi-three-with-repeat: cases=1, TP=3, FP=0, FN=0
holdout2-ru-multi-two-distinct-digital: cases=1, TP=2, FP=0, FN=0
holdout2-ru-neg-android-hash-without-otp: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-appointment-date-time: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-balance-debit: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-card-mask-salary: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-order-parcel-number: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-phone-numbers: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-promo-discount: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-security-alert-no-code: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-too-long-10digits: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-too-short-3digits: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-truncated-google-5digits: cases=1, TP=0, FP=0, FN=0
holdout2-ru-neg-url-with-digits: cases=1, TP=0, FP=0, FN=0
holdout2-ru-user-consent-alnum: cases=1, TP=1, FP=0, FN=0
holdout2-ru-webotp-domain-only: cases=1, TP=1, FP=0, FN=0
```
