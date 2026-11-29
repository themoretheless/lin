# Validated native insert API benchmark

Rows: 1000; process repetitions: 6; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| insert_native | lin | single_operation_latency | 617.750 | 338.885 | 886.562 | 1023.044 | 547.678 | 260.104 | 1.00× | validated |
| insert_native | sqlite | single_operation_latency | 1055.250 | 1042.875 | 1072.323 | 1085.688 | 29.448 | 16.667 | 1.71× | validated |
| insert_native | duckdb | single_operation_latency | 1330.521 | 1230.052 | 1414.822 | 1455.643 | 184.770 | 106.000 | 2.15× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "insert_native/lin", "rel_iqr": 0.925945}], "max_rel_iqr": 0.25, "within_budget": false}

Native contracts: {"duckdb": {"api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 600501.0, "prepare_ns": 1064125.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}, "lin": {"api": "Rust prepared run; default embedding and FTS", "durability": "native memory API comparison; no disk durability equivalence", "execution_path": "prepared run", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 523958.0, "prepare_ns": 416270.5, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "statement_rows_limit": 10000, "statements": 1, "storage": "Db::empty"}, "sqlite": {"api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit", "atomicity": "one transaction per sample", "durability": "native memory API comparison; no disk durability equivalence", "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded", "input_construct_ns": 133500.0, "prepare_ns": 8084.0, "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index", "setup_equalized": true, "storage": ":memory:"}}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
