# Корпус синтетических SMS с кодами подтверждения

В этом каталоге хранится только **основная выборка** (`split: "main"`) синтетических русских и английских SMS для разработки и проверки экстрактора кодов (#29, #32). Все тексты вымышлены: домены (`example.com`, `example.org`, `shop.example`), бренды (`BankExample`, `PayDemo`, `CloudTest`, `NordShop`, `VoltMail`, `FinLab`, `CityBus`, `MedDemo`, `PostMock`) и номера телефонов (`+79000000000`, `8-800-555-0100`, `+1-555-0199`, `555-0100`) не относятся к реальным пользователям.

> **Важно:** контрольная выборка (`split: "holdout"`) готовится независимо и хранится **строго вне Git** и артефактов CI до первого замера точности и полноты. Не добавляйте её в репозиторий.

## Формат `corpus.json`

Схема проверяется десериализацией с `deny_unknown_fields` в `tests/support/sms_codes_corpus.rs`:

- `version` — строка версии корпуса (семантическая версия, например `"1.0.0"`).
- `split` — имя выборки: `"main"` или `"holdout"`.
- `sources` — непустой список источников форматов (`id`, `name`, `url`).
- `cases` — массив размеченных примеров:
  - `id` — уникальный идентификатор примера (например, `"main-001"`).
  - `lang` — язык примера: `"ru"` или `"en"`.
  - `family` — уникальное имя семейства формулировки в `kebab-case` (с префиксом `main-` для основной части).
  - `category` — основная категория без двойного подсчёта: `digital`, `google_and_delimited`, `alphanumeric`, `banking_with_noise`, `multi_or_repeat`, `webotp_android_intl`, `negative`.
  - `source` — идентификатор источника из `sources`.
  - `text` — исходное тело синтетической SMS.
  - `matches` — упорядоченный список непересекающихся вхождений:
    - `byte_start`, `byte_end` — байтовые границы в UTF-8 (также проверяются на отсутствие разрывов суррогатных пар UTF-16).
    - `substring` — точный выделяемый фрагмент `&text[byte_start..byte_end]`. Для `G-XXXXXX` выделяются только 6 цифр без `G-`; для `DDD-DDD` выделяется вся строка с дефисом.
    - `copy_value` — значение кнопки копирования. Должно совпадать с `substring`, кроме формата 3-3 через дефис (`DDD-DDD` → `DDDDDD`).
  - `expected_buttons` — уникальные `copy_value` (с учётом регистра) в порядке первого появления в `matches`. Для `negative` оба массива (`matches` и `expected_buttons`) пусты.

Эталонная разметка задана вручную и не вычисляется правилами экстрактора.

## Покрытие основной выборки (`split: "main"`)

- Всего примеров: **292**
- Уникальных семейств: **292**
- Уникальных шаблонов после нормализации переменных: **287** (6 коротких SMS, состоящих только из цифр с пробелами/переводами строк или без них, сводятся к общему шаблону `<NUM>`)

### По языкам

| Язык | Количество |
|---|---|
| `ru` | 146 |
| `en` | 146 |

### По категориям

| Категория | Количество в `main` | Цель с учётом `holdout` |
|---|---|---|
| `digital` | 54 | ≥ 60 |
| `google_and_delimited` | 28 | ≥ 30 |
| `alphanumeric` | 28 | ≥ 30 |
| `banking_with_noise` | 36 | ≥ 40 |
| `multi_or_repeat` | 28 | ≥ 30 |
| `webotp_android_intl` | 28 | ≥ 30 |
| `negative` | 90 | ≥ 100 |
| **Итого** | **292** | **320–500** |

### По источникам

| Источник (`id`) | Ссылка | Количество в `main` |
|---|---|---|
| `sms-ru` | [SMS.RU](https://sms.ru/articles/shablony-sms) | 70 |
| `web-otp` | [WebOTP](https://developer.chrome.com/docs/identity/web-apis/web-otp#format_the_sms_message) | 8 |
| `android-sms-retriever` | [Android SMS Retriever](https://developers.google.com/identity/sms-retriever/verify) | 10 |
| `sms-user-consent` | [SMS User Consent](https://developers.google.com/identity/sms-retriever/user-consent/request) | 2 |
| `sms-otp-spam-dataset` | [SMS OTP Spam Dataset](https://huggingface.co/datasets/alusci/sms-otp-spam-dataset/tree/02b19da712a39a743fe8674a80b380b6fd4b99e8) | 14 |
| `synthetic-spec-29` | [Спецификация #29](https://github.com/fUS1ONd/modem-sms-forwarder/issues/29) | 188 |

## Контрольная выборка (`split: "holdout"`)

Контрольная часть подготовлена независимым составителем без доступа к основной выборке и правилам экстрактора и хранится строго вне Git (каталог с правами `700`, файл `holdout.json` с правами `600`).

- Версия: `1.0.0`
- Контрольная сумма (SHA-256): `0b98c94b392307d6079c18e9d0cb71f6f9c3340b522a027a47264f61285f5ab6`
- Объём: **120** SMS (`60` `ru`, `60` `en`), **120** уникальных семейств, **0** пересечений с основной выборкой; суммарно с `main` — **412** SMS (`206` `ru`, `206` `en`):
  - `digital`: 20 (итого 74)
  - `google_and_delimited`: 12 (итого 40)
  - `alphanumeric`: 12 (итого 40)
  - `banking_with_noise`: 16 (итого 52)
  - `multi_or_repeat`: 12 (итого 40)
  - `webotp_android_intl`: 12 (итого 40)
  - `negative`: 36 (итого 126)
- Способ передачи проверяющему: файл `holdout.json` передаётся проверяющему локально вне репозитория с правами `600`; перед замером проверяющий сверяет `sha256sum` с зафиксированной суммой выше и передаёт путь через переменную окружения `SMS_CODES_HOLDOUT_PATH`.

## Запуск валидатора

Проверка только основной выборки (выполняется в том числе в `make ci`):

```sh
cargo test --test sms_codes_corpus -- --nocapture
```

Проверка пары `main` + внешний `holdout` (пересечения `id`, `family`, нормализованных текстов и нормализованных шаблонов, а также суммарные квоты 320–500 и минимумы по категориям):

```sh
SMS_CODES_HOLDOUT_PATH=/path/to/holdout.json cargo test --test sms_codes_corpus combined_corpus_with_optional_holdout -- --nocapture
```

Отчёт валидатора выводит только агрегированную статистику без текстов SMS и значений кодов.
