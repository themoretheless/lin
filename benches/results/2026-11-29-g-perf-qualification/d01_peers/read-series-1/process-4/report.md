# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | pandas | batch_average | 4.448 | 4.445 | 4.586 | 13.075 | 0.141 | 0.074 | 285.10× | validated |
| point_get | lin | batch_average | 0.016 | 0.016 | 0.016 | 0.016 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.020 | 1.019 | 1.022 | 1.029 | 0.003 | 0.002 | 65.38× | validated |
| point_get | duckdb | batch_average | 94.724 | 91.108 | 101.678 | 106.753 | 10.569 | 4.300 | 6072.05× | validated |
| filter_eq | pandas | batch_average | 276.081 | 267.698 | 277.312 | 291.432 | 9.615 | 8.383 | 2126.29× | validated |
| filter_eq | lin | batch_average | 0.130 | 0.127 | 0.130 | 0.140 | 0.003 | 0.003 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.490 | 69.363 | 69.887 | 71.208 | 0.524 | 0.398 | 535.19× | validated |
| filter_eq | duckdb | batch_average | 216.659 | 200.716 | 225.489 | 234.932 | 24.773 | 15.943 | 1668.64× | validated |
| text_substr | pandas | batch_average | 494.310 | 487.954 | 496.398 | 502.318 | 8.444 | 6.357 | 44.29× | validated |
| text_substr | lin | batch_average | 11.160 | 11.012 | 11.176 | 11.291 | 0.164 | 0.136 | 1.00× | validated |
| text_substr | sqlite | batch_average | 327.564 | 325.275 | 336.106 | 340.570 | 10.831 | 5.311 | 29.35× | validated |
| text_substr | duckdb | batch_average | 198.150 | 189.787 | 202.068 | 202.669 | 12.281 | 4.545 | 17.76× | validated |
| materialize | pandas | batch_average | 1935.792 | 1899.104 | 1965.625 | 5819.585 | 66.521 | 36.688 | 85.86× | validated |
| materialize | lin | batch_average | 22.546 | 22.518 | 22.839 | 23.096 | 0.321 | 0.293 | 1.00× | validated |
| materialize | sqlite | batch_average | 1909.812 | 1881.625 | 1918.292 | 1920.872 | 36.667 | 11.166 | 84.71× | validated |
| materialize | duckdb | batch_average | 1410.736 | 1357.180 | 1439.097 | 1452.924 | 81.917 | 42.764 | 62.57× | validated |
| join_inner | pandas | single_operation_latency | 3919.334 | 3884.125 | 3956.167 | 4126.366 | 72.042 | 36.833 | 12.99× | validated |
| join_inner | lin | batch_average | 301.706 | 299.323 | 301.784 | 305.721 | 2.461 | 2.383 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4489.875 | 4386.709 | 4507.333 | 4552.933 | 120.624 | 64.958 | 14.88× | validated |
| join_inner | duckdb | single_operation_latency | 2673.083 | 2668.084 | 2749.875 | 3010.755 | 81.791 | 10.375 | 8.86× | validated |
| join_filter | pandas | batch_average | 2300.604 | 2299.146 | 2306.479 | 2391.739 | 7.333 | 5.875 | 15.13× | validated |
| join_filter | lin | batch_average | 152.066 | 151.788 | 152.297 | 152.548 | 0.509 | 0.278 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2307.250 | 2289.312 | 2317.292 | 2318.752 | 27.980 | 11.562 | 15.17× | validated |
| join_filter | duckdb | batch_average | 1602.729 | 1581.979 | 1676.062 | 6271.142 | 94.084 | 71.083 | 10.54× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
