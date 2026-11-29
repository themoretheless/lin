# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | pandas | batch_average | 11.252 | 4.678 | 13.394 | 14.659 | 8.716 | 3.459 | 734.23× | validated |
| point_get | lin | batch_average | 0.015 | 0.015 | 0.015 | 0.016 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.026 | 1.023 | 1.033 | 1.048 | 0.010 | 0.007 | 66.94× | validated |
| point_get | duckdb | batch_average | 100.620 | 95.649 | 101.325 | 102.877 | 5.675 | 2.322 | 6565.76× | validated |
| filter_eq | pandas | batch_average | 270.203 | 270.130 | 277.667 | 291.664 | 7.537 | 7.463 | 2102.00× | validated |
| filter_eq | lin | batch_average | 0.129 | 0.125 | 0.140 | 0.156 | 0.015 | 0.008 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.223 | 67.703 | 71.041 | 71.510 | 3.338 | 1.818 | 538.51× | validated |
| filter_eq | duckdb | batch_average | 201.805 | 191.588 | 202.322 | 205.560 | 10.735 | 3.890 | 1569.91× | validated |
| text_substr | pandas | batch_average | 534.019 | 524.972 | 542.875 | 545.124 | 17.903 | 9.046 | 46.89× | validated |
| text_substr | lin | batch_average | 11.389 | 11.214 | 11.403 | 11.448 | 0.189 | 0.061 | 1.00× | validated |
| text_substr | sqlite | batch_average | 337.339 | 330.872 | 338.369 | 338.789 | 7.497 | 1.467 | 29.62× | validated |
| text_substr | duckdb | batch_average | 200.641 | 200.018 | 206.417 | 207.173 | 6.399 | 5.775 | 17.62× | validated |
| materialize | pandas | batch_average | 1924.979 | 1859.604 | 1963.708 | 2074.789 | 104.104 | 65.375 | 84.59× | validated |
| materialize | lin | batch_average | 22.757 | 22.554 | 22.803 | 22.887 | 0.249 | 0.133 | 1.00× | validated |
| materialize | sqlite | batch_average | 1857.979 | 1836.958 | 1874.104 | 1893.744 | 37.146 | 21.020 | 81.64× | validated |
| materialize | duckdb | batch_average | 1400.500 | 1357.014 | 1413.417 | 4744.630 | 56.403 | 43.486 | 61.54× | validated |
| join_inner | pandas | single_operation_latency | 4236.791 | 4099.292 | 4246.417 | 12546.977 | 147.125 | 137.499 | 14.13× | validated |
| join_inner | lin | batch_average | 299.740 | 299.464 | 302.221 | 304.451 | 2.758 | 1.284 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4485.125 | 4483.333 | 4503.792 | 4556.592 | 20.459 | 18.667 | 14.96× | validated |
| join_inner | duckdb | single_operation_latency | 2721.500 | 2721.084 | 2805.208 | 2817.488 | 84.124 | 34.417 | 9.08× | validated |
| join_filter | pandas | batch_average | 2342.542 | 2325.854 | 2419.812 | 2507.492 | 93.959 | 38.042 | 15.34× | validated |
| join_filter | lin | batch_average | 152.661 | 151.579 | 153.399 | 153.848 | 1.820 | 1.082 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2307.583 | 2289.146 | 2343.208 | 2400.409 | 54.062 | 29.937 | 15.12× | validated |
| join_filter | duckdb | batch_average | 1620.062 | 1595.979 | 1622.917 | 1635.937 | 26.937 | 16.417 | 10.61× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "point_get/pandas", "rel_iqr": 0.774627}], "max_rel_iqr": 0.25, "within_budget": false}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
