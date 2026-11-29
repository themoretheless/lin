# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.015 | 0.015 | 0.015 | 0.015 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.078 | 1.035 | 1.103 | 1.111 | 0.068 | 0.034 | 72.49× | validated |
| point_get | duckdb | batch_average | 95.692 | 92.871 | 100.505 | 106.320 | 7.633 | 4.183 | 6434.83× | validated |
| point_get | pandas | batch_average | 4.398 | 4.341 | 4.536 | 4.627 | 0.195 | 0.071 | 295.72× | validated |
| filter_eq | lin | batch_average | 0.121 | 0.120 | 0.125 | 0.136 | 0.005 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 68.643 | 68.219 | 68.832 | 70.257 | 0.613 | 0.424 | 569.55× | validated |
| filter_eq | duckdb | batch_average | 208.002 | 193.408 | 208.375 | 212.600 | 14.967 | 4.774 | 1725.86× | validated |
| filter_eq | pandas | batch_average | 270.458 | 267.571 | 270.569 | 270.693 | 2.997 | 0.240 | 2244.08× | validated |
| text_substr | lin | batch_average | 11.512 | 11.428 | 11.613 | 11.641 | 0.185 | 0.101 | 1.00× | validated |
| text_substr | sqlite | batch_average | 328.667 | 324.750 | 329.033 | 334.391 | 4.283 | 3.917 | 28.55× | validated |
| text_substr | duckdb | batch_average | 196.359 | 193.833 | 198.766 | 213.604 | 4.933 | 2.525 | 17.06× | validated |
| text_substr | pandas | batch_average | 491.014 | 489.847 | 493.657 | 494.155 | 3.810 | 2.643 | 42.65× | validated |
| materialize | lin | batch_average | 22.676 | 22.544 | 22.739 | 22.792 | 0.195 | 0.117 | 1.00× | validated |
| materialize | sqlite | batch_average | 1792.562 | 1791.979 | 1821.396 | 1832.836 | 29.416 | 24.688 | 79.05× | validated |
| materialize | duckdb | batch_average | 1311.278 | 1310.194 | 1382.458 | 1384.925 | 72.264 | 9.806 | 57.83× | validated |
| materialize | pandas | batch_average | 1915.000 | 1886.062 | 1919.375 | 6690.655 | 33.312 | 28.938 | 84.45× | validated |
| join_inner | lin | batch_average | 302.113 | 298.407 | 302.319 | 302.580 | 3.912 | 0.478 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4585.708 | 4581.084 | 4646.291 | 7415.412 | 65.207 | 56.791 | 15.18× | validated |
| join_inner | duckdb | single_operation_latency | 2740.417 | 2653.334 | 2793.250 | 2808.610 | 139.916 | 68.833 | 9.07× | validated |
| join_inner | pandas | single_operation_latency | 4020.084 | 3926.334 | 4066.375 | 4159.615 | 140.041 | 93.750 | 13.31× | validated |
| join_filter | lin | batch_average | 154.020 | 153.635 | 154.276 | 156.634 | 0.641 | 0.384 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2303.688 | 2283.021 | 2309.416 | 2350.097 | 26.395 | 20.666 | 14.96× | validated |
| join_filter | duckdb | batch_average | 1586.250 | 1546.208 | 1588.014 | 1612.841 | 41.806 | 27.625 | 10.30× | validated |
| join_filter | pandas | batch_average | 2313.209 | 2273.875 | 2362.917 | 2538.636 | 89.042 | 49.709 | 15.02× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
