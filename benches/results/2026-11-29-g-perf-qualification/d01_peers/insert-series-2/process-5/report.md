# Validated native insert API benchmark

Rows: 1000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| insert_native | sqlite | single_operation_latency | 11131.896 | 6111.927 | 16151.864 | 20971.034 | 10039.938 | 10039.938 | 17.69× | validated |
| insert_native | duckdb | single_operation_latency | 1238.854 | 1175.281 | 1302.427 | 1363.457 | 127.146 | 127.146 | 1.97× | validated |
| insert_native | lin | single_operation_latency | 629.417 | 483.709 | 775.125 | 915.006 | 291.417 | 291.417 | 1.00× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "insert_native/sqlite", "rel_iqr": 0.901907}, {"budget": 0.25, "case": "insert_native/lin", "rel_iqr": 0.462995}], "max_rel_iqr": 0.25, "within_budget": false}

Native contracts: {"duckdb": {"api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 596417.0, "prepare_ns": 1001062.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}, "lin": {"api": "Rust prepared run; default embedding and FTS", "durability": "native memory API comparison; no disk durability equivalence", "execution_path": "prepared run", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 523042.0, "prepare_ns": 428458.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "statement_rows_limit": 10000, "statements": 1, "storage": "Db::empty"}, "sqlite": {"api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 149167.0, "prepare_ns": 7667.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
