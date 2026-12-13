# Lin

Lin — язык и движок БД (встраиваемый локально, сетевой primary/replica, горизонтально шардированный и с холодным уровнем в Object Storage): пайпы, типизированный каталог, два мира записи (`append` / reducer), свой план и Kusto-подобная аналитика поверх горячего и холодного уровней. Не SQL.

**1.0** — production-ready ядро (durable `--data`, backup, lock-free `ReadDb`, `SharedDb` group-commit транзакции, compaction, flock, quotas, `SyncMode`, cold/mmap + zone maps/trigram Bloom, WAL shipping, durable follower, **stable** Queryable/cursor/typed/async/columnar `RecordBatch`, **FTS postings** `FtsSeek`, **HNSW + SQ8** векторный индекс, внешние биндинги `bindings/{lin-ffi,lin-py,lin-wasm}`) **и распределённый контур**:
1. Сетевой TCP/TLS-сервер (`LinServer` / `ServerClient` / `ReplicaPoolClient`, протокол `LINS\x01` + `LCRC`): batch group-commit на primary, lock-free пул читателей, `Consistency::{Weak, Session, AtLeastGen, Strong}`, `WorkloadGroup` и догон реплик (WAL + cold bootstrap).
2. Горизонтальный шардинг (`ShardRouter` / `ShardedCluster`): Jump Consistent Hash, прунинг шардов по предикатам, параллельные DML/DDL и `insert_batch` (`Column::gather`), двухфазные распределённые `summarize` (HLL `dcount`, t-digest `percentile`, `arg_max`/`arg_min`), whole-row `ArgExtremum` и top-k pushdown (`sort | skip | take | window`).
3. Холодный уровень в Object Storage (`ColdObjectStore`, `FsObjectStore`, HTTP/1.1 + `rustls` SigV4 `S3HttpObjectStore`): `.lseg` CRC32C-бандлы, манифест `LRMF\x01`, lazy 1-GET открытие (`RemoteCacheConfig`), гидратация таблиц по требованию (`run_remote`) и табличный LRU-кэш (`evict_cold_cache_to`).

Сейчас в репозитории есть парсер, typecheck, cost-based IR плана, in-memory/cold columnar store (один писатель на шард/узел, lock-free `ReadDb`), WAL+snapshot с compaction и CRC32C-верификацией, сетевой RPC, шардированный кластер, S3/FS cold offload, CLI-подкоманды (`serve`, `client`, `shard`, `remote`, `import`, `export`, `inspect`, `health`, `readiness`, `repl`, `mcp`, `opencli`, `tools`, `call`, `rpc`, `codemode`), стек **MCP + Code Mode + OpenCLI** (`lin::mcp`, `.mcp.json`, `integrations/opencli/`), а также C99/C11 FFI (`lin-ffi`), Python wheels (`lin-py`) и `wasm32-unknown-unknown` пакет (`@lin-db/wasm`). Multi-master записи в один и тот же шард нет.

## Стабильный API (1.0 SemVer)

Публичный контракт: `Db::{empty,fixture,open,open_with,open_read,open_follower,open_follower_with,bootstrap_follower,close,checkpoint,run,run_batch,insert_batch,execute,execute_batch,execute_returning,scalar,run_group,transaction,prepare,prepare_named,prepare_query,explain_as,reader,export_backup,import_backup,import_backup_into,export_wal_since,apply_wal,stats,with_quotas,with_sync_mode,with_embedder}`, `ReadDb::{run,prepare,stats,clone}`, `SharedDb` / `SharedTransaction` / `Transaction`, `Quotas`, `SyncMode`, `OpenOpts`, `Embedder` / `HashingEmbedder`, плюс `parse` / `parse_statement_batch` / `compile` / `run` / `explain*`, типы `Handle` / `Done` / `Prepared` / `PreparedNamed` / `Error` / `Row` / `RowExt` / `ProjectedRow` / `RecordBatch` / `Column` / `Cell` / `Store` / `Plan` / `Stats` / `ReopenPhases` / `VERSION`.

**Также stable:** `Queryable` / `BoundQueryable` / `query::pred`, `QueryCursor`, `FromRow` / `LinRow` / `FromCell` / `ToCell` / `map_rows` / `cell_get` / `cell_opt`, `Db::execute` / `scalar`, `Queryable::{first,first_or,first_typed,single,scalar,cursor,buffered}`, `QueryCursor::next_typed`, feature `async` (default-on): `AsyncDb` / `AsyncReadDb` / `to_vec_async` / `stream_*` (`spawn_blocking`, не async storage).

### Queryable + typed + async

```rust
use lin::query::pred;
use lin::{Db, LinRow, MatchPath, Queryable};

let mut db = Db::fixture();

// explain without string DSL
let plan = Queryable::from("docs")
    .filter(pred::eq("wing", "rag"))
    .take(5)
    .explain(&mut db)?;

let _one = db.from("docs").filter("wing == \"rag\"").select(["id"]).first()?;
let _hits: i64 = db.from("docs").count().scalar_as()?;

#[derive(LinRow)]
#[lin(collection = "docs")]
struct DocTitle { id: String, title: String }
let _page: Vec<DocTitle> = db.from_typed::<DocTitle>()?.take(5).to_vec_typed()?;
let _wal = db
    .from_typed::<DocTitle>()?
    .filter(|d| d.title.has("WAL"))
    .take(5)
    .to_vec_typed()?;
let mut cur = db.from_typed::<DocTitle>()?.take(5).cursor()?;
let _ = cur.next_typed::<DocTitle>();

// Keyset paging — prefer over deep skip (field must allow `>`: num/time, not text id)
let page1 = db.from("orders").select(["id", "total"]).sort("total", false).take(20).to_vec()?;
let last = page1.last().unwrap().get("total").and_then(|c| c.as_f64()).unwrap();
let page2 = db.from("orders").after("total", last).sort("total", false).take(20).to_vec()?;

// Lazy cursor: filter|project|skip|take, FK join, hop d=1, search lex|hybrid|take
let mut cur = Queryable::from("orders")
    .filter(pred::gt("total", 100.0))
    .join("users", "user_id")
    .select(["id", "users.email", "total"])
    .take(10)
    .cursor(&db)?;
assert!(cur.is_lazy());
while let Some(row) = cur.next_projected() {
    let row = row?; // shared field schema + Vec<Cell>, no BTreeMap per row
    let _email = row.get("users.email");
}

// hop depth=1 is lazy; match / hop depth>1 materialize
let _ = Queryable::from("docs")
    .filter(pred::eq("id", id))
    .hop("wikilink")
    .select(["id", "title"])
    .to_vec(&mut db)?;
let _ = Queryable::from("docs")
    .filter(pred::eq("id", id))
    .match_path(MatchPath::fwd("wikilink", "b"))
    .select(["id", "b.title"])
    .to_vec(&mut db)?;

// search: hybrid (default), lex (FTS), or vec
let _ = Queryable::from("docs").search_lex("wal").take(5).cursor(&db)?;
let _ = Queryable::from("docs").search_vec("wal shipping").take(5).to_vec(&mut db)?;
```

**Lazy cursor:** `filter` / `project` / `without` / `skip` / `take`, `join`/`left_join` по FK (включая холодный уровень), **`hop` depth `1..=3`**, **`search lex|vec|hybrid` + take**. Для проекций `next_projected()` возвращает compact `ProjectedRow`; обычный `Iterator<Item=Row>` сохранён совместимым. Deep `skip` дороже keyset (`.after` + `take`).

**OLAP рядом с row-API:** `Db::run` / `Prepared::run` → `Vec<Row>`; `run_batch` → [`RecordBatch`] (типизированные колонки `Int`/`Float`/`Time`/`Bool`/`Text`/`Dict`/`Binary`). Векторизованно исполняются `filter | project | without | sort | skip | take`, `summarize`, окна и hot/cold join; иначе прозрачный fallback в `Vec<Row>`. См. [CHANGELOG](CHANGELOG.md) и [docs/api-and-feature-matrix.md](docs/api-and-feature-matrix.md).

Features: `derive`, `async` — в `default` (часть `1.0` контракта). Opt-in: `parallel` (`rayon`), `gpu` (`wgpu` Metal/Vulkan/DX12), `embed-ollama` (`OllamaEmbedder`), `embed-onnx` (`OnnxEmbedder`), `compress-{zstd,lz4,flate,wal}`.

`Db::reader()` — in-process lock-free снимок текущего `gen`. `open_read` — shared **FENCE** (можно рядом с writer; checkpoint ждёт readers). `export_wal_since` / `apply_wal` — ship WAL; **`apply_wal` на primary durable запрещён**; на **follower** (`open_follower` / `bootstrap_follower`) пишет frames в log и применяет (hot standby). In-memory `apply_wal` как раньше. `pin`/`unpin` — memory-pins. Snapshot: `0x03`/`LIN\x04`/`LIN\x07` + `LCRC` CRC32C trailer (двусторонне совместимо с `v0.7.1`, проверяется `./scripts/format-compat.sh`).

`Db::run_group([...])` и `SharedDb` group-commit исполняют конкурентные транзакции и пачки атомарно, делая общий `SyncMode::Full` WAL flush на группу. Ошибка откатывает всю группу, включая live indexes, HNSW и FTS.

## Production guarantees (1.0)

| Есть | Нет |
|---|---|
| Crash после успешного commit (`SyncMode::Full`) → WAL + `LCRC` snapshot/segments | Multi-master запись в один и тот же шард |
| Exclusive `LOCK` (writer↔writer) + `SharedDb` group-commit | SQL-совместимый парсер (свой пайп-диалект) |
| Shared `FENCE` — `open_read`∥writer; lock-free `ReadDb` снимки | Полный распределённый 2PC между шардами |
| Сетевой TCP/TLS `LinServer`, `ReplicaPoolClient`, `ShardedCluster` | |
| Холодный уровень (`DiskEngine` `mmap` + zone maps + S3/FS `ColdObjectStore`) | Линеаризуемая консенсус-репликация в `CacheNode` (gossip/RAFT в `lin::cache` — **experimental best-effort**) |
| FTS postings (`FtsSeek` + BM25 + фразы) и HNSW / `SQ8` векторный поиск | |
| Quotas, `CapabilityPolicy`, телеметрия Prometheus/OTel, C/Python/WASM биндинги | |

Память = snapshot + lazy cold page-in + WAL tail. Durable `Db` на `Drop` — best-effort checkpoint.

## Лаконичный диалект

После `|` голый предикат — это `where`. В запросе `{ id, title }` — проекция. `where` и `pick` остаются синонимами.

```
docs | wing == "rag" and ts > ago 7d | { id, title, room }
docs | id == "e7c98d54-b4d6-4165-86e9-9b999e7ce9c3"
docs | title has "wal"
docs | title has_ci "wal"
docs | title ~ "wal"
docs | title ~ "wal" | count
docs | title ~ /wal.*/i
docs | not (wing == "rag")
docs | room is null or room is not null
orders | status in ["paid", "shipped"]
orders | total > 100 | join users on user_id | { id, users.email, total }
orders | sum total
orders | sum total by user_id
orders | avg total by user_id
orders | min total by user_id
orders | max total by user_id
orders | summarize { n: count, rev: sum total, p95: percentile(total, 95), uniq: dcount user_id } by bin(ts, 1h)
orders | arg_max ts by user_id
docs | without { body, embedding }
employees | window row_number sort salary desc as rnk | rnk <= 10
employees | window rank by dept sort salary desc as rnk | rnk <= 3
employees | window dense_rank by [dept, role] sort [salary desc, id asc] as rnk
employees | window sum salary sort salary asc as running_sal
employees | window avg salary sort salary asc rows between 2 preceding and current row as rolling_avg
employees | window lead salary by dept sort salary asc as next_sal
employees | window first_value salary by dept sort salary asc as lowest_sal
docs | hop wikilink | { id, title }
docs | id == "…" | graph wikilink depth=2 | { rel, from, to }
docs | id == "…" | match -wikilink-> b | { id, b.title }
docs | id == "…" | match a -wikilink-> b -wikilink-> c | { a.title, b.title, c.title }
docs | id == "…" | match -wikilink*1..2-> b | { b.title }
docs | id == "…" | match <-wikilink- src | { src.title }
docs | id == "…" | match -[e:wikilink]-> b | { e.from, e.to, b.title }
docs | search "wal*" | take 20
docs | search "wal" | take 20
docs | wing == "rag" | { id, title } | skip 40 | take 20
docs | { id } | union orders | { id }
let x = docs | wing == "rag" | { id }
x | take 5
append facts { s: "lin", p: tagged, o: "db" }
insert docs [
  { uri: "raw://a", title: "A", layer: "wiki" },
  { uri: "raw://b", title: "B", layer: "wiki" }
]
append facts [
  { s: "a", p: tagged, o: "x" },
  { s: "b", p: tagged, o: "y" }
]
append edges [
  wikilink "a" -> "b",
  wikilink "b" -> "c"
]
update docs[wing == "rag"] cas each { room: "inbox" }
delete docs[wing == "old"] cas each
index docs [wing, ts]
index orders [user_id, ts]
index docs unique [uri]
update docs[id == "…"] cas "sha256:…" { room: "inbox" }
delete docs[id == "…"] cas "sha256:…"
delete edge wikilink "a" -> "b"
delete facts[s == "lin" and p == tagged and o == "db"]
rel cites
owned stamp { hash: text, ts: time }
col notes { title: text, stamp }
filter docs layer == "wiki"
docs all | take 5
unfilter docs
```

`union` — совместимые столбцы по имени после последней проекции каждой стороны. `hop` — узлы по ребру (depth 1..=3). `graph` — те же обход и лимиты, но строки рёбер `{ rel, from, to }` (после шага scope = edges). `match` — path pattern: `-rel-> bind`, `<-rel- bind`, `-rel*1..3-> bind`, `-[e:rel]-> bind` (до 3 hops, depth ≤3; edge bind только при depth 1). Узлы как `bind.field`, ребро как `e.rel`/`from`/`to`. `let` — только чтение, не запись. Несколько `append`/`insert`/`delete`/`update` в одной строке `run()` — один пакет, один `gen` (или ничего); запросы после записи видят новое состояние; любая ошибка откатывает всё. Список в `insert`/`append` — один `InsertPack`/`Append`, один `gen`. `cas each` читает hash каждой строки на старте пакета и CAS-ит все; смена mid-pack откатывает всё. `update`/`delete` без `cas` / `cas each` — ошибка. Пустой `[]` — ошибка. `with edge` на списке insert запрещён. `col` / `rel` / `index` создают живую коллекцию/ребро/индекс в store. `owned stamp { hash, ts }` — value object: поля впечатываются в коллекцию, отдельной таблицы нет. `filter docs pred` — каталожный предикат на **чтение** (план видит первый `Filter`); `docs all` / `Queryable::ignore_filters` его обходят; `unfilter` снимает. Запись (`update`/`delete` по pred) фильтр не прячет. Связи — объявленные `rel`/`fk` и явный `join`/`hop`/`match`, не Include. Чтение — snapshot/`ReadDb` без трекера; запись — `update … cas` / один `run()` = один `gen`.

Составной индекс: порядок полей = leftmost prefix. `wing == "rag" and ts > ago 7d` по `[wing,ts]` — `IndexSeek index=docs[wing,ts]` (равенство слева + range на следующем). Только `wing ==` — тот же индекс. Только `ts >` — scan, leftmost не закрыт. `id ==` остаётся `Get`. `wing == "rag" or wing == "sys"` — несколько seek по индексу и объединение; если хоть одна ветка `or` не индексируется — scan.

`has` — целое слово (граница токена). `~ "…"` — подстрока. `~ /…/i` — регулярка (литерал проверяется при компиляции). `ago 7d` = `now - 7d` (единица обязательна). `timestamp(1700000000123)` — абсолютное Unix-время в миллисекундах, тип `time`; принимает знаковое i64, включая даты до эпохи.

`summarize { alias: agg, ... } by k1, bin(ts, 1h)` считает несколько метрик за один проход (`count`, `sum`, `avg`, `min`, `max`, точный/HLL `dcount`, точный/t-digest `percentile`, скалярные `arg_max`/`arg_min`) по нескольким ключам и интервалам `bin(...)` (длительность или числовой шаг). `arg_max field [by ...]` / `arg_min field [by ...]` возвращают целую строку с максимумом/минимумом; `without { ... }` / `without a, b` исключают указанные поля, сохраняя разреженность строк и пропуская ненужные колонки на холодном уровне.

Запись — отдельный statement, не хвост пайпа. Неизвестный столбец, hop без `rel`, join без `fk`, `update` без `cas` — ошибка компиляции.

Неявный `take 50`. `skip N` / `offset N` — отбросить первые N строк (пейджинг: `skip 40 | take 20`). `search` / `search hybrid` — RRF(lex + vec): lex через **FTS postings** (`FtsSeek`, поля с `fts` в каталоге), vec через локальный hashing-эмбеддер (`embed_id`, по умолчанию dim из суффикса `/768`); не нейросеть. `search lex` — только FTS+residual score. `search vec` — cosine по полю `embedding` (пишется на insert / `reembed`). Подмена: `Db::with_embedder`.

## Roadmap

[План развития](docs/roadmap.md) — единственный файл с планом: производительность и OLAP-контур, улучшения, qualification, API. Сделанное — в [CHANGELOG](CHANGELOG.md).

Вне плана: multi-writer, полный MVCC, consensus, DuckDB как storage backend.

## Hot standby (recipe)

Primary держит writer lock на `--data` (в т.ч. пока крутится `wal-serve`). После checkpoint log пуст — bootstrap с backup, sync догоняет только хвост WAL.

```bash
# 1) primary: данные + portable backup
lin --data primary run 'insert docs { uri: "raw://a", title: "A", layer: "wiki" }'
lin --data primary backup export /tmp/boot.linbak

# 2) follower из backup
lin --data follower follower bootstrap --backup /tmp/boot.linbak

# 3) primary: ещё запись (не закрывать / не checkpoint'ить зря перед serve)
lin --data primary run 'insert docs { uri: "raw://b", title: "B", layer: "wiki" }'

# 4) в одном терминале — отдать WAL (держит writer lock)
# localhost: plaintext ok. Другая машина: --tls-cert/--tls-key --token
lin --data primary wal-serve --listen 127.0.0.1:9876 --token lab

# 5) в другом — one-shot sync (или --loop 2)
lin --data follower follower sync --from 127.0.0.1:9876 --token lab
lin --data follower follower status
lin --data follower --follower run 'docs | take 10'
```

Low-level: `lin --data follower --follower apply-wal frames.bin`. API: `lin::ship::{pull, pull_with, serve_blocking_opts}`. Token also via `LIN_SHIP_TOKEN`. TLS: `--tls-ca` on the follower (or `--tls-insecure` only in lab).

## Бенчмарки (airbug-bench): Lin vs SQLite vs DuckDB vs Postgres vs MySQL

Сравнительные hot paths в `benches/compare.rs` через [airbug](https://github.com/themoretheless/airbug) (`airbug-test` + `airbug-bench` @ git `release`, `Suite`, `harness = false`).

```bash
# список кейсов
cargo bench --bench compare -- --list

# быстрый прогон (нужен --release; airbug-bench отказывается от debug)
cargo bench --bench compare -- --profile quick

# как в CI: без durable/cold/wal + markdown + .airbug-bench/ci/
# после прогона печатает ссылку на airbug dash (http://127.0.0.1:8790/)
./scripts/ci-bench.sh

# только point get / insert / join / append_log / FTS / фазовый профиль
cargo bench --bench compare -- --filter point_get
cargo bench --bench compare -- --filter insert_bulk_1k --samples 8
cargo bench --bench compare -- --filter join
cargo bench --bench compare -- --profile quick --filter append_log
cargo bench --bench compare -- --profile thorough --tag fts
cargo bench --bench compare -- --profile thorough --tag phase
```

### CI

Workflow [`.github/workflows/bench.yml`](.github/workflows/bench.yml) на `push`/`pull_request` → `main`: `--profile quick`, без Docker. В отчёте Lin / SQLite / DuckDB / HashMap; Postgres и MySQL пропускаются без серверов. FTS query cases включены; диагностические `*phase*` и шумные durable/cold/wal/reopen cases исключены. После прогона `scripts/check-bench-budget.py` требует победу Lin над SQLite и DuckDB в том же запуске на `point_get` / `filter_eq` / `join_inner`; отсутствие измерения, проигрыш или ничья — ошибка. Исторические числа [`benches/ci-baseline.json`](benches/ci-baseline.json) сохраняют **warn** >1.5× и **fail** >3× только при совпадении OS/architecture. На другой платформе они выводятся как справка. Это шесть peer-сравнений одного CI-процесса, а не полная восьми-peer квалификация; совпадение OS/architecture не гарантирует одинаковое железо.

Где смотреть: **Actions → bench → Job summary** (markdown-таблица) и artifact **`bench-report`** (`run.json` + `report.html` + `bench-report.md`). Локально: `./scripts/ci-bench.sh` сразу печатает (и при живом hub открывает) **airbug dash** `http://127.0.0.1:8790/`, затем гоняет бенчи в `.airbug-bench/ci/` (hub: `cargo run -p airbug-hub -- serve --root <lin>`).

Движки: **Lin**, **SQLite** (`rusqlite` bundled), **DuckDB** (bundled; собирается на mac aarch64), **Postgres** / **MySQL** (опционально, через URL), плюс **HashMap** только для point get. N=10 000 для тёплых чтений (fixture; setup вне тайминга). Bulk insert: схема/индекс в setup, в тайминге только запись.

Postgres bulk insert проверяет все шесть записанных полей отдельным подключением после commit, вне таймера. Помимо построчного INSERT в транзакции есть `insert_native_1k/postgres_copy` и `insert_native_10k/postgres_copy`: binary COPY с теми же индексами, проверкой числа строк и полным readback.

MySQL native fixtures используют уникальные обычные InnoDB-таблицы в выбранной БД; общий `docs`/`users`/`orders` не переиспользуется. Cleanup удаляет только таблицы конкретной fixture. Нужны CREATE/DROP TABLE privileges. `insert_native_1k/mysql_batch` и `insert_native_10k/mysql_batch` выполняют один подготовленный multi-row INSERT в транзакции: подготовка вне таймера, создание параметров, запись и commit внутри. Native и построчные bulk cases проверяют все шесть полей отдельным соединением после измерения.

Для проверки затрат нормализации FTS на bulk insert можно задать `LIN_BENCH_MIXED_CASE=1` и выбрать `--filter insert_bulk`: заголовки fixture будут со смешанным регистром у всех движков. Этот режим предназначен для вставок; обычные read cases используют условия для стандартных строчных заголовков.

Сравнимо: point get по id, `wing ==`, range `wing`+`ts`, substring (`title ~ "wal" | count` ≈ `COUNT(*) … LIKE '%wal%'`), materialize `SELECT id,title`, **join** (10k `orders` ⋈ 1k `users` по FK; Lin `run_batch` / SoA+`RecordBatch` и lazy cursor vs SQL `INNER JOIN`; плюс `total > 100` затем join), bulk insert 1k/10k, **append_log** (`append facts` vs `INSERT INTO logs`) 1k/10k.
Join: row-API (`run` → `Vec<Row>`) и OLAP-путь (`run_batch` → `RecordBatch`) рядом; бенч join меряет batch. DuckDB — референс columnar OLAP.  

Lin-only diagnostics:
- **FTS:** `fts_lex_selective`, `fts_lex_common`, `fts_lex_miss`, `fts_hybrid_common`, плюс `reopen_phase_5k/rebuild_fts`. Lex `take` использует bounded top-k heap и клонирует только результат; SQL `LIKE` остаётся отдельным сравнительным shape.
- **Insert phases:** обычный insert, `lin_no_embed`, `lin_no_embed_no_scalar_index` и `lin_no_embed_no_scalar_no_fts`; последовательные разницы оценивают цену hashing embedder, scalar-index и FTS maintenance.
- **Cursor phases:** `lin_cursor_open`, `lin_cursor_scan_project`, `lin_cursor_scan_projected_row`, обычный и compact lazy join cursor. Разницы отделяют setup, `Row=BTreeMap` materialization и join probe/emission.
- **Reopen phases:** полный hot/cold open рядом с отдельными rebuild row maps / scalar indexes / FTS на 5k строк. `Stats::reopen` даёт real-open breakdown: setup/lock, snapshot decode, WAL replay, metadata/head, indexes, row maps и FTS.
- **Group commit:** `group_commit_16/lin_sequential_full` против `lin_grouped_full` — одинаковые 16 уникальных append statements, 16 flush против одного.

Не сравниваем здесь (и не подтасовываем): Lin `hop`/`match`, neural vec, CAS — отдельный слой. Фазовые цифры являются диагностическими разностями медиан, не additive tracing: их нельзя механически суммировать из-за cache state и allocator noise.

Таргетированный `thorough` прогон 2026-09-17 (один процесс, локальная машина): FTS common top-20 `568 → 182 µs`; insert 10k full `27.38 → 20.47 ms`; compact scan/project `1.68 → 0.90 ms`; compact SoA join cursor `1.70 → 0.48 ms`; hot reopen 5k `158.6 → 82.0 ms`; 16 уникальных Full commits `5.05 ms` sequential против `0.83 ms` grouped. Это benchmark evidence, не переносимый SLA.

### Расширенное сравнение и контракт

[`docs/benchmark-contract.md`](docs/benchmark-contract.md) фиксирует условия измерений.
`scripts/bench-peers.py` сравнивает проверяемые результаты Lin с SQLite, DuckDB,
PostgreSQL, MySQL, MongoDB, SQL Server, Kusto и pandas. Недоступные движки дают
неполный отчёт и ненулевой exit code; `--require-wins` дополнительно проверяет
победу Lin в каждом измеренном сценарии. Rust row API и Python driver/DataFrame
API измеряются отдельно от существующего native Rust harness.

```sh
python3 -m venv .bench-venv
.bench-venv/bin/python -m pip install -r scripts/bench-peers-requirements.lock
cargo build --release --example peer_bench
.bench-venv/bin/python scripts/bench-peers.py --engines lin sqlite duckdb postgres mysql mongo pandas --repeats 3 --require-wins --output .airbug-bench/peers
```

Update/delete: подготовка вне таймера, read-back validation, 1k/10k/100k строк.
`--max-iterations 1 --warmup-ms 0` ограничивает дорогие fresh-input прогоны.

### Postgres / MySQL

Postgres fixtures создают отдельную схему `lin_bench_*` для каждого подключения и удаляют её при завершении. Таблицы остаются обычными WAL-logged таблицами; schema setup и cleanup находятся вне таймера. Пользователю подключения нужен `CREATE` на тестовой базе. Для отдельного прогона PostgreSQL установите `LIN_BENCH_SKIP_MYSQL=1`: это отключает подключение и setup MySQL.

Без сервера кейсы пропускаются (Lin/SQLite/DuckDB всё равно бегут). URL: `LIN_BENCH_PG_URL` / `LIN_BENCH_MYSQL_URL`, иначе авто-probe локальных портов.

```bash
# рекомендуемый стек (в корне lin)
docker compose -f docker-compose.bench.yml up -d
# либо явно:
export LIN_BENCH_PG_URL='postgresql://lin:lin@127.0.0.1:55432/lin'
export LIN_BENCH_MYSQL_URL='mysql://lin:lin@127.0.0.1:53306/lin'
```

Альтернативы из `Documents/Sources`:
- MySQL smoke из **dbill**: `docker compose -f ../dbill/docker-compose.yml up -d mysql` → `mysql://dbill:dbill@127.0.0.1:33306/dbill_smoke`
- Postgres через Homebrew: задача **ppduster** `macos-stack-postgres` (`postgresql@17`); после старта сервиса probe `postgresql://postgres@127.0.0.1:5432/postgres`

Dev-deps: `airbug-test` (тестовый фреймворк) и `airbug-bench` (бенчи) с ветки `release`; плюс `postgres` / `mysql`.

## Release-сборка для Linux

Команда `scripts/build-linux-release.sh` собирает CLI `lin` и `lin-peer-worker`. На x86_64 GNU/Linux нужен статический архив `libtcmalloc_minimal.a` из пакета разработки gperftools. Путь к архиву можно задать через `LIN_TCMALLOC_ARCHIVE`. На ARM64 используется штатный аллокатор. [Результаты проверки кандидата](https://github.com/themoretheless/lin/blob/1914ef5bf/benches/results/2026-11-26-linux-linked-allocator.md)

## Запуск

```bash
cargo test
cargo build

# план (дерево)
cargo run -- explain 'docs | wing == "rag" | search "wal" | { id, title } | explain cost'

# выполнить на fixture (эфемерная память, без --data)
cargo run -- run 'docs | wing == "rag" | { id, title }'
cargo run -- run --explain 'docs | search "wal" | take 5'

# граф плана
cargo run -- explain --graph mermaid 'docs | wing == "rag" | search "wal" | { id, title }'
cargo run -- explain --graph dot 'docs | wing == "rag" | search "wal" | { id, title }'

# то же с диском (переживает рестарт процесса)
cargo run -- --data .lin run 'insert docs { uri: "raw://n/p", title: "hi", layer: "wiki" }'
cargo run -- --data .lin run 'docs | uri == "raw://n/p" | { id, title }'
cargo run -- --data .lin run --file batch.lin
cargo run -- run - < batch.lin
```

То же в языке: `| explain graph` (Mermaid) и `| explain dot` (Graphviz). `| explain run` после исполнения пишет фактические `rows`/`ms`.

CLI: `lin run '<запрос>'` печатает строки и `gen`. `lin run --file batch.lin` и `lin run -` читают программу из файла / stdin. `lin explain '<запрос>'` печатает план или ошибку компиляции. `lin --data .lin run '…'` пишет в каталог данных. Hot standby: `wal-serve` + `follower sync` (см. recipe выше); low-level `apply-wal`. `lin backup export|import`, `lin stats`, `lin version`.

## Backup

```bash
lin --data .lin backup export /tmp/lin-bak.json
lin backup import /tmp/lin-bak.json --data .lin2
lin --data .lin2 stats
```

Формат backup — `LIN\x04` + MessagePack (self-contained; legacy JSON backup ещё читается). Export перед записью делает checkpoint, если store durable.

## Данные на диске

Без `--data` store эфемерный (fixture в памяти) — так живут текущие тесты языка и исполнителя.

`--data <dir>` открывает durable store: exclusive flock → snapshot (`LIN\x04` MessagePack, legacy JSON) + optional `fts/*.bin` + replay tail → RAM. `lin stats` печатает все `reopen_*_ms` фазы. Запись: flush при `Full` / на checkpoint при `Normal`; `run_group` объединяет атомарную группу в один flush. Checkpoint пишет self-contained snapshot (+ `fts/*.bin` postings, опционально `cold/*.bin` cache) и **обнуляет log**.

```
.lin/
  LOCK       advisory flock (writer exclusive / open_read shared)
  head       JSON: gen, catalog_hash, embed_id
  log        append-only WAL (compacted on checkpoint):
             `LIN\x06` CRC32 envelope (columnar / MessagePack); reads `LIN\x02` / `LIN\x01` / legacy JSON
  snapshot   `LIN\x04` MessagePack(Snapshot), self-contained (legacy JSON reads)
  fts/       posting lists (`LIN\x05`) per FTS collection; rebuild if missing/stale
  cold/      optional mmap cache of large collections (rows also inlined in snapshot)
```

Пакет лога: `{"gen":N,"next_id":N,"pack":{"type":"insert"|"insert_bulk"|"append_fact"|"append_facts_bulk"|"append_edge"|"append_edges_bulk"|…}}`. Ячейки: `{"t":"Text","v":"…"}`. Bulk-формы пишут один record вместо Batch-of-N. Обрезанная последняя запись лога игнорируется; при открытии лог обрезается до последнего целого фрейма. `insert … with edge` кладёт рёбра в тот же пакет. Несколько записей в одном `run()` или bulk-список — один `batch` / `*_bulk`. Индекс живёт в `schema_index` + snapshot `extra_indexes`; при open пересобирается. FTS postings — `fts/*.bin` на checkpoint; несовпадение gen/nrows/fields → rebuild.

## Как смотреть граф

**Mermaid** — вставить блок в GitHub / Notion / любой рендер Markdown:

````markdown
```mermaid
flowchart TD
  n0["Reduce Read"]:::reduce
  n1["Take 50 implicit"]:::read
  n0 --> n1
```
````

**DOT** — в SVG:

```bash
lin explain --graph dot 'docs | search "wal"' | dot -Tsvg > plan.svg
```

Узлы — IR плана, рёбра — поток данных. Цвет/форма по эффекту: Read (синий), Append/запись (оранжевый), Reduce (фиолетовый).

Новые WAL-фреймы используют `LIN\x06` с CRC32 по codec/payload. Чтение прежних форматов сохранено; старые бинарники/replication followers не читают новый envelope и должны обновляться вместе с writer. Snapshot и backup остаются `LIN\x04`. Codec 3 внутри `LIN\x06` компактно записывает разреженные embedding-векторы с точным сохранением битов, включая `-0.0` и NaN. Плотные/малые векторы сохраняют codec 2. Перед использованием codec 3 обновите все readers/followers; прежние форматы продолжают читаться. Размер кадра по-прежнему ограничен 16 MiB, сумма декодированных sparse-векторов и их контейнеров — 64 MiB.

## Experimental GPU compute

Покрытие API, операции и результаты проверки: [compute support](docs/compute-support.md).

`cargo run --release --features gpu --example gpu_check` проверяет настоящий
GPU: cosine против CPU, vec/hybrid и reader; печатает адаптер, погрешность и
время с передачей данных. Программный адаптер отвергается.

```rust,ignore
let gpu = std::sync::Arc::new(lin::gpu::GpuCompute::new()?);
let mut db = lin::Db::fixture().with_gpu(gpu);
let rows = db.run("docs | search vec \"wal\" | take 20")?.rows;
```

Feature `gpu` включает wgpu, пользовательский WGSL compute API и шейдеры
фильтрации, regex, агрегатов, joins, сортировки, поиска и обхода графа.
GPU-бэкенд сохраняется в `Db::reader()`. Размер пакетов ограничен лимитами
устройства. Инициализация и ошибки
readback возвращаются явно; без `with_gpu` остаётся CPU. Это native API,
блокирующий до завершения GPU; из async вызывается через существующий
`spawn_blocking`.

GPU накапливает в f32, CPU — в f64: почти равные scores могут поменять порядок
или перейти порог 0.01. GPU принимает только конечные компоненты. Executor хранит последний корпус
векторов на GPU, загружая его заново при смене embedding, их порядка или
размерности запроса. Проверка Arc-владельцев корректна и при прямой мутации
публичного Store; gen не служит единственным признаком изменения.
Упаковка и загрузка входят в первый запрос; следующие передают query и scores.
Это полный cosine scan, ANN-индекса пока нет; ускорение не гарантируется. Парсер, hashing embedder, FTS postings,
WAL и storage пока выполняются на CPU.

### Пользовательские compute-шейдеры

`lin::gpu::GpuCompute` также предоставляет общий native compute API:
`compile_wgsl(source, entry)`, `storage_buffer(bytes)`,
`dispatch(kernel, bind_groups, [x, y, z])`, `read_buffer(buffer)`.
Каждый dispatch оставляет ресурсы на GPU: несколько шейдеров можно выполнять
последовательно, считывая только окончательный результат.
`ComputeKernel::bind_group_layout` возвращает отражённый layout.
`gpu::native` экспортирует используемую версию wgpu; `device()` / `queue()`
дают доступ к uniform/storage buffers, textures, samplers, явным layouts,
command encoders и другим native ресурсам. `checked` преобразует ошибки
валидации и выделения памяти в `lin::Error`; операции внутри него нельзя
вкладывать в другой `checked`. При прямом использовании native API управление
валидацией и синхронизацией остаётся у вызывающего кода.

Проверка пользовательских шейдеров и ошибок на реальном GPU:

```bash
cargo test --release --features gpu --test gpu -- --ignored --nocapture
```

Executor использует compute для числовых/текстовых/regex фильтров, boolean
масок, count, sum, joins, stable sort, lexical/vector/hybrid scoring и ranking,
hop/graph/match. Подготовка строк, Unicode metadata, dictionaries, проекции,
skip/take/union и сборка результата выполняются на CPU. Query pipelines ещё
не объединены в один полностью резидентный GPU-план.

`GpuCompute::with_options(GpuOptions)` задаёт backend, power preference,
optional features и limits; неподдерживаемые требования возвращают ошибку.
Для повторных запросов `upload_vectors(dim, vectors)` создаёт `GpuVectors`,
а `cosine_resident(query, &mut corpus)` передаёт только запрос и считывает
scores. Корпус привязан к устройству; `&mut` предотвращает одновременные записи
в его result buffers. Executor автоматически использует этот кеш;
`Db::gpu_cache_stats()` / `ReadDb::gpu_cache_stats()` показывают uploads/hits.
Каждый снимок получает отдельный кеш. `Db::enable_gpu` подключает устройство
к уже открытому Db; `Db::gpu()` / `ReadDb::gpu()` возвращают backend для
пользовательских compute pipelines.

CLI:

```bash
cargo run --release --features gpu -- run --gpu 'docs | search vec "wal" | take 5'
```

Без feature `gpu` флаг возвращает явную ошибку. Для durable Db используйте
обычный `--data <dir>` перед `run`; GPU-кеш не сохраняется в WAL или snapshot.


Числовые `==`, `!=`, `>`, `<`, `>=`, `<=` и комбинации `and` / `or`
исполняются compute-шейдерами при подключённом GPU, включая `run_batch`,
ReadDb и запросы с `count`. Сравнения f64 выполняются через упорядоченные
64-битные ключи (две компоненты u32), без округления до f32; i64 equality
сохраняет точность выше 2^53. NaN, infinity, signed zero и отсутствующие
значения сохраняют CPU-семантику. Извлечение значений, упаковка ключей,
проекция остаются на CPU; count вычисляется отдельным шейдером. Для числового GPU-фильтра
executor использует общий scan, обходя CPU-оптимизации index/count/project;
ускорение относительно индекса не обещается. Смешанные числовые/текстовые предикаты также используют GPU. `GpuCompute::comparison_dispatches()`
показывает фактическое число отправленных числовых dispatch.


Текстовые equality/inequality, подстрока `~`, `has` и `has` с игнорированием
регистра теперь выполняются шейдером. UTF-8 байты, Unicode-границы слов и
посимвольный lowercase подготавливаются на CPU по тем же правилам Rust,
что исходный executor. Пустые строки и Null сохраняют прежнюю семантику.
Regex также вычисляется GPU NFA-интерпретатором; в смешанном предикате
маски объединяются шейдером boolean. Текст разбивается на пакеты по лимитам
устройства; строка или needle сверх лимита возвращают Error.

`count` и `count by` считают на GPU через atomic counters. Групповые ключи
и их ID готовятся на CPU; каждый пакет возвращает u32 counters, накопленные
в i64 без потери точности. Порядок и представление групп сохраняют CPU API.
`text_dispatches()` / `count_dispatches()` показывают реальные dispatch.

`sum field by group` складывает на GPU в исходном порядке строк каждой группы.
WGSL реализует IEEE-754 binary64 через пары u32, поэтому native f64 не требуется,
включая Metal. Сохраняются округление ties-to-even, signed zero, subnormal,
overflow и infinity; NaN возвращается как canonical quiet NaN (payload не сохраняется).
Конечные результаты проверены побитово против CPU, включая границы пакетов.
Dictionary групп и преобразование Cell в f64 выполняются на CPU по прежним правилам.
Накопитель остаётся на GPU между пакетами; `sum_dispatches()` считает dispatch.
Один invocation последовательно складывает свою группу и просматривает пакет;
это обеспечивает порядок CPU, но не гарантирует ускорение. Размер пакета до 4096 строк;
число групп ограничено буферами и dispatch-лимитами устройства.
Lazy cursors для collection с цепочкой `filter` / `join` / `project` / `skip` / `take`
выполняют поддержанные фильтры и joins на GPU. ID-join читает до 1024 исходных
строк за порцию. При неуникальном FK берётся одна исходная строка за порцию;
она может дать много правых совпадений, которые хранятся до выдачи результатов.
Несколько неуникальных joins могут дополнительно увеличить эту порцию результата.
Открытие курсора не запускает compute; порядок операций сохраняется,
`take` останавливает чтение, ошибки последующих порций возвращаются при чтении.
`next_projected()` сохраняет общую схему полей. Проекции собираются на CPU.
Lazy lex/hybrid search использует GPU matching/scoring; `run`, `run_batch`
и buffered queries используют перечисленные GPU-операции.


`join` / `join left` теперь используют GPU для сопоставления FK-ключей в
`run`, `run_batch`, ReadDb и ленивых курсорах. Ключи кодируются в dictionary IDs на CPU;
отсутствующий ключ получает ID 0 и не совпадает ни с одной строкой.
Для FK на `id` GPU строит lookup через atomicMax, затем выполняет probe;
последний дубликат правой строки выигрывает, как в CPU hash path.
Для неуникальных ключей возвращаются все правые строки в исходном порядке.
Этот путь сопоставляет ключи блоками (O(left × right)); большие ID dictionaries
также используют его, если плотная таблица не помещается в лимит буфера.
Поэтому GPU не гарантирует ускорение относительно CPU hash join.
Сборка итоговых Row и проекция пока выполняются на CPU.
`join_dispatches()` показывает реально отправленные build/probe/matching.
Схема `run_batch` после последней проекции сохраняет порядок колонок
и при пустом результате, включая общий fallback path.


`sort` теперь использует стабильный GPU merge sort: каждый проход выполняет
параллельный binary-search merge над GPU-индексами, без промежуточных readback.
Null, UTF-8 text, bool, vector compact labels, числа и time используют тот же
порядок, что CPU. Числа сортируются по 64-битным ключам, без округления в f32;
signed zero и равные ключи сохраняют исходный порядок в обоих направлениях.
NaN теперь определённо идёт после остальных чисел при ascending (перед ними
при descending); все NaN равны для сортировки. CPU comparator использует ту
же политику, устраняя прежний нетранзитивный порядок NaN.
CPU подготавливает ключи и переставляет Row по окончательным GPU-индексам.
Ключи/текст/индексы должны помещаться в лимиты буферов и dispatch; превышение
возвращает Error. Ускорение относительно CPU sort пока не измерено.
`sort_dispatches()` показывает число реально отправленных merge passes.

`hop`, `graph`, lazy hop и `match` используют резидентные compute-обходы,
описанные ниже. CPU кодирует ключи и собирает Row; `graph_dispatches()` показывает
отправки BFS/DFS. Reverse relations и обратные match hops сохраняют прежнюю семантику.
Lazy hop depth=1 выполняет фильтрацию исходных строк и обход при open;
resolve индексов и выдача строк происходят на CPU. Покрывающий индекс может
устранить исходный фильтрационный dispatch. Ускорение обходов не измерено.

Лексический поиск передаёт проверки подстрок и целых слов в compute-шейдеры,
в том числе для FTS-кандидатов и lazy lex/hybrid cursors. CPU готовит строку
`title + body + snippet`, применяет Rust lowercase и разбивает query по whitespace.
Веса остаются прежними: +1 за substring токена, +2 за целое слово, +3 за всю phrase.
Повторные токены считаются повторно; punctuation-токен не получает бонус целого слова.
Накопление целочисленных весов выполняется GPU-шейдером в резидентном буфере
из двух u32 на score; перенос между младшим и старшим словом сохраняет i64 точность.
`weight_dispatches()` показывает эти отправки. Лексическое ранжирование и top-k используют стабильную GPU-сортировку scores;
RRF также использует GPU reciprocal, binary64 aggregation и sorting;
векторная часть hybrid использует существующий GPU cosine. `text_dispatches()`
подтверждает реальное сопоставление шейдером. Ошибки лимитов/readback возвращаются
через Result, в lazy search — при построении ранжированных индексов на open.
Ускорение относительно CPU lexical scoring не измерено.

Лексический score-аккумулятор сохраняется на GPU между токенами и phrase.
Маски текстового matching передаются аккумулятору прямо в GPU-буферах без
промежуточного readback. Текстовые порции и score-порции могут иметь разные границы:
compute добавляет веса только в соответствующее пересечение диапазонов.
Буферы накопителя разбиваются по storage/dispatch-лимитам; окончательные scores
читаются после всех весов. Переполнение диапазона i64 возвращает Error.

Лексический поиск ранжирует scores стабильным GPU merge sort по точным i64-ключам,
без преобразования в f64; равные scores сохраняют порядок исходных строк.
Для FTS сохраняется порядок `score desc, row index asc`. Top-k выбирается из
GPU-отсортированного списка, вместо CPU heap. Это полная сортировка кандидатов,
а не отдельный GPU partial-selection алгоритм; действуют лимиты буферов сортировки.
`sort_dispatches()` подтверждает ранжирование, в том числе при открытии lazy search.
Фильтрация нулевых scores, выбор префикса индексов и сборка Row остаются на CPU.

Hybrid reciprocal rank fusion теперь вычисляется compute-шейдером: denominator
`61 + rank` передаётся как u32, GPU выполняет корректно округлённое `1 / denominator`
и последовательно складывает binary64-веса каждой identity. Native f64 не требуется;
используется длинное целочисленное деление и та же software binary64 addition,
что в `sum`. Проверены побитовые результаты против CPU, включая большие denominators,
повторные identities и границы пакетов. `rrf_dispatches()` показывает отправки.
Итоговый список сортируется GPU с прежними tie-breaks: source index для FTS,
identity string для residual rows. Identity dictionary и сборка Row выполняются на CPU.
Rank должен помещаться в u32 вместе с 61; лимиты групп/сортировки возвращают Error.
Ускорение не измерено; накопление группы последовательно просматривает пакет.

Regex predicates используют Thompson NFA из regex-automata: переходы по байтам,
alternation, repetitions, epsilon closure и поиск совпадения выполняются WGSL
compute-интерпретатором. Captures не нужны для boolean `is_match`; greediness
не меняет существование совпадения. Unicode-классы компилируются в байтовый NFA,
а look assertions (anchors, CRLF, ASCII/Unicode word boundaries) готовятся на CPU
тем же LookMatcher, что Rust regex. Empty matches разрешены только на UTF-8 границах;
Null всегда false. RegexBuilder проверяет прежнюю семантику flags/invalid patterns:
внешний `i` включает ignore-case, некорректный regex возвращает false.
`regex_dispatches()` показывает реальные NFA dispatch. Pure/mixed regex, `run_batch`,
ReadDb и GPU lazy cursors используют этот путь. Program, scratch и text ограничены
лимитами GPU; превышение возвращает Error без CPU matching fallback.
Каждый invocation последовательно симулирует NFA одной строки; scratch выделяется
порциями по лимитам. Скорость относительно Rust regex не измерена.

`hop` и `graph` в обычных/batch/ReadDb запросах теперь управляют BFS в compute:
frontier, seen nodes, reached nodes и seen edge identities хранятся на GPU.
Один invocation последовательно сканирует рёбра в исходном порядке на каждом уровне,
с прежними правилами cycles, dedup и предела 300 результатов. Для hop ограничение
проверяется после уровня, для graph — после каждого emitted edge, как на CPU.
CPU готовит dictionaries и resolves достигнутые ключи в Row. Рёбра и состояние
полного walk должны помещаться в storage buffers; превышение возвращает Error.
Это резидентный последовательный GPU walk, не параллельный BFS; ускорение не измерено.
Lazy hop depth=1 разделяет резидентный walk обычного hop: CPU не обновляет
frontier/seen после отправки. Итоговые ключи превращаются в индексы строк;
курсор остаётся lazy для выдачи Row/ProjectedRow и применяет skip/take при чтении.

`match` теперь выполняет DFS каждого start key на GPU: стек кадров и ancestor path
хранятся в storage buffer, cycles исключаются шейдером, LIFO-порядок сканирования
и повторные пути сохраняются. Глубина 1..3 соответствует compiler check.
CPU готовит presence table разрешимых узлов, позволяя GPU пропускать emission
неразрешимых узлов и продолжать их обход. Каждая expansion получает остаток
лимита 300; итоговые node/edge indices разрешаются в aliases и Row на CPU.
Последовательность hops и input rows оркестрирует CPU, без CPU DFS/path sets.
Stack/program/output сверх лимитов возвращают Error; native f64/features не нужны.
Это последовательный GPU DFS, ускорение относительно CPU не измерено.

Если `hop` разрешает соседей одновременно в `docs` и исходной коллекции,
курсор использует buffered result: его lazy index source адресует только одну
коллекцию. Сам обход остаётся compute-операцией; строки и их порядок совпадают
с обычным `run`, включая ReadDb.

Векторный поиск сортирует оценки cosine через тот же stable compute merge sort,
что и `sort`; равные оценки сохраняют порядок исходных строк. Этот путь общий
для `search vec` и векторной части hybrid, включая ReadDb. CPU готовит ключи
и собирает строки по возвращённым GPU индексам. Hardware-проверка отдельно
проверяет рост `sort_dispatches()` при выполнении поиска.

Для reflected layouts с обработкой неверного индекса используйте
`gpu.bind_group_layout(&kernel, index) -> Result<BindGroupLayout, Error>`.
Метод `kernel.bind_group_layout(index)` сохраняет native wgpu API и должен
вызываться с корректным индексом или внутри `gpu.checked(...)`.

`cargo test --features gpu --test shaders` проверяет все WGSL-файлы в
`src/shaders` без адаптера: синтаксис, Naga validation и baseline capabilities.
Workflow `.github/workflows/compute.yml` добавляет эту проверку, сборку native
API/примеров и сборку без GPU для Linux/macOS/Windows. Hardware-тесты запускаются
отдельно командой `cargo test --release --features gpu --test gpu -- --ignored`;
обычный CI не является доказательством исполнения на физическом GPU.

---

## Сетевой режим, шардирование и холодный уровень в Object Storage

### 1. Сетевой сервер и read-your-writes реплики (`src/server.rs`, CLI `serve` / `client`)

```rust
use lin::{ClientOpts, Consistency, Db, LinServer, NodeRole, ReplicaPoolClient, ServerConfig};

let db = Db::open_with("./data", lin::OpenOpts { cold: true, ..Default::default() })?;
let primary = LinServer::start(db, ServerConfig {
    bind_addr: "127.0.0.1:7443".into(),
    role: NodeRole::Primary,
    ..Default::default()
})?;

let pool = ReplicaPoolClient::connect(
    primary.local_addr().to_string(),
    &["127.0.0.1:7444".into()],
    ClientOpts { consistency: Consistency::Session, ..Default::default() },
)?;
pool.execute(r#"insert events { id: "e1", tenant: "acme", val: 42 }"#)?;
let batch = pool.query("events | summarize { n: count(), total: sum(val) } by [ tenant ]")?;
```

CLI:
```sh
lin --data ./primary --cold serve --listen 127.0.0.1:7443 --token secret
lin --data ./replica --follower --cold serve --listen 127.0.0.1:7444 --primary 127.0.0.1:7443 --token secret
lin client --connect 127.0.0.1:7443 --replica 127.0.0.1:7444 --consistency session --token secret 'events | take 10'
```

Per-token роли: помимо основного `--token` (всегда admin) `serve` принимает повторяемый флаг `--role-token ROLE=TOKEN`, где ROLE — `admin`, `read-only` или `replica` (`lin --data ./db serve --token adm1n --role-token read-only=viewer1 --role-token replica=follower1`). Read-only токены могут только читать (запросы и partial summarize; insert/DDL/insert_batch/pull_sync отклоняются как unauthorized), replica-токены дополнительно могут тянуть поток репликации `pull_sync`. Проверка идёт на каждом соединении через session-политику `CapabilityPolicy` (включая zero-parse fast path execute), а базовая политика из `LinServer::start_with_policy` пересекается с ролевой — действует самое строгое. Тот же токен в `--token` и `--role-token` (или дважды в `--role-token`) — ошибка запуска; в API это `ServerConfig::token_roles: Vec<(String, ServerRole)>`.

### 2. Горизонтальный шардинг (`src/cluster.rs`, CLI `shard`)

```rust
use std::collections::BTreeMap;
use lin::{ShardStrategy, ShardedCluster};

let keys = BTreeMap::from([("events".into(), "tenant".into())]);
let cluster = ShardedCluster::start_in_memory(3, keys, ShardStrategy::JumpConsistentHash)?;
let router = cluster.router();
router.execute(r#"col events { id: text, tenant: text, val: i64 }"#)?;
router.execute(r#"insert events { id: "e1", tenant: "acme", val: 10 }"#)?;
let (batch, stats) = router.query_with_stats("events | summarize { n: count(), total: sum(val) } by [ tenant ]")?;
assert_eq!(stats.shards_queried, 3);
```

CLI:
```sh
lin shard --shards 127.0.0.1:7441,127.0.0.1:7442,127.0.0.1:7443 --key events=tenant --strategy jump 'events | summarize { n: count() } by [ tenant ]'
```

### 3. Object Storage для холодного уровня (`src/disk/remote.rs`, CLI `remote`)

```rust
use std::sync::Arc;
use lin::{Db, FsObjectStore, OpenOpts, RemoteCacheConfig};

let store = Arc::new(FsObjectStore::open("./s3_mock")?);
let mut local = Db::open_with("./hot_cold", OpenOpts { cold: true, ..Default::default() })?;
// ... запись и checkpoint ...
let _sync = local.push_cold_to_object_store(store.as_ref(), "prod/cluster1", true)?;

let mut reader = Db::open_cold_from_object_store(
    "./cold_cache",
    store,
    "prod/cluster1",
    RemoteCacheConfig { lazy: true, max_local_bytes: 64 * 1024 * 1024 },
)?;
let h = reader.run_remote("events | tenant == \"acme\" | take 20")?;
reader.evict_cold_cache_to(1024 * 1024)?;
```

CLI:
```sh
lin --data ./hot_cold --cold remote push --store ./obj --prefix prod/cluster1 --prune
lin --data ./cold_cache remote run --store ./obj --prefix prod/cluster1 --lazy 'events | take 10'
lin --data ./cold_cache remote evict --store ./obj --prefix prod/cluster1 --max-cache-bytes 1048576
```

### 4. MCP, Code Mode и OpenCLI (`src/mcp/`, `integrations/opencli/`)

Lin включает встроенный стек **MCP (`2025-11-25` / `2025-06-18`)**, **Code Mode** и **OpenCLI (`1.0.0-alpha.16`)**:
- **MCP-сервер (`lin mcp`)**: транспорты `stdio` и loopback `Streamable HTTP` + SSE (`--http-port <port>`), 27 типизированных инструментов по доменам `query`, `dml`, `search`, `schema`, `inspect`, `ops`, ресурсы `lin://language`, `lin://catalog`, `lin://stats`, `lin://health`, шаблоны `lin://collections/{name}`.
- **Code Mode (`lin mcp --codemode` / `LIN_MCP_CODEMODE=1`)**: сжимает витрину инструментов до двух мета-инструментов (`lin_code_search` + `lin_code_execute`) с генерацией `.d.ts` SDK, сессионным LRU-хранилищем `SessionStash` и тремя режимами исполнения: изолированный `node:vm` async TypeScript/JavaScript (`lin.query(...)`, `tools.*`, `lin.stash`), in-process `linql` без субпроцессов и JSON-пайплайны `steps`.
- **OpenCLI (`lin opencli | tools | call | rpc | codemode`)**: детерминированный JSON-вывод, экспорт/проверка спецификации `integrations/opencli/opencli.json` и готовые адаптеры `@jackwener/opencli` в `integrations/opencli/clis/lin/`.

```sh
# Запуск MCP-сервера (полный каталог или 2-инструментный Code Mode)
lin --data .lin mcp --codemode
lin --data .lin mcp --codemode --http-port 8788

# Генерация и проверка OpenCLI 1.0.0-alpha.16 манифеста
lin opencli -o integrations/opencli/opencli.json
lin opencli --check integrations/opencli/opencli.json

# Поиск инструментов (.d.ts SDK), прямой вызов и Code Mode из CLI
lin tools search --dts
lin --data .lin call lin_query --set 'query=docs | { id, title } | take 5'
lin --data .lin rpc query scalar --query 'docs | count'
lin codemode -e 'const total = await lin.scalar("docs | count"); return { total };'
```
