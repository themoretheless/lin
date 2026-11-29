# Validated native insert API benchmark

Rows: 1000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| insert_native | lin | single_operation_latency | 624.917 | 480.709 | 769.125 | 907.566 | 288.417 | 288.417 | 1.00× | validated |
| insert_native | sqlite | single_operation_latency | 1086.896 | 1049.240 | 1124.552 | 1160.702 | 75.312 | 75.312 | 1.74× | validated |
| insert_native | duckdb | single_operation_latency | 1354.292 | 1325.354 | 1383.229 | 1411.009 | 57.874 | 57.874 | 2.17× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "insert_native/lin", "rel_iqr": 0.461528}], "max_rel_iqr": 0.25, "within_budget": false}

Native contracts: {"duckdb": {"api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 639083.0, "prepare_ns": 1043416.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}, "lin": {"api": "Rust prepared run; default embedding and FTS", "durability": "native memory API comparison; no disk durability equivalence", "execution_path": "prepared run", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 583042.0, "prepare_ns": 413229.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "statement_rows_limit": 10000, "statements": 1, "storage": "Db::empty"}, "sqlite": {"api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 117834.0, "prepare_ns": 8375.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
