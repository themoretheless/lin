# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | duckdb | batch_average | 99.811 | 97.039 | 100.115 | 104.710 | 3.076 | 2.771 | 6491.75× | validated |
| point_get | pandas | batch_average | 4.423 | 4.411 | 4.433 | 4.474 | 0.022 | 0.012 | 287.68× | validated |
| point_get | lin | batch_average | 0.015 | 0.015 | 0.015 | 0.015 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.086 | 1.085 | 1.090 | 1.097 | 0.005 | 0.004 | 70.66× | validated |
| filter_eq | duckdb | batch_average | 217.677 | 210.077 | 222.696 | 233.330 | 12.619 | 7.600 | 1711.19× | validated |
| filter_eq | pandas | batch_average | 272.343 | 264.608 | 279.159 | 279.430 | 14.551 | 7.098 | 2140.92× | validated |
| filter_eq | lin | batch_average | 0.127 | 0.127 | 0.127 | 0.140 | 0.000 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 68.267 | 68.266 | 68.309 | 69.028 | 0.043 | 0.042 | 536.65× | validated |
| text_substr | duckdb | batch_average | 199.955 | 179.681 | 203.170 | 208.785 | 23.490 | 9.064 | 17.84× | validated |
| text_substr | pandas | batch_average | 486.796 | 485.824 | 497.884 | 501.569 | 12.060 | 1.602 | 43.44× | validated |
| text_substr | lin | batch_average | 11.206 | 11.062 | 11.507 | 11.516 | 0.444 | 0.207 | 1.00× | validated |
| text_substr | sqlite | batch_average | 327.139 | 326.239 | 328.903 | 338.236 | 2.664 | 1.764 | 29.19× | validated |
| materialize | duckdb | batch_average | 1335.708 | 1304.861 | 1363.708 | 1382.522 | 58.847 | 30.847 | 59.80× | validated |
| materialize | pandas | batch_average | 1971.479 | 1965.312 | 2071.959 | 6528.738 | 106.646 | 100.479 | 88.27× | validated |
| materialize | lin | batch_average | 22.335 | 22.217 | 22.417 | 22.458 | 0.200 | 0.119 | 1.00× | validated |
| materialize | sqlite | batch_average | 1830.583 | 1811.646 | 1872.333 | 1910.473 | 60.688 | 20.459 | 81.96× | validated |
| join_inner | duckdb | single_operation_latency | 2890.500 | 2867.834 | 2973.208 | 6046.369 | 105.374 | 62.416 | 9.54× | validated |
| join_inner | pandas | single_operation_latency | 3985.750 | 3979.750 | 4000.167 | 4005.647 | 20.417 | 14.417 | 13.16× | validated |
| join_inner | lin | batch_average | 302.865 | 302.529 | 302.919 | 304.103 | 0.390 | 0.336 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4554.083 | 4502.709 | 4558.750 | 4631.630 | 56.041 | 51.374 | 15.04× | validated |
| join_filter | duckdb | batch_average | 1493.389 | 1445.611 | 1537.250 | 1554.530 | 91.639 | 47.778 | 9.86× | validated |
| join_filter | pandas | batch_average | 2301.792 | 2300.604 | 2308.958 | 2387.518 | 8.354 | 5.958 | 15.20× | validated |
| join_filter | lin | batch_average | 151.391 | 151.167 | 152.734 | 152.981 | 1.568 | 1.344 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2316.229 | 2312.688 | 2324.166 | 6991.266 | 11.479 | 7.937 | 15.30× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
