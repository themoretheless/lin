# Validated native insert API benchmark

Rows: 1000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| insert_native | lin | single_operation_latency | 2374.541 | 1398.208 | 3350.875 | 4288.155 | 1952.667 | 1952.667 | 1.00× | validated |
| insert_native | sqlite | single_operation_latency | 1086.188 | 1079.594 | 1092.781 | 1099.111 | 13.188 | 13.188 | 0.46× | validated |
| insert_native | duckdb | single_operation_latency | 1349.979 | 1332.739 | 1367.218 | 1383.768 | 34.479 | 34.479 | 0.57× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "insert_native/lin", "rel_iqr": 0.822334}], "max_rel_iqr": 0.25, "within_budget": false}

Native contracts: {"duckdb": {"api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 632916.0, "prepare_ns": 1050229.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}, "lin": {"api": "Rust prepared run; default embedding and FTS", "durability": "native memory API comparison; no disk durability equivalence", "execution_path": "prepared run", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 505250.0, "prepare_ns": 929708.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "statement_rows_limit": 10000, "statements": 1, "storage": "Db::empty"}, "sqlite": {"api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 120791.0, "prepare_ns": 7000.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
