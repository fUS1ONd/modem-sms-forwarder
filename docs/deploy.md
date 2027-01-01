# Установка и замена готового образа

Нужны Linux `amd64` или `arm64`, Docker Engine с Compose v2 или новее и Buildx, Bash, jq, доступ к GHCR, локальному HiLink и работающему SOCKS5. Для разового получения ID ниже нужны Python 3.11+ и curl. Rust, исходный код и сборка на хосте не требуются. Команды выполняйте в одном терминале без трассировки команд.

**При остановке, перезапуске, обновлении и откате очередь в RAM теряется.** Каждый новый процесс заново отправляет разрешённые непрочитанные SMS, даже уже доставленные. Прочитанные или удалённые до перезапуска могут не дойти. Не перезапускайте процесс для устранения сбоя прокси.

## 1. Подготовьте личный чат

1. Создайте отдельного бота командой `/newbot` у [@BotFather](https://t.me/BotFather). Задайте имя и уникальное имя пользователя. Сохраните токен в защищённом месте. Не передавайте его сторонним ботам, в URL браузера или аргументах команд.
2. Из нужного аккаунта откройте личный диалог с новым ботом и нажмите «Запустить» (`/start`). Не добавляйте бота в группы.
3. Откройте меню чата или его профиля и вручную включите [автоудаление](https://telegram.org/blog/autodelete-inv2) через **1 сутки**. Проверьте таймер до первой отправки. Он действует на новые сообщения. Полный текст SMS виден на всех устройствах с активными сессиями Telegram. Очистка локальной очереди не удаляет копии из чата.

## 2. Получите образ и подготовьте файлы

Создайте пустой закрытый каталог. Скачайте в него [compose.yml](../compose.yml), [config.example.toml](../config.example.toml) и [secrets.env.example](../secrets.env.example) по ссылкам Raw из одной версии инструкции. Используйте Compose с командой `run` и образ, который её поддерживает. Ранние диагностические сборки для пересылки не подходят.

```sh
umask 077
mkdir sms-forwarder
cd sms-forwarder
# Поместите сюда три файла из предыдущего абзаца.
install -m 600 config.example.toml config.toml
install -m 600 secrets.env.example secrets.env
```

Выберите успешную публикацию в [CI](https://github.com/fUS1ONd/modem-sms-forwarder/actions/workflows/ci.yml?query=branch%3Adev). Введите тег `sha-` с первыми семью символами SHA или `dev`. Последний перемещается. Функция ниже получает digest всего индекса обеих платформ. Сверьте его со сводкой выбранного запуска CI.

```sh
image=ghcr.io/fus1ond/modem-sms-forwarder
resolve_image() {
    local digest
    digest=$(docker buildx imagetools inspect "$image:$1" --format '{{.Manifest.Digest}}') || return 1
    [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
    printf '%s@%s\n' "$image" "$digest"
}
read -r -p 'Тег образа: ' tag
candidate=$(resolve_image "$tag") && echo "$candidate"
```

При любой ошибке остановитесь. Для обычного Docker без переназначения UID используйте непривилегированного владельца файлов с доступом к Docker. Сохраните выбор в локальном `.env` для следующих сеансов. Если каталог готовит root, используйте UID и GID 10001. Внешние переменные с теми же именами имеют приоритет, поэтому снимайте их и в новых терминалах.

```sh
unset APP_IMAGE APP_UID APP_GID
uid=$(id -u)
gid=$(id -g)
if [[ $uid == 0 ]]; then uid=10001; gid=10001; fi
printf 'APP_IMAGE=%s\nAPP_UID=%s\nAPP_GID=%s\n' "$candidate" "$uid" "$gid" > .env
docker compose config -q
docker compose config --images
docker compose pull forwarder
```

Не запускайте сервис с UID 0. Для Docker с переназначением UID учитывайте отображение владельца на хосте.

## 3. Задайте настройки и получите chat_id

Откройте файлы локальным редактором. В `secrets.env` замените `TELEGRAM_BOT_TOKEN`. Если прокси требует авторизации, заполните обе строки `SOCKS5_USERNAME` и `SOCKS5_PASSWORD`, иначе оставьте обе закомментированными. Значения записываются без кавычек. Файл не нужно загружать в окружение оболочки.

В `config.toml` укажите адрес веб-интерфейса в `modem.base_url` и последние четыре цифры номера SIM строкой в `modem.sim_suffix`. Укажите `telegram.socks5_proxy` в формате `socks5h://proxy.invalid:1080`, заменив вымышленный хост и порт. Имя Telegram разрешает прокси. При отказе прокси прямого соединения нет. Остальные [параметры](configuration.md) можно оставить по умолчанию, включая `logging.level = "info"`.

Если ID неизвестен, получите его один раз через [getUpdates](https://core.telegram.org/bots/api#getupdates) для нового бота без webhook. Это ручной шаг оператора. Сам сервис обновления бота не читает. Выполните в приватном терминале. Отправьте выданную случайную строку **только** в подготовленный личный чат и нажмите Enter в терминале. Скрипт передаёт настройки curl через stdin и выводит только найденный ID, без тела ответа.

```sh
python3 - <<'PY'
import json, secrets, subprocess, tomllib
from pathlib import Path
from urllib.parse import quote

try:
    proxy = tomllib.loads(Path("config.toml").read_text())["telegram"]["socks5_proxy"]
    if not proxy.startswith("socks5h://") or not proxy[10:] or "@" in proxy:
        raise ValueError
    env = dict(line.split("=", 1) for line in Path("secrets.env").read_text().splitlines()
               if line.strip() and not line.lstrip().startswith("#"))
    if "SOCKS5_USERNAME" in env or "SOCKS5_PASSWORD" in env:
        auth = ":".join(quote(env[k], safe="") for k in ("SOCKS5_USERNAME", "SOCKS5_PASSWORD"))
        proxy = "socks5h://" + auth + "@" + proxy[10:]
    token = env["TELEGRAM_BOT_TOKEN"]
    url = f"https://api.telegram.org/bot{token}/getUpdates"
    marker = secrets.token_hex(12)
    print("Отправьте боту и нажмите Enter:", marker, flush=True)
    with open("/dev/tty") as tty:
        tty.readline()
    config = f"proxy = {json.dumps(proxy)}\nurl = {json.dumps(url)}\n"
    result = subprocess.run(["curl", "-q", "--config", "-", "--noproxy", "",
                             "--max-time", "20", "--silent", "--fail"],
                            input=config, text=True, capture_output=True, check=True)
    chats = {m["chat"]["id"] for u in json.loads(result.stdout)["result"]
             if (m := u.get("message")) and m.get("text") == marker
             and m["chat"]["type"] == "private"}
    chat_id, = chats
    print(chat_id)
except Exception:
    raise SystemExit("Проверьте прокси, токен и диалог с новым ботом, затем повторите.")
PY
```

Запишите положительное число без кавычек в `telegram.chat_id`. Не используйте ID из примера. После правок проверьте владельца и права обоих файлов. Для секретов требуется именно `0600`.

```sh
chmod 600 config.toml secrets.env
if [[ $(id -u) == 0 ]]; then chown 10001:10001 config.toml secrets.env; fi
stat -c '%u:%g %a %n' config.toml secrets.env
docker compose config --format json | jq '.services.forwarder | {user,command,network_mode,read_only}'
```

При `network_mode: host` контейнер видит сетевые интерфейсы хоста, включая локальный прокси. Входящих портов у сервиса нет. Корневая файловая система и оба файловых монтирования доступны только для чтения. Не ослабляйте права при ошибке доступа, проверьте соответствие UID.

## 4. Проверьте каждый участок до запуска

Выполняйте по одной команде. Продолжайте только после успешного результата.

```sh
docker compose run --rm forwarder --version
docker compose run --rm forwarder check-config --config /config.toml --secrets-file /secrets.env
docker compose run --rm forwarder check-modem --config /config.toml
docker compose run --rm forwarder test-telegram --config /config.toml --secrets-file /secrets.env
```

- Версия пакета может совпадать у разных ревизий. Для идентификации используйте сохранённый digest.
- `OK — конфигурация проверена` означает локальную проверку файлов без сети.
- `modem=ok` подтверждает прямой доступ к SMS API. Сравните счётчики входящих и непрочитанных до и после чтения на конкретной прошивке. `latest` и `page` — размеры выборок до 1 и 50 записей. `unknown` означает отсутствие данных. При ошибке проверьте режим HiLink, адрес, доступ без отдельного входа и доверие сертификату для HTTPS.
- `telegram=ok` подтверждает приём пробного сообщения. **Убедитесь, что оно пришло именно в ваш личный чат**, прежде чем передавать SMS. При `channel_unavailable` проверьте прокси, авторизацию, TLS, токен и доступность чата. При `rate_limited` дождитесь `retry_after`, при `request_rejected` проверьте параметры запроса. При `response_lost` ответ неизвестен, повтор может дать дубль.

## 5. Запустите сервис и проверьте очередь

```sh
docker compose up -d forwarder
docker compose ps
docker compose logs --no-log-prefix --no-color --tail 30 forwarder
```

Проверьте `startup` с `config=ok`, затем `sync` с `initial=true` и `result=ok`. Дождитесь обработки непрочитанных. Отправьте на SIM безобидную тестовую SMS. Найдите `delivery` с `type=sms` и `result=ok`, сравните сообщение в чате. Поле `delivery_latency_ms` считается от обнаружения, без ожидания ближайшего опроса.

**Перед каждой плановой остановкой или перезапуском** проверьте журнал текущего запуска. Повторите это и после подготовки нового образа, прямо перед заменой.

```sh
cid=$(docker compose ps -q forwarder)
started=$(docker inspect -f '{{.State.StartedAt}}' "$cid")
docker logs --since "$started" "$cid" 2>&1 |
  jq -c 'select(.event=="sync" or .event=="delivery" or .event=="poll") |
         {event,type,result,queue_depth,error,retry_delay_ms}' | tail -n 10
```

Нужна свежая успешная сверка или доставка с `queue_depth=0`. Если число положительное, восстановите канал и дождитесь подтверждений. При пустом выводе, ошибке или устаревших данных не считайте очередь пустой. На уровне `info` неизменившиеся быстрые опросы не печатаются, дождитесь полной сверки (по умолчанию до 5 минут). При `warn`/`error` штатных подтверждений не видно.

Счётчик включает ожидающие SMS, в том числе отправляемую, но не служебные уведомления и не изолированные отказы `result=rejected`. Такие SMS проверьте на модеме вручную. Даже сразу после проверки может поступить новая SMS. Остановка не ждёт опустошения очереди.

## 6. Обновите или откатите по digest

Сохраните совместимые файлы настроек в защищённом месте, если новая версия требует правок. При откате такой версии верните совместимые файлы до проверки старого образа. При смене только образа файлы остаются на хосте. Сверьте текущий образ с `.env`, сохраните его до замены. В новом терминале повторите определение `image` и функции `resolve_image` из шага 2.

```sh
unset APP_IMAGE APP_UID APP_GID
docker inspect -f '{{.Config.Image}}' "$(docker compose ps -q forwarder)"
docker compose config --images
cp -p .env previous.env
read -r -p 'Тег новой сборки: ' tag
candidate=$(resolve_image "$tag") && echo "$candidate"
```

После сверки нового digest со сводкой CI подготовьте замену. До команды `up` текущий процесс продолжает работать.

```sh
sed "s|^APP_IMAGE=.*|APP_IMAGE=$candidate|" previous.env > next.env
docker compose --env-file next.env pull forwarder
docker compose --env-file next.env run --rm forwarder --version
docker compose --env-file next.env run --rm forwarder check-config --config /config.toml --secrets-file /secrets.env
```

Повторите проверку очереди из шага 5. Если она пуста и проверки успешны, замените контейнер, затем повторите проверку запуска и доставки.

```sh
mv next.env .env
docker compose up -d --force-recreate forwarder
docker inspect -f '{{.Config.Image}}' "$(docker compose ps -q forwarder)"
```

Для отката сначала проверьте сохранённый digest и совместимость настроек.

```sh
docker compose --env-file previous.env config --images
docker compose --env-file previous.env pull forwarder
docker compose --env-file previous.env run --rm forwarder --version
docker compose --env-file previous.env run --rm forwarder check-config --config /config.toml --secrets-file /secrets.env
```

Если старый образ поддерживает только диагностику, **остановитесь на проверках** и оставьте рабочую версию для пересылки. На изолированном стенде для проверки замены можно после проверки очереди выполнить `docker compose down`, затем `cp -p previous.env .env` и первые две команды из шага 4. Для возобновления пересылки повторите обновление на digest с поддержкой `run`. При остановленном контейнере повторная проверка очереди перед `up` уже невозможна.

Для возврата к рабочему образу с поддержкой `run` снова проверьте очередь, затем выполните команды ниже и повторите шаг 5. Если текущий процесс уже упал, его очередь потеряна.

```sh
cp -p previous.env .env
docker compose up -d --force-recreate forwarder
docker inspect -f '{{.Config.Image}}' "$(docker compose ps -q forwarder)"
```

Для планового применения изменённых файлов также проверьте конфигурацию и очередь, затем выполните `docker compose up -d --force-recreate forwarder`. Для полной остановки после проверки очереди используйте `docker compose down`. Файлы останутся в каталоге. Не публикуйте их или необработанные диагностические данные.
