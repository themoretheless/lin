# Validated native insert API benchmark

Rows: 1000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| insert_native | lin | single_operation_latency | 628.583 | 484.437 | 772.729 | 911.109 | 288.292 | 288.292 | 1.00× | validated |
| insert_native | sqlite | single_operation_latency | 1055.542 | 1054.104 | 1056.979 | 1058.359 | 2.876 | 2.876 | 1.68× | validated |
| insert_native | duckdb | single_operation_latency | 1231.729 | 1157.510 | 1305.948 | 1377.198 | 148.438 | 148.438 | 1.96× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "insert_native/lin", "rel_iqr": 0.458638}], "max_rel_iqr": 0.25, "within_budget": false}

Native contracts: {"duckdb": {"api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 600166.0, "prepare_ns": 1140479.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}, "lin": {"api": "Rust prepared run; default embedding and FTS", "durability": "native memory API comparison; no disk durability equivalence", "execution_path": "prepared run", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 520208.0, "prepare_ns": 421104.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "statement_rows_limit": 10000, "statements": 1, "storage": "Db::empty"}, "sqlite": {"api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 122334.0, "prepare_ns": 6791.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
