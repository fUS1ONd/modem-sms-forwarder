# Корпус синтетических SMS с кодами подтверждения

В этом каталоге хранится регрессионный корпус (`version: "2.0.0"`, `split: "main"`) синтетических русских и английских SMS для проверки экстрактора кодов (#29, #32, #35). В него включены исходная основная выборка (`292` SMS) и обе раскрытые независимые контрольные выборки: `holdout` 1.0.0 (`120` SMS) и `holdout-v2` 2.0.0 (`80` SMS). Итого — **492** синтетических SMS.

Все тексты вымышлены: домены (`example.com`, `example.org`, `shop.example`), бренды и номера телефонов не относятся к реальным пользователям. Реальные SMS, коды, номера и сырые ответы модема в репозиторий не добавляются.

## Формат `corpus.json`

Схема проверяется десериализацией с `deny_unknown_fields` в `tests/support/sms_codes_corpus.rs`:

- `version` — строка версии корпуса (текущая — `"2.0.0"`).
- `split` — имя выборки: `"main"` или `"holdout"`.
- `sources` — непустой список источников форматов (`id`, `name`, `url`).
- `cases` — массив размеченных примеров:
  - `id` — уникальный идентификатор примера (`main-*`, `holdout-*`, `holdout2-*`).
  - `lang` — язык примера: `"ru"` или `"en"`.
  - `family` — уникальное имя семейства формулировки в `kebab-case`.
  - `category` — основная категория без двойного подсчёта: `digital`, `google_and_delimited`, `alphanumeric`, `banking_with_noise`, `multi_or_repeat`, `webotp_android_intl`, `negative`.
  - `source` — идентификатор источника из `sources`.
  - `text` — исходное тело синтетической SMS.
  - `matches` — упорядоченный список непересекающихся вхождений:
    - `byte_start`, `byte_end` — байтовые границы в UTF-8 (также проверяются на отсутствие разрывов суррогатных пар UTF-16).
    - `substring` — точный выделяемый фрагмент `&text[byte_start..byte_end]`. Для `G-XXXXXX` выделяются только 6 цифр без `G-`; для `DDD-DDD` выделяется вся строка с дефисом.
    - `copy_value` — значение кнопки копирования. Должно совпадать с `substring`, кроме формата 3-3 через дефис (`DDD-DDD` → `DDDDDD`).
  - `expected_buttons` — уникальные `copy_value` (с учётом регистра) в порядке первого появления в `matches`. Для `negative` оба массива (`matches` и `expected_buttons`) пусты.

Эталонная разметка задана вручную и не вычисляется правилами экстрактора.

## Покрытие объединённого корпуса (`version: "2.0.0"`, `split: "main"`)

- Всего примеров: **492** (292 `main` + 120 `holdout` 1.0.0 + 80 `holdout-v2` 2.0.0)
- Уникальных семейств: **492**
- Уникальных шаблонов после нормализации переменных: **487** (6 коротких SMS, состоящих только из цифр с пробелами/переводами строк или без них, сводятся к общему шаблону `<NUM>`)

### По языкам

| Язык | Количество |
|---|---|
| `ru` | 246 |
| `en` | 246 |

### По категориям

| Категория | Количество | Минимум спецификации #29 |
|---|---|---|
| `digital` | 88 | ≥ 60 |
| `google_and_delimited` | 48 | ≥ 30 |
| `alphanumeric` | 48 | ≥ 30 |
| `banking_with_noise` | 62 | ≥ 40 |
| `multi_or_repeat` | 48 | ≥ 30 |
| `webotp_android_intl` | 48 | ≥ 30 |
| `negative` | 150 | ≥ 100 |
| **Итого** | **492** | **320–500** |

### По источникам

| Источник (`id`) | Ссылка | Количество |
|---|---|---|
| `sms-ru` | [SMS.RU](https://sms.ru/articles/shablony-sms) | 107 |
| `web-otp` | [WebOTP](https://developer.chrome.com/docs/identity/web-apis/web-otp#format_the_sms_message) | 15 |
| `android-sms-retriever` | [Android SMS Retriever](https://developers.google.com/identity/sms-retriever/verify) | 18 |
| `sms-user-consent` | [SMS User Consent](https://developers.google.com/identity/sms-retriever/user-consent/request) | 10 |
| `sms-otp-spam-dataset` | [SMS OTP Spam Dataset](https://huggingface.co/datasets/alusci/sms-otp-spam-dataset/tree/02b19da712a39a743fe8674a80b380b6fd4b99e8) | 37 |
| `synthetic-spec-29` | [Спецификация #29](https://github.com/fUS1ONd/modem-sms-forwarder/issues/29) | 305 |

## История независимых слепых замеров (#35)

Оба замера выполнены до раскрытия соответствующей контрольной выборки разработчику; отчёты сохранены без изменений и не содержат текстов SMS, кодов или значений кнопок. Результаты относятся исключительно к проверенным синтетическим выборкам и не оценивают все реальные SMS.

| Попытка | Отчёт | Ревизия | Выборка (SHA-256) | Кейсы | TP / FP / FN | Precision | Recall | Copy exact | UTF-16 valid | `negative_fp` | Вердикт |
|---|---|---|---|---:|---|---:|---:|---:|---:|---:|---|
| 1 | [eval-attempt1.md](eval-attempt1.md) | `70758bc` | `holdout` 1.0.0 (`0b98c94b...5ab6`) | 120 | `86 / 0 / 12` | `100.00%` | `87.76%` | `100.00%` | `100.00%` | `0` | FAIL (`recall < 95%`) |
| 2 | [eval-attempt2.md](eval-attempt2.md) | `22281d3` | `holdout-v2` 2.0.0 (`b5e519a4...eb6dc`) | 80 | `62 / 0 / 3` | `100.00%` | `95.38%` | `100.00%` | `100.00%` | `0` | **PASS** |

После раскрытия обе контрольные выборки объединены с основной в `corpus.json` (версия `2.0.0`, 492 SMS), а оставшиеся единичные пропуски устранены в экстракторе с точным совпадением всего корпуса (`399 / 0 / 0`, `buttons_exact = 492/492`, `negative_fp = 0`).

## Запуск валидатора и оценки

Проверка целостности и покрытия объединённого корпуса (выполняется в `make ci`):

```sh
cargo test --test sms_codes_corpus -- --nocapture
```

Оценка точности, полноты, `copy_value`, UTF-16 и кнопок на объединённом корпусе:

```sh
cargo test --test sms_codes_eval -- --nocapture
```

Проверка пары `main` + внешний `holdout` (при добавлении новой скрытой выборки в будущем):

```sh
SMS_CODES_HOLDOUT_PATH=/path/to/holdout.json cargo test --test sms_codes_corpus combined_corpus_with_optional_holdout -- --nocapture
```

Отчёты валидатора и оценщика выводят только агрегированную статистику без текстов SMS и значений кодов.
