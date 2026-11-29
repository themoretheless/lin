# Lin — план развития

Срез: **2026-11-29**, ветка `main`. Единственный файл с планом в репозитории: в нём хранится только несделанное. Всё реализованное перенесено в [CHANGELOG](../CHANGELOG.md), профильные документы `docs/` ([api-and-feature-matrix.md](api-and-feature-matrix.md), [storage-and-compatibility.md](storage-and-compatibility.md), [query-semantics.md](query-semantics.md), [migration-and-operations-runbooks.md](migration-and-operations-runbooks.md), [benchmark-and-evidence-guide.md](benchmark-and-evidence-guide.md)) и отчёты `benches/results/` ([2026-11-20-roadmap-acceptance](../benches/results/2026-11-20-roadmap-acceptance/report.md), [2026-11-29-g-perf-qualification](../benches/results/2026-11-29-g-perf-qualification/report.md)).

Открыто **10** пунктов общего backlog (часть II: исключительно проверки, требующие внешнего endpoint Kusto, нативных ОС Linux/Windows, физических GPU Vulkan/DX12, сетевой ФС или живых весов ONNX/Ollama; закрыто **1990 из 2000** пунктов) и **1** платформенно-зависимый замер части I (`P4.2` на физическом Linux `ext4` / `xfs`).

ID `LIN-xxxx` и `Rank` стабильны и не перенумеровываются (закрытые пункты удалены). Перед взятием пункта со статусом `candidate` или `qualification` сначала сверять с текущим кодом.

## Часть I. Производительность, хранение и OLAP-контур

### 1. Текущие архитектурные ограничения OLAP

- Полный eager in-memory SoA на этапе записи специализирован под встроенные коллекции (`docs`, `orders`, `users`, `facts`); произвольные пользовательские коллекции со схемой `Catalog` используют построчный `Vec<Row>` как источник истины и автоматически строят ленивое типизированное колоночное зеркало `ColMirror` (`DenseInt`, `DenseFloat`, `DenseTime`, `DenseBool`, `DenseText`, `Dict`) при чтении от `256` строк (либо явно через `Db::declare_columns` / `Db::enable_catalog_columns`).
- Многошаговые конвейеры `Filter` / `Project` / `Without` / `Sort` / `Skip` / `Take` (включая post-join цепочки) исполняются векторизованно над типизированными колонками `RecordBatch`; операторы за пределами этого набора (произвольные арифметические `extend`, сложные вложенные предикаты после `join` или многосторонние non-FK соединения) откатываются на `Vec<Row>`.

### 2. Открытые платформенные замеры части I

#### P4.2. Замер WAL фиксированной длины на Linux (`ext4` / `xfs`)
- Предвыделение экстентов `fallocate(FALLOC_FL_KEEP_SIZE)` внедрено в `reserve_wal_space`; остаётся провести нативный сравнительный замер на физическом Linux-хосте (`ext4` / `xfs`, `FALLOC_FL_KEEP_SIZE` + `fdatasync` против фиксированной длины с кадром-терминатором) и менять формат кадра-терминатора только при подтверждённом выигрыше.

| Пункт | Сложность | Ожидаемый эффект | Целевые проверки и бенчмарки |
|---|---|---|---|
| **P4.2** Замер preallocated WAL на Linux (`ext4` / `xfs`) | Средняя | Оценка `FALLOC_FL_KEEP_SIZE` vs кадр-терминатор на Linux | `durable_insert_*` на Linux |

### 3. Постоянные ворота приёмки

- `cargo check --all-targets` и `--all-features` (`0` предупреждений), `cargo test --release --all-features` (`100%` pass), `./scripts/format-compat.sh` (`100%` pass) и `AIRBUG_HUB="" ./scripts/ci-bench.sh` (`exit 0`).

## Часть II. Общий backlog

### Исполнимая очередь

| Пакет | Задачи | Конкретный результат и условие перехода |
|---|---|---|
| 4. Сохранность данных | D02–D06, D43 | Переиспользовать существующие oracle/fault injection; дополнить конкретные пробелы. Последний подтверждённый commit, mixed codecs, checkpoint, backup/follower и ошибки диска. Воспроизведённая потеря данных опережает performance. |
| 5. Память записи | LIN-0321, LIN-0322, LIN-0349 | Сначала измерить allocations, hit rate и retained bytes существующих пулов. Любой новый reuse должен пройти cold start, полный жизненный цикл с Drop, лимиты, alias isolation и ошибки. Не переносить освобождение памяти за таймер ради результата. |
| 6. Группировки | D19 | Расширять покрытие от уже принятого fixed-text single-key COUNT: много ключей, другие агрегаты, mixed numeric/NaN/zero, Unicode и quota exhaustion. Не считать узкий index-only fast path реализацией произвольного GROUP BY. |
| 7. Все восемь peers | LIN-0006, D01 | SQLite, DuckDB, PostgreSQL, MySQL, MSSQL, MongoDB, Kusto, pandas: одинаковый объявленный контракт и независимый readback. MSSQL — реальный native CI, comparative evidence приватно. Kusto — только реальный разрешённый endpoint; до него измерение отсутствует. |
| 8. Запросы и поиск | D10–D28, D31 | Выбирать по профилю: selectivity/skew, cardinality, ширина строк, index maintenance, joins/windows, FTS/vector и graph. Новая функция требует пользовательского сценария; ускорение — контроля fallback и стоимости обновлений. |
| 9. Ограниченные ресурсы | D09, D17–D18, D29–D36, D45 | RSS, streaming/backpressure, cancellation, readers/writer, CPU/GPU equivalence, replication recovery. Поддержка компиляции GPU не равна проверке на физическом устройстве. |
| 10. Поставка и API | D37–D44, D46–D50 | Стабильные API, schema/import/export, CLI и диагностика, воспроизводимая сборка, platform CI и документация. После каждого среза — runnable пример, релевантные проверки и ссылка на evidence. |

### Правило выбора следующего пункта

Сначала подтверждённая потеря данных или нарушение контракта, затем измеренный основной bottleneck, затем востребованная функция. При равном риске выбирать меньший самостоятельный результат. Области по 40 пунктов — структура каталога, а не требование завершить область целиком перед следующей.

Для каждого взятого пункта записывать: воспроизводитель/потребность → точный scope → зависимости → изменение → oracle и gate → raw evidence → итоговый статус и ограничения. Уже существующий механизм получает `covered` после проверки, отвергнутый эксперимент не повторяется без изменения гипотезы. Новые дефекты не объявляются найденными только потому, что их проверка включена в backlog.

Производительность принимать по [контракту бенчмарков](benchmark-contract.md). Новый [платформенный CI gate](../benches/results/2026-10-26-linux-ci-refresh/report.md) отделяет исторические абсолютные лимиты от same-run сравнений SQLite/DuckDB; изменение gate само по себе не ускоряет БД. Превосходство над всеми восемью peers остаётся отдельным незавершённым итоговым условием.

### Как исполнять

1. Начать с первых задач ниже; одновременно вести не более одной performance-гипотезы в одном benchmark checkout.
2. Перед изменением записать контракт, источники, baseline, ресурсы и критерий отказа. Пункт `qualification` не предполагает заранее наличия ошибки.
3. Сохранять API/ошибки/порядок/битовую точность там, где они являются контрактом; отдельное изменение семантики требует явного дизайна и миграции.
4. Не ослаблять sync, не отключать embedding/FTS/индексы и не исключать проигрыши ради победы. Новые peer-контракты описывать отдельно.
5. После узкой проверки запускать релевантные интеграционные проверки; ускорение сохранять только после независимого повтора с контролем. Отрицательный результат сохранять как evidence.
6. Блокированные endpoints не считать победами; пароли/токены в roadmap не помещать.
7. После каждого принятого изменения обновлять затронутые измерения и статус задач, не сдвигая стабильные ID.
8. Завершение всего backlog не равно автоматически завершению benchmark-цели: нужен отдельный audit всех named peers и сценариев.

### Волны

- **Волна A:** current baseline, CRC/format и Cell Hash/Eq qualification, profiling WAL, unmatched peer contracts.
- **Волна B:** native 1k и durable 1k/10k; сначала текущий профиль, затем по одному кандидату.
- **Волна C:** повторить read matrix и write coverage, подключить MSSQL/Kusto после настройки доступа.
- **Волна D:** ресурсы и корректность indexes/FTS/ANN/cursors/async, differential/crash harness.
- **Волна E:** cost model, spill, schema evolution, расширения API и эксплуатации.
- **Волна F:** внешние bindings, упаковка и широкая platform qualification.

Пункты из разных волн могут понадобиться раньше при подтверждённом дефекте. Здесь нет календарного обещания реализовать все 2000.

### Обозначения

- `P1` — первый triage: текущий bottleneck, совместимость, ресурсы или потенциально значимый инвариант. Не синоним подтверждённого critical bug.
- `P2` — следующий слой развития и квалификации.
- `P3` — дальний backlog, только после проверки полезности и crossover.
- `measured_gap` — конкретный проигрыш из текущего отчёта; `qualification` — ещё не проверенная граница; `candidate` — идея/дизайн; `blocked_external` — требуется внешний доступ.
- `S/M/L` — приблизительный объём исследования, не срок и не измеренная трудоёмкость.
- Связь с файлом означает релевантный модуль для triage, не найденный дефект на каждой его строке.

### Критерии готовности

- **G-PERF** (Оптимизации и измерительные гипотезы): Независимый oracle сохраняет значения/порядок/ошибки; baseline/candidate одного контракта, два набора ≥6 чередующихся process-pairs, контроль SQLite, 1k/10k native+durable при изменении записи; сохранить raw samples/hash/версии/RSS. Смешанный результат не считать ускорением.
- **G-CORRECT** (Корректность и границы): Сначала минимальный reproducer или формальная ambiguity, затем согласованный контракт и независимый oracle. До исправления тест воспроизводит проблему; после исправления проходят релевантные rollback/reopen/replay и границы. Если реализация уже корректна, записать covered, не менять код.
- **G-FEATURE** (Новые функции и дизайн): Сначала проверить наличие в текущем коде. Если отсутствует, описать API/семантику/ресурсные лимиты/ошибки/совместимость; затем сценарий пользователя и end-to-end проверка. Существующую функцию не реализовывать повторно.
- **G-API** (API и типизированные интерфейсы): Публичный пример и compile-time/runtime контракт; проверить downstream использование, стабильные типы, serialization и feature-disabled режим; зафиксировать совместимость и ошибки.
- **G-VERIFY** (Qualification и независимые проверки): Самостоятельный oracle/инвариант, детерминированный seed и минимизируемый fixture; намеренное нарушение ловится проверкой, реальная операция проходит. Сохранить failure artifact; green-only запуск без чувствительности к ошибке недостаточен.
- **G-OPS** (Эксплуатация и инструменты): Воспроизводимый сценарий запуска/отказа/очистки, сохранённые diagnostics и resource bounds. Не менять чужие объекты; секреты не попадают в вывод. Проверить нормальное завершение и отмену.
- **G-DOC** (Документация и доказуемые утверждения): Связать утверждения с текущим API, runnable примером или raw evidence; проверить ссылки и scope. Не публиковать старый результат как текущий или component microbench как скорость всей БД.

Для каждой строки итоговый критерий — её конкретный результат плюс указанный gate. Если критерий требует недоступной платформы/endpoint, статус остаётся непроверенным; mock/compile не заменяет live qualification.

### Приоритетный список — 10 пунктов

Количества: P1: 1, P2: 1, P3: 8; статусы: blocked_external: 1, candidate: 0, qualification: 9.

#### P1: 1 пунктов

| Rank | ID | Область | Задача | Тип | Статус | Объём | Gate |
|---:|---|---|---|---|---|---|---|
| 22 | LIN-0006 | [D01](#d01) | Получить тестовый endpoint Kusto | OPS | blocked_external | M | G-OPS |

#### P2: 1 пунктов

| Rank | ID | Область | Задача | Тип | Статус | Объём | Gate |
|---:|---|---|---|---|---|---|---|
| 178 | LIN-0086 | [D03](#d03) | Проверить fdatasync semantics Linux | CORRECTNESS | qualification | S | G-CORRECT |

#### P3: 8 пунктов

| Rank | ID | Область | Задача | Тип | Статус | Объём | Gate |
|---:|---|---|---|---|---|---|---|
| 1613 | LIN-1109 | [D28](#d28) | Проверить ONNX model output dimensions | CORRECTNESS | qualification | S | G-CORRECT |
| 1614 | LIN-1110 | [D28](#d28) | Проверить Ollama model output ordering | CORRECTNESS | qualification | S | G-CORRECT |
| 1634 | LIN-1154 | [D29](#d29) | Проверить Vulkan backend conformance | CORRECTNESS | qualification | S | G-CORRECT |
| 1635 | LIN-1155 | [D29](#d29) | Проверить DX12 backend conformance | CORRECTNESS | qualification | S | G-CORRECT |
| 1685 | LIN-1277 | [D32](#d32) | Проверить Linux mmap behavior | CORRECTNESS | qualification | S | G-CORRECT |
| 1687 | LIN-1279 | [D32](#d32) | Проверить Windows mapped-file behavior | CORRECTNESS | qualification | S | G-CORRECT |
| 1688 | LIN-1280 | [D32](#d32) | Проверить network-backed cold policy | CORRECTNESS | qualification | S | G-CORRECT |
| 1795 | LIN-1555 | [D39](#d39) | Проверить Windows path arguments | CORRECTNESS | qualification | S | G-CORRECT |

### Области и привязка к коду

Зависимости областей — контекст для чтения, а не требование закончить одну область перед другой.

<a id="d01"></a>

**D01. Бенчмарки и доказательства** — открыто 1 из 40. Модули: [benches/compare.rs](../benches/compare.rs), [scripts/bench-peers.py](../scripts/bench-peers.py), [docs/benchmark-contract.md](../docs/benchmark-contract.md).

<a id="d02"></a>

**D02. Формат WAL и checksum** — открыто 0 из 40. Модули: [src/persist/mod.rs](../src/persist/mod.rs), [src/crc.rs](../src/crc.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D01](#d01).

<a id="d03"></a>

**D03. Durable I/O и sync** — открыто 1 из 40. Модули: [src/persist/mod.rs](../src/persist/mod.rs), [src/ship.rs](../src/ship.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D01](#d01), [D02](#d02).

<a id="d04"></a>

**D04. Replay и восстановление** — открыто 0 из 40. Модули: [src/persist/mod.rs](../src/persist/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D02](#d02), [D03](#d03).

<a id="d05"></a>

**D05. Snapshot и checkpoint** — открыто 0 из 40. Модули: [src/persist/mod.rs](../src/persist/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [src/disk/mod.rs](../src/disk/mod.rs). Контекст: [D02](#d02), [D03](#d03), [D04](#d04).

<a id="d06"></a>

**D06. Транзакции и atomicity** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/exec.rs](../tests/exec.rs). Контекст: [D02](#d02), [D04](#d04).

<a id="d07"></a>

**D07. Mutations и bulk ingestion** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/exec.rs](../tests/exec.rs). Контекст: [D06](#d06), [D08](#d08), [D10](#d10).

<a id="d08"></a>

**D08. Cell и строковое представление** — открыто 0 из 40. Модули: [src/store/mod.rs](../src/store/mod.rs), [src/row.rs](../src/row.rs), [src/ast.rs](../src/ast.rs). Контекст: [D01](#d01).

<a id="d09"></a>

**D09. Владение и пулы памяти** — открыто 0 из 40. Модули: [src/row.rs](../src/row.rs), [src/batch.rs](../src/batch.rs), [src/cursor.rs](../src/cursor.rs). Контекст: [D08](#d08).

<a id="d10"></a>

**D10. Scalar indexes** — открыто 0 из 40. Модули: [src/index.rs](../src/index.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/query.rs](../tests/query.rs). Контекст: [D08](#d08), [D11](#d11).

<a id="d11"></a>

**D11. Ограничения и числовые ключи** — открыто 0 из 40. Модули: [src/index.rs](../src/index.rs), [src/check.rs](../src/check.rs), [tests/exec.rs](../tests/exec.rs). Контекст: [D08](#d08), [D13](#d13).

<a id="d12"></a>

**D12. Парсер и синтаксис** — открыто 0 из 40. Модули: [src/parse.rs](../src/parse.rs), [src/ast.rs](../src/ast.rs), [tests/lang.rs](../tests/lang.rs). Контекст: [D13](#d13).

<a id="d13"></a>

**D13. Type checking и semantics** — открыто 0 из 40. Модули: [src/check.rs](../src/check.rs), [src/catalog.rs](../src/catalog.rs), [tests/lang.rs](../tests/lang.rs). Контекст: [D08](#d08), [D46](#d46).

<a id="d14"></a>

**D14. Логический planner** — открыто 0 из 40. Модули: [src/plan.rs](../src/plan.rs), [src/explain.rs](../src/explain.rs), [tests/query.rs](../tests/query.rs). Контекст: [D13](#d13).

<a id="d15"></a>

**D15. Статистика и cost model** — открыто 0 из 40. Модули: [src/plan.rs](../src/plan.rs), [src/catalog.rs](../src/catalog.rs), [src/index.rs](../src/index.rs). Контекст: [D14](#d14), [D10](#d10).

<a id="d16"></a>

**D16. Execution pipeline** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/row.rs](../src/row.rs), [src/batch.rs](../src/batch.rs). Контекст: [D13](#d13), [D14](#d14).

<a id="d17"></a>

**D17. Cursors и streaming** — открыто 0 из 40. Модули: [src/cursor.rs](../src/cursor.rs), [src/query.rs](../src/query.rs), [src/async_db.rs](../src/async_db.rs). Контекст: [D16](#d16), [D34](#d34).

<a id="d18"></a>

**D18. Колонки и RecordBatch** — открыто 0 из 40. Модули: [src/batch.rs](../src/batch.rs), [src/row.rs](../src/row.rs), [src/query.rs](../src/query.rs). Контекст: [D08](#d08).

<a id="d19"></a>

**D19. Aggregations и GROUP BY** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/query.rs](../tests/query.rs). Контекст: [D08](#d08), [D13](#d13).

<a id="d20"></a>

**D20. Sorting и Top-K** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/cursor.rs](../src/cursor.rs), [src/store/mod.rs](../src/store/mod.rs). Контекст: [D08](#d08), [D13](#d13).

<a id="d21"></a>

**D21. Joins и relational composition** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/cursor.rs](../src/cursor.rs), [src/batch.rs](../src/batch.rs). Контекст: [D08](#d08), [D14](#d14).

<a id="d22"></a>

**D22. Window functions** — открыто 0 из 40. Модули: [src/window.rs](../src/window.rs), [src/exec/mod.rs](../src/exec/mod.rs), [tests/query.rs](../tests/query.rs). Контекст: [D08](#d08), [D19](#d19), [D20](#d20).

<a id="d23"></a>

**D23. FTS build и tokenizer** — открыто 0 из 40. Модули: [src/fts.rs](../src/fts.rs), [src/catalog.rs](../src/catalog.rs), [tests/query.rs](../tests/query.rs). Контекст: [D08](#d08), [D46](#d46).

<a id="d24"></a>

**D24. FTS query и scoring** — открыто 0 из 40. Модули: [src/fts.rs](../src/fts.rs), [src/exec/mod.rs](../src/exec/mod.rs), [src/cursor.rs](../src/cursor.rs). Контекст: [D23](#d23).

<a id="d25"></a>

**D25. FTS mutation и compaction** — открыто 0 из 40. Модули: [src/fts.rs](../src/fts.rs), [src/store/mod.rs](../src/store/mod.rs), [tests/delete_readback.rs](../tests/delete_readback.rs). Контекст: [D06](#d06), [D23](#d23).

<a id="d26"></a>

**D26. Hashing embeddings** — открыто 0 из 40. Модули: [src/embed.rs](../src/embed.rs), [src/exec/mod.rs](../src/exec/mod.rs), [tests/embed.rs](../tests/embed.rs). Контекст: [D08](#d08), [D13](#d13).

<a id="d27"></a>

**D27. ANN и HNSW** — открыто 0 из 40. Модули: [src/embed.rs](../src/embed.rs), [src/store/mod.rs](../src/store/mod.rs), [src/exec/mod.rs](../src/exec/mod.rs). Контекст: [D26](#d26), [D28](#d28).

<a id="d28"></a>

**D28. Vector search semantics** — открыто 2 из 40. Модули: [src/embed.rs](../src/embed.rs), [src/exec/mod.rs](../src/exec/mod.rs), [src/cursor.rs](../src/cursor.rs). Контекст: [D26](#d26).

<a id="d29"></a>

**D29. GPU resources и residency** — открыто 2 из 40. Модули: [src/gpu.rs](../src/gpu.rs), [src/gpu_regex.rs](../src/gpu_regex.rs), [tests/gpu.rs](../tests/gpu.rs). Контекст: [D18](#d18).

<a id="d30"></a>

**D30. GPU kernels и equivalence** — открыто 0 из 40. Модули: [src/gpu.rs](../src/gpu.rs), [src/shaders/compare.wgsl](../src/shaders/compare.wgsl), [tests/shaders.rs](../tests/shaders.rs). Контекст: [D29](#d29).

<a id="d31"></a>

**D31. Graph queries** — открыто 0 из 40. Модули: [src/graph.rs](../src/graph.rs), [src/store/mod.rs](../src/store/mod.rs), [src/cursor.rs](../src/cursor.rs). Контекст: [D08](#d08), [D06](#d06).

<a id="d32"></a>

**D32. Cold storage и mmap** — открыто 3 из 40. Модули: [src/disk/mod.rs](../src/disk/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [src/persist/mod.rs](../src/persist/mod.rs). Контекст: [D04](#d04), [D05](#d05).

<a id="d33"></a>

**D33. Async execution и backpressure** — открыто 0 из 40. Модули: [src/async_db.rs](../src/async_db.rs), [src/query.rs](../src/query.rs), [tests/query.rs](../tests/query.rs). Контекст: [D16](#d16), [D34](#d34).

<a id="d34"></a>

**D34. Concurrency и read snapshots** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/store/mod.rs](../src/store/mod.rs), [src/async_db.rs](../src/async_db.rs). Контекст: [D06](#d06).

<a id="d35"></a>

**D35. Replication transport** — открыто 0 из 40. Модули: [src/ship.rs](../src/ship.rs), [src/main.rs](../src/main.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D02](#d02), [D04](#d04).

<a id="d36"></a>

**D36. Followers и catch-up** — открыто 0 из 40. Модули: [src/ship.rs](../src/ship.rs), [src/persist/mod.rs](../src/persist/mod.rs), [src/main.rs](../src/main.rs). Контекст: [D35](#d35).

<a id="d37"></a>

**D37. Public Rust API** — открыто 0 из 40. Модули: [src/lib.rs](../src/lib.rs), [src/query.rs](../src/query.rs), [src/exec/mod.rs](../src/exec/mod.rs). Контекст: [D13](#d13).

<a id="d38"></a>

**D38. Typed queries и derive** — открыто 0 из 40. Модули: [lin-derive/src/lib.rs](../lin-derive/src/lib.rs), [src/row.rs](../src/row.rs), [src/query.rs](../src/query.rs). Контекст: [D37](#d37).

<a id="d39"></a>

**D39. CLI и интерактивность** — открыто 1 из 40. Модули: [src/main.rs](../src/main.rs), [src/explain.rs](../src/explain.rs), [tests/compute_cli.rs](../tests/compute_cli.rs). Контекст: [D37](#d37).

<a id="d40"></a>

**D40. Errors и диагностика** — открыто 0 из 40. Модули: [src/error.rs](../src/error.rs), [src/parse.rs](../src/parse.rs), [src/check.rs](../src/check.rs). Контекст: [D13](#d13).

<a id="d41"></a>

**D41. Observability** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/persist/mod.rs](../src/persist/mod.rs), [src/explain.rs](../src/explain.rs). Контекст: [D40](#d40).

<a id="d42"></a>

**D42. Property и differential testing** — открыто 0 из 40. Модули: [tests/lang.rs](../tests/lang.rs), [tests/query.rs](../tests/query.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D13](#d13).

<a id="d43"></a>

**D43. Crash и fault injection** — открыто 0 из 40. Модули: [src/persist/mod.rs](../src/persist/mod.rs), [src/ship.rs](../src/ship.rs), [tests/persist.rs](../tests/persist.rs). Контекст: [D02](#d02), [D03](#d03), [D04](#d04).

<a id="d44"></a>

**D44. CI и платформы** — открыто 0 из 40. Модули: [.github/workflows/bench.yml](../.github/workflows/bench.yml), [scripts/ci-bench.sh](../scripts/ci-bench.sh), [tests/shaders.rs](../tests/shaders.rs). Контекст: [D01](#d01), [D42](#d42).

<a id="d45"></a>

**D45. Безопасность и resource limits** — открыто 0 из 40. Модули: [src/exec/mod.rs](../src/exec/mod.rs), [src/persist/mod.rs](../src/persist/mod.rs), [src/ship.rs](../src/ship.rs). Контекст: [D40](#d40).

<a id="d46"></a>

**D46. Catalog и schema evolution** — открыто 0 из 40. Модули: [src/catalog.rs](../src/catalog.rs), [src/check.rs](../src/check.rs), [src/exec/mod.rs](../src/exec/mod.rs). Контекст: [D06](#d06).

<a id="d47"></a>

**D47. Import и export** — открыто 0 из 40. Модули: [src/main.rs](../src/main.rs), [src/row.rs](../src/row.rs), [src/batch.rs](../src/batch.rs). Контекст: [D18](#d18), [D46](#d46).

<a id="d48"></a>

**D48. Operations и lifecycle** — открыто 0 из 40. Модули: [src/main.rs](../src/main.rs), [src/persist/mod.rs](../src/persist/mod.rs), [src/ship.rs](../src/ship.rs). Контекст: [D03](#d03), [D04](#d04), [D05](#d05).

<a id="d49"></a>

**D49. Build и distribution** — открыто 0 из 40. Модули: [Cargo.toml](../Cargo.toml), [Cargo.lock](../Cargo.lock), [src/lib.rs](../src/lib.rs). Контекст: [D44](#d44).

<a id="d50"></a>

**D50. Документация и продуктовый контракт** — открыто 0 из 40. Модули: [README.md](../README.md), [CHANGELOG.md](../CHANGELOG.md), [docs/benchmark-contract.md](../docs/benchmark-contract.md). Контекст: [D01](#d01), [D37](#d37).
