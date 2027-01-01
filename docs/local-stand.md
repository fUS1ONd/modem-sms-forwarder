# Локальный стенд HiLink без SIM и физического модема

Стенд запускает штатный бинарник `modem-sms-forwarder` против виртуального ящика HiLink на `127.0.0.1` и позволяет подавать произвольные синтетические SMS без телефона, SIM-карты и физического модема. Сервис сам опрашивает `SesTokInfo`, `monitoring/status`, `sms-count` и `sms-list` — отдельного управляющего API в рабочем сервисе нет.

Управление стендом работает только локально через Unix-сокет `control.sock` в приватном каталоге состояния (`0700`). Файлы стенда (`config.toml`, `secrets.env`, `ca.pem`, журналы и сокет) создаются с правами `0600` и полностью удаляются командой `stop`.

## Подготовка

Соберите штатный бинарник из чистого checkout:

```sh
cargo build --locked --bin modem-sms-forwarder
```

Запускайте команды стенда через `cargo run --locked --example hilink_stand -- ...`. По умолчанию используется каталог состояния `${XDG_RUNTIME_DIR:-/tmp}/msf-hilink-stand` (или явный короткий `--state-dir <PATH>` — длина пути до `control.sock` ограничена 99 байтами для Unix-сокета).

## Локальный режим по умолчанию

В этом режиме поднимаются виртуальный HiLink, локальный SOCKS5h-прокси (разрешает только `api.telegram.org:443`) и локальный HTTPS-имитатор Telegram с временным CA (передаётся через `SSL_CERT_FILE`). Внешняя сеть и реальные секреты не используются.

```sh
# 1. Запуск стенда и штатного сервиса
cargo run --locked --example hilink_stand -- start --state-dir .stand

# 2. Подача произвольной SMS через stdin (Unicode, переносы, пробелы, XML-символы)
printf 'Ваш код: 0042 <tag> & "quote"\n' \
  | cargo run --locked --example hilink_stand -- inject --stdin --sender ExampleBank --state-dir .stand

# 3. Подача из файла
cargo run --locked --example hilink_stand -- inject --file ./message.txt --sender ExampleShop --state-dir .stand

# 4. Генерация синтетических SMS с воспроизводимым seed
# Форматы: digits4..digits8, digits, google, hyphen, alphanumeric, multi, repeat, negative, all, mixed
# Лимит серии: --count 1..50
cargo run --locked --example hilink_stand -- generate --format all --seed 2026 --state-dir .stand

# 5. Просмотр перехваченных запросов sendMessage (токен бота скрыт)
cargo run --locked --example hilink_stand -- messages --wait 2 --timeout-ms 8000 --state-dir .stand

# 6. Сброс виртуального ящика и локального буфера перехватов
cargo run --locked --example hilink_stand -- reset --state-dir .stand

# 7. Состояние стенда и счётчики запросов HiLink
cargo run --locked --example hilink_stand -- status --state-dir .stand

# 8. Остановка сервиса, стенда и полное удаление каталога состояния
cargo run --locked --example hilink_stand -- stop --state-dir .stand
```

Особенности поведения:

- Повторный опрос без новых SMS не дублирует уведомление.
- Повторная подача того же текста создаёт новую SMS с новым возрастающим `Index` и доставляется заново.
- После `reset` счётчик `Index` продолжает расти, поэтому новая SMS после сброса гарантированно доставляется.
- Команды `inject` и `generate` (без `--dry-run`) выводят только метаданные и не печатают тексты SMS и коды.
- Флаг `--dry-run` у `generate` печатает синтетические примеры без обращения к стенду.
- Вывод `messages` показывает фактический JSON запроса `sendMessage`: `chat_id`, `text`, `link_preview_options`, `entities` и `reply_markup` (если переданы), а также полное тело запроса в поле `payload` (для проверки отсутствия лишних полей, например `parse_mode`).

## Режим живой приёмки Desktop (`--real-telegram`)

Для ручной проверки в реальном Telegram Desktop виртуальный HiLink остаётся локальным на `127.0.0.1`, а Telegram подключается к реальному `api.telegram.org` строго через указанный `socks5h://` прокси и закрытый файл секретов (`0600`). Автопроигрывание корпуса отключено: отправка происходит только по вашим командам `inject` или `generate`.

```sh
cargo run --locked --example hilink_stand -- start \
  --real-telegram \
  --chat-id 123456789 \
  --socks5-proxy socks5h://127.0.0.1:1080 \
  --secrets-file /path/to/secrets.env \
  --state-dir .stand
```

В этом режиме:

- параметры `--chat-id`, `--socks5-proxy` и `--secrets-file` обязательны;
- принимается только схема `socks5h://хост:порт` без реквизитов, пути и параметров (прямого соединения при сбое прокси нет);
- локальный имитатор Telegram, локальный SOCKS5h и временный `ca.pem` не создаются, файл секретов не копируется;
- команда `messages` честно сообщает, что локальный перехват Telegram отключён.

После завершения проверки остановите стенд и удалите временный каталог:

```sh
cargo run --locked --example hilink_stand -- stop --state-dir .stand
```
