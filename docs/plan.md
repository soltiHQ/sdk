# План разработки и проверка Solti SDK

Локальный срез `0.1.0-alpha.1`, минимальная версия Rust 1.100.1.
Ветка SDK `solit-new-sdk`, ветка LMX `codex/solti-new-sdk`.
SDK использует [Tenure 0.0.2](https://crates.io/crates/tenure/0.0.2) из crates.io.
[Ревью](review.md) объясняет принятые решения и выявленные риски.

## Этапы и критерии

1. **Локальное выполнение.** Типизированная функция запускается напрямую
   или под управлением Tenure. Сериализация, HTTP и хранилище подключаются отдельно.
2. **Совместное использование ресурсов.** Проверить границы очередей,
   эксклюзивность ключа, обработку отмены, очистку процессов и контейнеров.
3. **Управляемый агент.** Развести разовую команду и периодическую сверку
   состояния. Ограничить возможности каталогом хоста. Проверить сохранение
   намерения до выполнения и восстановление после прерывания.
4. **Адаптеры.** Подключить хранилища, поставщиков секретов, CLI,
   планирование, цепочки шагов, наблюдение и клиент Podium по выбору приложения.
5. **Публичный API.** Прогнать приложения вне workspace SDK, мигрировать
   самостоятельный демон LMX, сверить CLI и контракты, собрать целевые платформы.

## Матрица приёмки

«Прошло» относится к указанной локальной проверке. Раздел ниже фиксирует
платформы, команды и те границы, которые тест не покрывает.

| Требование | Крейты и публичный API | Проверка | Статус |
| --- | --- | --- | --- |
| Один запуск без `Clone` с таймаутом, типизированная ошибка, попытки и замена | `solti-runtime` · `Workload`, `Runtime::submit`, `submit_with_timeout`, `task`, `Context` | [local](../crates/solti-runtime/tests/local.rs), [documents](../examples/consumer/documents/src/main.rs) | Прошло |
| Очередь, отказ, объединение совместимых запросов, адресная отмена | `solti-runner` · `Runner::submit`, `Admission`, `Job::wait` | [FIFO, 64 клиента, паника, остановка](../crates/solti-runner/tests/queue.rs) | Прошло |
| Остановка группы TERM → grace → KILL, освобождение блокировки | `solti-process` · `Command::run_until`, `Local::drain` | [настоящие дочерние процессы](../crates/solti-process/tests/lifecycle.rs), [смена ревизии](../crates/solti/tests/replacement.rs) | Прошло |
| Разрешённые команды, stdin, проверка результата, секреты и фильтры | `solti-process` · `Allowlist`, `Executor`, `inspect_until`, `secret_stdin` | [commands](../crates/solti-process/tests/commands.rs), [executor](../crates/solti-process/tests/executor.rs) | Прошло |
| Приватная проверка строк с отменой, очисткой и общим лимитом | `solti::process` · `inspect`, `inspect_with` | [отдельный потребитель](../examples/consumer/src/main.rs) | Прошло на macOS ARM64 |
| Повторное использование готового маршрута вывода | `solti-runtime` · `Output::new`, `with_output` | [общий sink](../crates/solti-runtime/src/output.rs), [измерение](review.md#повторная-проверка-базового-api) | Без дополнительной аллокации |
| Версионированные команды, ресурсы, идентификаторы и типизированный ответ | `solti-model` · `Request`, `Status::decode_output` | [формат и типы](../crates/solti-model/tests/contracts.rs) | Прошло |
| Команда, повторная доставка, дрейф, удаление и смена ревизии | `solti-agent` · `Catalog::command/resource`, `dispatch_and_wait` | [agent](../crates/solti-agent/tests/agent.rs), [пример](../crates/solti/examples/agent.rs) | Прошло |
| Локальное разрешение и отзыв прав, проверка схемы | `solti-agent` · `authorize`, `command_with_schema`, `resource_with_schema` | [admission](../crates/solti-agent/tests/admission.rs) | Прошло |
| Подмена хранилища, восстановление и отказ записи | `solti-agent` · `Store`, `Memory`, `Checkpoint` | [собственный backend](../crates/solti-agent/tests/store.rs) | Прошло |
| Необязательная персистентность | `solti-storage` · `FileStore`, `SqliteStore` | [реальные файлы, транзакция и блокировки](../crates/solti-storage/tests/backends.rs), [перезапуск](../crates/solti/tests/storage.rs) | Прошло на локальной ФС |
| Загрузка и ротация секретов | `solti-secrets` · `Provider`, `File`, `Env`, `Secret` | [провайдеры](../crates/solti-secrets/tests/providers.rs) | Прошло |
| Подготовка, проверка конфига, список операций, версия, запуск | `solti-cli` · `Cli::run_with`, `read_json`, `shutdown_signal` | [startup](../crates/solti-cli/tests/startup.rs), [worker](../crates/solti/examples/worker.rs) | Прошло локально |
| Логи, прогресс, история, переполнение и восстановление по снимку | `solti-observe` · `output`, `History`, `Observer` | [локальная очередь](../crates/solti-observe/tests/local.rs), [наблюдение](../crates/solti/tests/observation.rs) | Прошло |
| Журнал и структурированные события | `solti-tracing` · `Logger`, `Events`, фичи `json-logs` и `journald` фасада | [фильтрация](../crates/solti-tracing/src/lib.rs), запуск `lmxd` | stderr проверен, journald только сборка |
| Метрики с ограниченными метками | `solti-prometheus` · `Prometheus::encode` | [текстовый экспорт](../crates/solti/tests/observation.rs) | Прошло, HTTP-сервер задаёт приложение |
| Экспорт в переданный Meter | `solti-opentelemetry` · `OpenTelemetry::new` | [InMemoryMetricExporter и сверка с Prometheus](../crates/solti-opentelemetry/tests/metrics.rs) | Прошло внутри процесса |
| Срабатывание расписания | `solti-cron` · `Cron::next_after/tick` | [календарь, отмена и реальные часы UTC](../crates/solti-cron/tests/schedule.rs) | Прошло |
| Последовательные шаги в одном слоте | `solti-runtime` · `workflow::then` | [ошибки и отмена между шагами](../crates/solti-runtime/src/workflow/tests.rs) | Прошло |
| Контейнер по локальному шаблону, бюджет и очистка | `solti-container` · `Engine::allow/run_until/drain` | [неоднозначные ошибки CLI](../crates/solti-container/tests/fixture.rs), [Docker](../crates/solti-container/tests/engine.rs) | Запуск и таймаут проверены на Docker, ошибки на тестовом CLI |
| Клиент Podium со сменным транспортом | `solti-podium` · `Transport`, `Session`, `Registration` | [потеря подтверждения](../crates/solti-podium/tests/session.rs), [телеметрия](../crates/solti-podium/tests/registration.rs) | Тестовый транспорт, сервер отсутствует |
| HTTPS и взаимная аутентификация | `solti-tls` · `ClientTls`, `Identity` и `solti-podium::Http` | [локальный TLS-сервер](../crates/solti-podium/tests/http.rs) | Реальные TLS и mTLS на loopback |
| Отмена во время попытки, запись вывода, подмена исполнения | `solti-test` · `TestContext`, `Recorder`, `MockWorkload`, `MockExecutor` | [через фасад](../crates/solti/tests/host.rs), [процесс](../crates/solti-test/tests/process.rs) | Прошло |
| Выбор уровня API и зависимостей | `solti` · 21 отдельная фича, `test-util` проброшена до Tenure | [CI](../Taskfile.yml), [внешние крейты](../examples/consumer/Cargo.toml) | 19 пакетов и 21 фича отдельно |
| Реальная миграция LMX | `lmxd` · `Runner`, `process::run_with`, `Logger` | LMX `crates/lmx/tests/{cli,owner}.rs`, `crates/lmxd/src/apply.rs`, запуск обоих бинарников | Пройден локальный контракт с тестовыми средствами Nix |

## Что запускалось

После исправлений по снимку C повторены проверки SDK и LMX на macOS ARM64.
Результаты Linux, реального Docker, отдельного прогона Tenure и аудита
зависимостей ниже относятся к предыдущему срезу. Независимая приёмка
исправлений остаётся открытой.

- macOS ARM64, пустой `CARGO_TARGET_DIR`. `task ci` включает форматирование,
  изолированные проверки крейтов и фичей, Clippy с запретом предупреждений,
  тесты, rustdoc и сборку примеров. 124 успешных теста SDK без фичей по
  умолчанию и 150 со всеми фичами, включая doctest. В каждом наборе отдельный
  Docker-тест пропущен по умолчанию. `task ci/package` перечисляет файлы.
  `cargo build --workspace --release --all-features --locked` проверяет сборку.
- `task ci/consumer` запускает три пакета отдельного workspace по одному.
  [Документы](../examples/consumer/documents/src/main.rs) используют только
  runtime, [остатки товаров](../examples/consumer/inventory/src/main.rs)
  проверяют повторную доставку заказа,
  [проверка по расписанию](../examples/consumer/src/main.rs) объединяет
  процесс, очередь и шаги. В последнем пакете три теста, включая
  инспектирование локального процесса и отмену во время работы.
- В копии внешнего потребителя из снимка C вызовы SDK заменили
  собственный таймер и ручную пересылку строк инспектора. Прошли шесть
  тестов и Clippy. [Измерения и решения по API](review.md#повторная-проверка-базового-api).
- Linux musl ARM64 и x86_64. Кросс-сборка Rust 1.100 с `rust-lld` и Zig
  для зависимостей на C. В одноразовых QEMU с ядром Alpine 6.18.60
  запущены тестовые бинарники `--workspace --all-features --lib --tests`.
  На каждой архитектуре прошли 125 тестов SDK, отдельный Docker-тест пропущен.
  Сетевое взаимодействие ограничено loopback.
- Реальный Docker проверялся отдельно на macOS с локальным образом BusyBox
  по digest. Проверены UID 65534, таймаут и подтверждение очистки. Команда
  запуска приведена в [инструкции](../crates/solti-container/README.md).
- LMX на каждой из трёх платформ прошёл 226 тестов, включая 43 CLI и 10 Owner.
  Отдельно выполнены `lmxd --transient` в тестовом корне, `lmx status --json`
  через Unix-сокет и остановка по SIGTERM. Для обеих архитектур Linux
  собраны и запущены release-бинарники. Файлы `contract` и `reference.json`
  не изменялись.
- Для LMX дополнительно проверены `concurrent_reserves_share_one_collection`
  и `a_cancel_stops_the_build_and_its_followers` из теста `owner`.
  В `cargo metadata --locked --format-version 1` проверены связи
  `lmxd → solti → solti-runtime → tenure`, `solti → solti-process`,
  `solti → solti-runner → solti-runtime` и пути к локальным манифестам.
  В метаданных также присутствует `solti-test`. Его нет в `cargo tree -p lmxd -e normal`
  и в артефактах `cargo build --locked -p lmxd --message-format=json`.
- Tenure проверен отдельно на его `Cargo.lock`. Прошли 114 тестов. Для четырёх lock-файлов
  (SDK, потребители, LMX, Tenure) использован `cargo audit -D warnings`
  с одной загруженной базой RustSec. Результаты привязаны к этому срезу базы.

## Границы приёмки

1. Работа с реальным новым Podium и публикация исключены из этого этапа.
   [Контракт](../crates/solti-podium/README.md) остаётся локальным.
2. Тесты LMX используют инструменты-фикстуры. Загрузка поколения NixOS,
   изменение реального профиля, системный журнал и обновление загрузчика
   на пользовательской VM не выполнялись. Скрипт упаковки архивов в Docker
   не завершился из-за отсутствия ответа демона. Бинарники проверены в QEMU.
3. Проверка OpenTelemetry использует настоящий SDK и экспорт в память.
   Внешний коллектор, сервер метрик и развёртывание парка агентов не запускались.
4. Удалённый CI из отдельного checkout не запускался. В описанных выше
   прогонах SDK использовал локальную копию Tenure с `wait_isolated`,
   а LMX подключал SDK по относительному пути. Эти результаты получены
   до перехода на Tenure из crates.io.
