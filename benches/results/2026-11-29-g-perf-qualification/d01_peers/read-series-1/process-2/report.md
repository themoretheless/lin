# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | sqlite | batch_average | 1.040 | 1.030 | 1.052 | 1.060 | 0.022 | 0.011 | 64.10× | validated |
| point_get | duckdb | batch_average | 96.582 | 92.527 | 99.099 | 104.138 | 6.573 | 4.056 | 5951.15× | validated |
| point_get | pandas | batch_average | 4.545 | 4.390 | 4.547 | 4.622 | 0.157 | 0.081 | 280.04× | validated |
| point_get | lin | batch_average | 0.016 | 0.015 | 0.016 | 0.016 | 0.001 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.390 | 68.362 | 70.742 | 326.199 | 2.380 | 1.353 | 547.29× | validated |
| filter_eq | duckdb | batch_average | 210.934 | 204.899 | 212.167 | 213.755 | 7.267 | 2.887 | 1663.68× | validated |
| filter_eq | pandas | batch_average | 267.204 | 265.125 | 268.993 | 279.995 | 3.868 | 2.079 | 2107.49× | validated |
| filter_eq | lin | batch_average | 0.127 | 0.125 | 0.130 | 0.134 | 0.005 | 0.002 | 1.00× | validated |
| text_substr | sqlite | batch_average | 343.425 | 334.897 | 344.761 | 346.068 | 9.864 | 2.697 | 30.34× | validated |
| text_substr | duckdb | batch_average | 188.720 | 188.323 | 195.406 | 196.606 | 7.083 | 1.075 | 16.67× | validated |
| text_substr | pandas | batch_average | 504.797 | 503.677 | 512.057 | 521.212 | 8.380 | 7.260 | 44.60× | validated |
| text_substr | lin | batch_average | 11.319 | 11.263 | 11.584 | 11.883 | 0.321 | 0.252 | 1.00× | validated |
| materialize | sqlite | single_operation_latency | 1818.042 | 1806.125 | 1852.834 | 3644.993 | 46.709 | 34.792 | 81.60× | validated |
| materialize | duckdb | batch_average | 1395.139 | 1389.806 | 1399.833 | 1432.660 | 10.028 | 5.333 | 62.62× | validated |
| materialize | pandas | batch_average | 1937.542 | 1925.229 | 2005.667 | 6129.387 | 80.438 | 68.126 | 86.96× | validated |
| materialize | lin | batch_average | 22.281 | 22.190 | 22.366 | 22.691 | 0.176 | 0.091 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4522.125 | 4490.625 | 4539.333 | 4618.374 | 48.708 | 31.500 | 15.04× | validated |
| join_inner | duckdb | single_operation_latency | 2836.167 | 2694.459 | 2888.542 | 5708.302 | 194.083 | 141.708 | 9.43× | validated |
| join_inner | pandas | single_operation_latency | 4032.750 | 3987.459 | 4070.542 | 4072.861 | 83.083 | 40.208 | 13.41× | validated |
| join_inner | lin | batch_average | 300.648 | 296.349 | 300.711 | 303.306 | 4.362 | 2.766 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2304.375 | 2286.666 | 2370.959 | 3589.499 | 84.292 | 50.562 | 15.07× | validated |
| join_filter | duckdb | batch_average | 1534.486 | 1487.236 | 1535.250 | 1594.677 | 48.014 | 47.250 | 10.04× | validated |
| join_filter | pandas | batch_average | 2281.938 | 2261.771 | 2437.896 | 2473.236 | 176.125 | 92.292 | 14.93× | validated |
| join_filter | lin | batch_average | 152.878 | 151.751 | 153.509 | 154.577 | 1.758 | 1.126 | 1.00× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
