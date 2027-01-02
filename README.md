# modem-sms-forwarder

[![CI](https://github.com/fUS1ONd/modem-sms-forwarder/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/fUS1ONd/modem-sms-forwarder/actions/workflows/ci.yml)
[![Rust 1.100.1](https://img.shields.io/badge/Rust-1.100.1-orange)](rust-toolchain.toml)
[![Последний релиз](https://img.shields.io/github/v/release/fUS1ONd/modem-sms-forwarder?label=release)](https://github.com/fUS1ONd/modem-sms-forwarder/releases)
[![Linux amd64 и arm64](https://img.shields.io/badge/Linux-amd64%20%7C%20arm64-blue)](docs/container.md)
[![MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)

Сервис читает входящие SMS с одного Huawei HiLink и пересылает их в один личный чат Telegram. Он также предупреждает о длительном отказе приёма, заполнении памяти модема и изменениях счётчиков отдельной памяти SIM.

**Путь SMS** — прямое чтение локального API HiLink → очередь в RAM → HTTPS через обязательный SOCKS5 → Telegram. Прямого подключения к Telegram при сбое прокси нет. Сервис не открывает входящих портов, не удаляет SMS, не меняет статус прочтения командами и не управляет сетью модема.

При обычном опросе раз в секунду цель — до 3 секунд от появления SMS в начале списка до подтверждения Telegram при пустой очереди и исправной связи. Это не время доставки оператором или показа на телефоне.

Вымышленный пример уведомления

```text
Ваш бумажный журавлик готов.

ExampleShop · SIM 0012
15.06.2026 12:34:56 МСК
```

Весь текст виден во всех активных сессиях Telegram. **После перезапуска очередь потеряна.** Сервис снова отправит разрешённые непрочитанные SMS, даже если они уже приходили в чат. Прочитанные или удалённые за время сбоя могут быть пропущены. Во время работы новые SMS учитываются независимо от прочтения.

## Совместимость

Готовый образ [`ghcr.io/fus1ond/modem-sms-forwarder`](https://github.com/fUS1ONd/modem-sms-forwarder/pkgs/container/modem-sms-forwarder) для `linux/amd64` и `linux/arm64` публикуется из `dev`. Для установки через Docker Compose компилятор не нужен.

| Статус | Модель и прошивка | Основание |
| --- | --- | --- |
| Проверены на реальном устройстве | Пока нет подтверждённых сочетаний | [Живая приёмка v0.1.0](https://github.com/fUS1ONd/modem-sms-forwarder/issues/12) ещё не зафиксирована |
| Предполагаются | Huawei в режиме HiLink с доступными без дополнительного входа `SesTokInfo`, `sms-count` и `sms-list` | Нужна проверка конкретной прошивки, включая сохранение статуса прочтения |

Режим только с AT-командами не поддерживается. Из отдельной памяти SIM сервис получает только счётчики.

## С чего начать

- [Установка, диагностика, обновление и откат](docs/deploy.md)
- [Конфигурация и секреты](docs/configuration.md)
- [Архитектура и жизненный цикл SMS](docs/architecture.md)
- [Контейнер и проверка платформ](docs/container.md)
- [Локальный стенд HiLink без SIM](docs/local-stand.md)
- [Коды подтверждения в SMS: форматы, кнопки копирования и ограничения](docs/sms-codes.md)
- [GitHub Releases](https://github.com/fUS1ONd/modem-sms-forwarder/releases) · [GitHub Issues](https://github.com/fUS1ONd/modem-sms-forwarder/issues) · [Участие в разработке](CONTRIBUTING.md)
