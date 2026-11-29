# Validated read API benchmark

Rows: 10000; process repetitions: 6; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.016 | 0.015 | 0.016 | 0.017 | 0.001 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.034 | 1.011 | 1.060 | 1.115 | 0.049 | 0.023 | 66.34× | validated |
| point_get | duckdb | batch_average | 95.510 | 91.908 | 97.849 | 109.930 | 5.941 | 3.128 | 6130.62× | validated |
| point_get | pandas | batch_average | 4.445 | 4.405 | 4.546 | 10.917 | 0.142 | 0.065 | 285.35× | validated |
| filter_eq | lin | batch_average | 0.127 | 0.124 | 0.134 | 0.147 | 0.009 | 0.003 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.576 | 69.406 | 70.588 | 293.029 | 1.182 | 0.410 | 546.68× | validated |
| filter_eq | duckdb | batch_average | 213.797 | 202.874 | 232.866 | 280.585 | 29.992 | 9.707 | 1679.86× | validated |
| filter_eq | pandas | batch_average | 271.642 | 263.676 | 278.857 | 291.329 | 15.182 | 8.363 | 2134.36× | validated |
| text_substr | lin | batch_average | 11.426 | 11.177 | 11.582 | 12.286 | 0.406 | 0.229 | 1.00× | validated |
| text_substr | sqlite | batch_average | 338.145 | 329.613 | 343.347 | 349.133 | 13.733 | 7.774 | 29.59× | validated |
| text_substr | duckdb | batch_average | 197.034 | 188.754 | 203.479 | 235.892 | 14.726 | 7.510 | 17.24× | validated |
| text_substr | pandas | batch_average | 494.201 | 482.207 | 506.287 | 526.550 | 24.079 | 12.892 | 43.25× | validated |
| materialize | lin | batch_average | 22.644 | 22.369 | 23.087 | 24.691 | 0.718 | 0.419 | 1.00× | validated |
| materialize | sqlite | batch_average | 1859.417 | 1841.203 | 1891.823 | 3592.676 | 50.620 | 28.886 | 82.11× | validated |
| materialize | duckdb | batch_average | 1392.736 | 1341.559 | 1428.038 | 1512.403 | 86.479 | 43.826 | 61.51× | validated |
| materialize | pandas | batch_average | 1928.188 | 1880.109 | 2005.328 | 6278.999 | 125.219 | 57.979 | 85.15× | validated |
| join_inner | lin | batch_average | 301.198 | 299.076 | 302.954 | 310.502 | 3.879 | 2.112 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4506.000 | 4424.031 | 4562.583 | 15111.896 | 138.552 | 66.000 | 14.96× | validated |
| join_inner | duckdb | single_operation_latency | 2809.313 | 2692.552 | 2925.750 | 6401.136 | 233.197 | 110.062 | 9.33× | validated |
| join_inner | pandas | single_operation_latency | 3972.875 | 3923.469 | 4065.657 | 4345.288 | 142.187 | 72.709 | 13.19× | validated |
| join_filter | lin | batch_average | 152.996 | 151.857 | 153.864 | 175.560 | 2.007 | 1.010 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2293.823 | 2263.714 | 2318.432 | 6224.419 | 54.719 | 28.166 | 14.99× | validated |
| join_filter | duckdb | batch_average | 1586.788 | 1542.235 | 1654.250 | 5135.854 | 112.015 | 44.500 | 10.37× | validated |
| join_filter | pandas | batch_average | 2313.646 | 2277.594 | 2431.516 | 8714.109 | 153.922 | 77.917 | 15.12× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
