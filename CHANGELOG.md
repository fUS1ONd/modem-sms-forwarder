# История изменений

Все заметные изменения проекта фиксируются в этом файле.
Файл формируется локально по истории Git с помощью закреплённой версии `git-cliff`.

## v0.1.0 — 2027-01-01

### Новые возможности

- добавь проверку конфигурации и вывод версии без сети ([#14](https://github.com/fUS1ONd/modem-sms-forwarder/pull/14), [edeacc0](https://github.com/fUS1ONd/modem-sms-forwarder/commit/edeacc0cedb3e485571bbe4d7b4d5df36de2a9e5))
- добавить разовую проверку модема HiLink ([#15](https://github.com/fUS1ONd/modem-sms-forwarder/pull/15), [3f4faf7](https://github.com/fUS1ONd/modem-sms-forwarder/commit/3f4faf7346b36c396d6f9d95492e56b44d6bba8f))
- добавить тестовую отправку в Telegram через SOCKS5 ([#17](https://github.com/fUS1ONd/modem-sms-forwarder/pull/17), [456e2af](https://github.com/fUS1ONd/modem-sms-forwarder/commit/456e2afe3af064ecc7bcf482b0da7e1fc2daef4d))
- пересылать непрочитанные и новые SMS через очередь в памяти ([#19](https://github.com/fUS1ONd/modem-sms-forwarder/pull/19), [29ff1a1](https://github.com/fUS1ONd/modem-sms-forwarder/commit/29ff1a1d13a9da1270852b6d7c763d8cb67bd620))
- сверять многостраничный ящик и догонять SMS после восстановления модема ([#20](https://github.com/fUS1ONd/modem-sms-forwarder/pull/20), [534a0c1](https://github.com/fUS1ONd/modem-sms-forwarder/commit/534a0c16697e2465e52217a19f30205578af091a))
- сохранить порядок SMS при сбоях Telegram и сообщить о восстановлении доставки ([#21](https://github.com/fUS1ONd/modem-sms-forwarder/pull/21), [9d2abc8](https://github.com/fUS1ONd/modem-sms-forwarder/commit/9d2abc86eb96a83afbf161bf5f55163d96e8f48a))
- предупредить о заполнении памяти модема и новых SMS на SIM ([#22](https://github.com/fUS1ONd/modem-sms-forwarder/pull/22), [546240c](https://github.com/fUS1ONd/modem-sms-forwarder/commit/546240cd61d9e81efe67895f8bb0ffa031bc959d))
- сообщать о длительных сбоях приёма SMS и восстановлении ([#23](https://github.com/fUS1ONd/modem-sms-forwarder/pull/23), [ea0e1a3](https://github.com/fUS1ONd/modem-sms-forwarder/commit/ea0e1a3edb7175c6fb6cb2607092e03dbddeb4ce))

### Документация

- подготовить документацию и репетицию развёртывания готового образа ([#25](https://github.com/fUS1ONd/modem-sms-forwarder/pull/25), [a3dc7cd](https://github.com/fUS1ONd/modem-sms-forwarder/commit/a3dc7cd26626a1cdf23550e55a4a7b9cac99fc49))

### Автоматизация и CI

- добавить образы amd64 и arm64, Compose и публикацию dev в GHCR ([#16](https://github.com/fUS1ONd/modem-sms-forwarder/pull/16), [915dfdb](https://github.com/fUS1ONd/modem-sms-forwarder/commit/915dfdb02943368e8223bcda507d51fd57e6eac6))

### Обслуживание

- подготовь репозиторий и правила работы с задачами ([4ece935](https://github.com/fUS1ONd/modem-sms-forwarder/commit/4ece935e768309ad5ec0032ca737cd7ebc65611f))
