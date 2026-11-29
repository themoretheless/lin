# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | sqlite | batch_average | 1.014 | 0.999 | 1.054 | 1.059 | 0.056 | 0.030 | 64.74× | validated |
| point_get | duckdb | batch_average | 96.388 | 94.065 | 100.056 | 110.586 | 5.990 | 3.571 | 6155.68× | validated |
| point_get | pandas | batch_average | 4.495 | 4.355 | 4.577 | 4.609 | 0.221 | 0.115 | 287.07× | validated |
| point_get | lin | batch_average | 0.016 | 0.016 | 0.016 | 0.017 | 0.000 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.580 | 68.977 | 70.019 | 70.617 | 1.041 | 0.602 | 552.64× | validated |
| filter_eq | duckdb | batch_average | 214.744 | 211.023 | 216.106 | 217.330 | 5.083 | 2.638 | 1705.61× | validated |
| filter_eq | pandas | batch_average | 269.081 | 261.093 | 275.632 | 286.943 | 14.539 | 7.988 | 2137.19× | validated |
| filter_eq | lin | batch_average | 0.126 | 0.126 | 0.135 | 0.152 | 0.010 | 0.002 | 1.00× | validated |
| text_substr | sqlite | batch_average | 334.394 | 330.739 | 335.267 | 340.888 | 4.528 | 3.655 | 29.16× | validated |
| text_substr | duckdb | batch_average | 190.034 | 182.564 | 190.446 | 205.387 | 7.883 | 7.470 | 16.57× | validated |
| text_substr | pandas | batch_average | 477.324 | 473.296 | 484.509 | 494.865 | 11.213 | 7.185 | 41.63× | validated |
| text_substr | lin | batch_average | 11.466 | 11.387 | 11.907 | 11.908 | 0.520 | 0.081 | 1.00× | validated |
| materialize | sqlite | batch_average | 1787.250 | 1777.833 | 1805.417 | 1814.497 | 27.584 | 18.166 | 78.15× | validated |
| materialize | duckdb | batch_average | 1292.375 | 1267.361 | 1400.903 | 1410.170 | 133.542 | 31.083 | 56.51× | validated |
| materialize | pandas | batch_average | 1960.750 | 1933.229 | 1990.479 | 2064.760 | 57.250 | 29.730 | 85.74× | validated |
| materialize | lin | batch_average | 22.868 | 22.685 | 23.161 | 23.419 | 0.475 | 0.292 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4504.750 | 4447.708 | 4557.458 | 4568.378 | 109.750 | 57.042 | 14.73× | validated |
| join_inner | duckdb | single_operation_latency | 2799.542 | 2744.417 | 2839.667 | 5939.867 | 95.250 | 55.125 | 9.15× | validated |
| join_inner | pandas | single_operation_latency | 3951.625 | 3949.458 | 4037.375 | 4213.455 | 87.917 | 58.167 | 12.92× | validated |
| join_inner | lin | batch_average | 305.904 | 304.191 | 308.500 | 309.434 | 4.309 | 2.596 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2293.875 | 2289.541 | 2315.729 | 3781.909 | 26.188 | 6.250 | 15.18× | validated |
| join_filter | duckdb | batch_average | 1655.917 | 1603.222 | 1680.167 | 1703.820 | 76.945 | 48.889 | 10.96× | validated |
| join_filter | pandas | batch_average | 2464.917 | 2413.583 | 2465.479 | 2520.959 | 51.896 | 51.334 | 16.31× | validated |
| join_filter | lin | batch_average | 151.153 | 150.597 | 153.362 | 155.745 | 2.765 | 1.251 | 1.00× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
