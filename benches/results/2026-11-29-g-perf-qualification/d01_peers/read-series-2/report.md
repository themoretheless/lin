# Validated read API benchmark

Rows: 10000; process repetitions: 6; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.015 | 0.015 | 0.016 | 0.017 | 0.001 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.070 | 1.032 | 1.080 | 1.109 | 0.048 | 0.026 | 69.37× | validated |
| point_get | duckdb | batch_average | 97.494 | 94.536 | 101.435 | 111.617 | 6.899 | 3.630 | 6319.68× | validated |
| point_get | pandas | batch_average | 4.496 | 4.424 | 4.602 | 14.329 | 0.178 | 0.083 | 291.43× | validated |
| filter_eq | lin | batch_average | 0.127 | 0.125 | 0.138 | 0.155 | 0.013 | 0.003 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.315 | 68.277 | 70.086 | 71.440 | 1.809 | 0.938 | 547.29× | validated |
| filter_eq | duckdb | batch_average | 207.259 | 200.605 | 215.766 | 231.749 | 15.160 | 9.165 | 1636.44× | validated |
| filter_eq | pandas | batch_average | 270.331 | 264.431 | 279.371 | 941.168 | 14.939 | 7.010 | 2134.44× | validated |
| text_substr | lin | batch_average | 11.427 | 11.228 | 11.566 | 12.242 | 0.338 | 0.183 | 1.00× | validated |
| text_substr | sqlite | batch_average | 329.635 | 326.464 | 336.821 | 351.883 | 10.357 | 5.032 | 28.85× | validated |
| text_substr | duckdb | batch_average | 198.157 | 188.378 | 208.152 | 877.382 | 19.774 | 9.746 | 17.34× | validated |
| text_substr | pandas | batch_average | 494.069 | 486.067 | 501.799 | 544.538 | 15.732 | 8.000 | 43.24× | validated |
| materialize | lin | batch_average | 22.717 | 22.421 | 22.794 | 23.375 | 0.373 | 0.208 | 1.00× | validated |
| materialize | sqlite | batch_average | 1842.333 | 1810.505 | 1870.287 | 7846.731 | 59.781 | 29.365 | 81.10× | validated |
| materialize | duckdb | batch_average | 1352.507 | 1309.455 | 1396.351 | 4247.666 | 86.896 | 43.542 | 59.54× | validated |
| materialize | pandas | batch_average | 1942.864 | 1896.614 | 2077.552 | 6838.702 | 180.938 | 95.041 | 85.53× | validated |
| join_inner | lin | batch_average | 302.489 | 299.533 | 304.181 | 309.191 | 4.649 | 2.333 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4504.000 | 4459.479 | 4558.719 | 6694.287 | 99.240 | 53.520 | 14.89× | validated |
| join_inner | duckdb | single_operation_latency | 2796.479 | 2745.490 | 2960.906 | 9126.690 | 215.416 | 86.312 | 9.24× | validated |
| join_inner | pandas | single_operation_latency | 4002.917 | 3950.000 | 4140.677 | 10402.205 | 190.678 | 100.667 | 13.23× | validated |
| join_filter | lin | batch_average | 152.656 | 151.156 | 153.950 | 156.529 | 2.793 | 1.358 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2303.344 | 2284.151 | 2322.495 | 6216.338 | 38.343 | 20.573 | 15.09× | validated |
| join_filter | duckdb | batch_average | 1620.323 | 1533.552 | 1643.901 | 1699.908 | 110.349 | 57.212 | 10.61× | validated |
| join_filter | pandas | batch_average | 2371.188 | 2310.021 | 2451.229 | 2539.379 | 141.209 | 68.917 | 15.53× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
