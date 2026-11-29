# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.015 | 0.015 | 0.015 | 0.016 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.027 | 1.007 | 1.029 | 1.052 | 0.021 | 0.019 | 66.98× | validated |
| point_get | duckdb | batch_average | 94.620 | 92.282 | 97.753 | 110.606 | 5.471 | 3.133 | 6172.51× | validated |
| point_get | pandas | batch_average | 4.426 | 4.413 | 4.485 | 4.636 | 0.072 | 0.060 | 288.70× | validated |
| filter_eq | lin | batch_average | 0.125 | 0.124 | 0.128 | 0.132 | 0.004 | 0.001 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.454 | 69.290 | 69.925 | 70.099 | 0.635 | 0.345 | 556.54× | validated |
| filter_eq | duckdb | batch_average | 203.248 | 202.799 | 205.069 | 206.738 | 2.270 | 1.821 | 1628.65× | validated |
| filter_eq | pandas | batch_average | 266.270 | 261.365 | 267.833 | 280.518 | 6.468 | 4.904 | 2133.64× | validated |
| text_substr | lin | batch_average | 11.535 | 11.439 | 12.185 | 12.321 | 0.745 | 0.182 | 1.00× | validated |
| text_substr | sqlite | batch_average | 341.208 | 331.842 | 344.923 | 345.277 | 13.080 | 4.083 | 29.58× | validated |
| text_substr | duckdb | batch_average | 195.919 | 186.176 | 201.348 | 219.004 | 15.172 | 9.743 | 16.98× | validated |
| text_substr | pandas | batch_average | 491.312 | 491.300 | 500.621 | 514.725 | 9.321 | 5.483 | 42.59× | validated |
| materialize | lin | batch_average | 23.029 | 22.873 | 23.236 | 23.621 | 0.363 | 0.207 | 1.00× | validated |
| materialize | sqlite | batch_average | 1843.375 | 1840.729 | 1878.562 | 1898.702 | 37.834 | 5.229 | 80.05× | validated |
| materialize | duckdb | batch_average | 1390.333 | 1340.875 | 1428.319 | 1457.679 | 87.444 | 49.458 | 60.37× | validated |
| materialize | pandas | batch_average | 1889.250 | 1867.125 | 1901.125 | 1920.705 | 34.000 | 22.125 | 82.04× | validated |
| join_inner | lin | batch_average | 302.021 | 301.656 | 302.888 | 304.068 | 1.232 | 0.867 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4468.542 | 4447.958 | 4535.500 | 7214.500 | 87.542 | 58.209 | 14.80× | validated |
| join_inner | duckdb | single_operation_latency | 2782.459 | 2774.292 | 2816.375 | 2930.575 | 42.083 | 33.916 | 9.21× | validated |
| join_inner | pandas | single_operation_latency | 3855.000 | 3825.375 | 3982.917 | 3990.117 | 157.542 | 95.542 | 12.76× | validated |
| join_filter | lin | batch_average | 153.229 | 152.936 | 153.915 | 154.565 | 0.979 | 0.686 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2277.271 | 2262.000 | 2309.188 | 2332.688 | 47.188 | 25.666 | 14.86× | validated |
| join_filter | duckdb | batch_average | 1546.833 | 1543.854 | 1577.417 | 1622.377 | 33.562 | 30.584 | 10.09× | validated |
| join_filter | pandas | single_operation_latency | 2361.625 | 2298.125 | 2412.375 | 2664.095 | 114.250 | 63.500 | 15.41× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
