# История изменений

Все заметные изменения проекта фиксируются в этом файле.
Файл формируется локально по истории Git с помощью закреплённой версии `git-cliff`.

## v0.3.0 — 2027-01-02

[Полное сравнение изменений](https://github.com/fUS1ONd/modem-sms-forwarder/compare/v0.2.1...v0.3.0)

### Новые возможности

- обновлено оформление уведомлений Telegram через entities и компактные кнопки ([#69](https://github.com/fUS1ONd/modem-sms-forwarder/pull/69), [dd234ae](https://github.com/fUS1ONd/modem-sms-forwarder/commit/dd234aea5877fc5022227b9b3f13c82f6b1fc35e))

## v0.2.1 — 2027-01-02

[Полное сравнение изменений](https://github.com/fUS1ONd/modem-sms-forwarder/compare/v0.2.0...v0.2.1)

### Исправления

- убрать эмодзи с кнопки копирования и перенести тело SMS в начало сообщения ([#64](https://github.com/fUS1ONd/modem-sms-forwarder/pull/64), [ff83a2e](https://github.com/fUS1ONd/modem-sms-forwarder/commit/ff83a2e2f038366a887e0dac68570280b39300f2))

## v0.2.0 — 2027-01-02

[Полное сравнение изменений](https://github.com/fUS1ONd/modem-sms-forwarder/compare/v0.1.0...v0.2.0)

### Новые возможности

- выделять и копировать цифровые коды из SMS в Telegram ([#49](https://github.com/fUS1ONd/modem-sms-forwarder/pull/49), [e817267](https://github.com/fUS1ONd/modem-sms-forwarder/commit/e817267c866c54d00168f9d5a501876048ad85fe))
- распознавать Google, WebOTP и буквенно-цифровые коды в SMS ([#52](https://github.com/fUS1ONd/modem-sms-forwarder/pull/52), [70758bc](https://github.com/fUS1ONd/modem-sms-forwarder/commit/70758bcc3f5e2bd65c339d0c38c00d2cae93942e))

### Исправления

- заменена иконка кнопки копирования на премиум-эмодзи с fallback ([#59](https://github.com/fUS1ONd/modem-sms-forwarder/pull/59), [5f38c80](https://github.com/fUS1ONd/modem-sms-forwarder/commit/5f38c80d7db6993e21a59a658d24516779f82a61))

### Тесты

- добавить локальный стенд HiLink для подачи произвольных SMS без SIM ([#48](https://github.com/fUS1ONd/modem-sms-forwarder/pull/48), [72cae8f](https://github.com/fUS1ONd/modem-sms-forwarder/commit/72cae8f3a599e2f8c99a2153aafc974dd83553f1))
- подготовить и независимо проверить корпус SMS с кодами ([#47](https://github.com/fUS1ONd/modem-sms-forwarder/pull/47), [083d420](https://github.com/fUS1ONd/modem-sms-forwarder/commit/083d4203da9bcb22569317878e38801cc1abe533))
- измерить качество распознавания на независимой выборке ([#55](https://github.com/fUS1ONd/modem-sms-forwarder/pull/55), [039f8ba](https://github.com/fUS1ONd/modem-sms-forwarder/commit/039f8ba05f2ae00939430e16e52f9cc0ce07bcc7))

### Сборка

- добавить сборку и проверку релизных архивов Linux ([#53](https://github.com/fUS1ONd/modem-sms-forwarder/pull/53), [60badbc](https://github.com/fUS1ONd/modem-sms-forwarder/commit/60badbce72eb8e80a05118d1b6b29d6bd53e33f7))

### Автоматизация и CI

- автоматически удалять влитые ветки PR кроме main и dev ([#28](https://github.com/fUS1ONd/modem-sms-forwarder/pull/28), [3c8fc0c](https://github.com/fUS1ONd/modem-sms-forwarder/commit/3c8fc0c9748a127060b7f93c23f7230f6227fb89))
- добавлена проверка заголовков PR и новых коммитов ([#45](https://github.com/fUS1ONd/modem-sms-forwarder/pull/45), [4a4970b](https://github.com/fUS1ONd/modem-sms-forwarder/commit/4a4970baf3d0c2031988fde0df9b60d185695cfb))
- добавить проверку релизного тега и выбор проверенного образа ([#54](https://github.com/fUS1ONd/modem-sms-forwarder/pull/54), [c38066c](https://github.com/fUS1ONd/modem-sms-forwarder/commit/c38066c92c79684287a713d456fdfc6121c12f67))
- заменить pull_request_target на pull_request для удаления влитых веток ([#56](https://github.com/fUS1ONd/modem-sms-forwarder/pull/56), [06e48f5](https://github.com/fUS1ONd/modem-sms-forwarder/commit/06e48f509c7fdfbffe904edd7ae804c3e936277a))
- добавить публикацию версии в GHCR и GitHub Releases по тегу ([#58](https://github.com/fUS1ONd/modem-sms-forwarder/pull/58), [bc618e6](https://github.com/fUS1ONd/modem-sms-forwarder/commit/bc618e6d67b33f8ee08a4eb7f1c15d67351b91c9))

### Обслуживание

- настроить генерацию истории изменений v0.1.0 из Git ([#46](https://github.com/fUS1ONd/modem-sms-forwarder/pull/46), [0fd1a94](https://github.com/fUS1ONd/modem-sms-forwarder/commit/0fd1a941ae6c2b176e4b02ce2ff92b42bb1c72d8))
- добавить подготовку и сверку журнала изменений новой версии ([#50](https://github.com/fUS1ONd/modem-sms-forwarder/pull/50), [daadd75](https://github.com/fUS1ONd/modem-sms-forwarder/commit/daadd75b7dcff53ea621d4f7e791b6cdbc11bf75))

### Откаты

- откачена замена иконки кнопки копирования на премиум-эмодзи ([#60](https://github.com/fUS1ONd/modem-sms-forwarder/pull/60), [512be25](https://github.com/fUS1ONd/modem-sms-forwarder/commit/512be25079f6939246f190bbd1097da12cbc2b7d))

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
