# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.016 | 0.015 | 0.016 | 0.016 | 0.000 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.109 | 1.088 | 1.109 | 1.116 | 0.022 | 0.007 | 71.31× | validated |
| point_get | duckdb | batch_average | 96.723 | 95.598 | 98.810 | 103.822 | 3.212 | 2.087 | 6216.75× | validated |
| point_get | pandas | batch_average | 4.443 | 4.437 | 4.504 | 4.674 | 0.067 | 0.061 | 285.59× | validated |
| filter_eq | lin | batch_average | 0.130 | 0.124 | 0.144 | 0.147 | 0.020 | 0.008 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 70.182 | 70.136 | 70.723 | 71.720 | 0.587 | 0.540 | 538.02× | validated |
| filter_eq | duckdb | batch_average | 202.784 | 202.205 | 205.154 | 216.424 | 2.949 | 2.370 | 1554.55× | validated |
| filter_eq | pandas | batch_average | 266.184 | 255.718 | 271.426 | 276.450 | 15.708 | 10.466 | 2040.57× | validated |
| text_substr | lin | batch_average | 11.579 | 11.507 | 11.691 | 11.696 | 0.184 | 0.112 | 1.00× | validated |
| text_substr | sqlite | batch_average | 335.856 | 331.211 | 343.111 | 345.852 | 11.900 | 6.611 | 29.01× | validated |
| text_substr | duckdb | batch_average | 200.102 | 195.375 | 212.875 | 232.319 | 17.500 | 9.846 | 17.28× | validated |
| text_substr | pandas | batch_average | 506.783 | 466.517 | 514.975 | 528.031 | 48.458 | 21.792 | 43.77× | validated |
| materialize | lin | batch_average | 24.441 | 24.392 | 24.674 | 24.697 | 0.282 | 0.233 | 1.00× | validated |
| materialize | sqlite | batch_average | 1875.458 | 1875.083 | 1892.417 | 3226.197 | 17.333 | 16.958 | 76.73× | validated |
| materialize | duckdb | single_operation_latency | 1324.583 | 1282.375 | 1410.833 | 1425.273 | 128.458 | 54.041 | 54.20× | validated |
| materialize | pandas | batch_average | 1920.583 | 1896.479 | 1961.667 | 2014.147 | 65.188 | 41.083 | 78.58× | validated |
| join_inner | lin | batch_average | 302.155 | 301.845 | 307.018 | 308.801 | 5.173 | 4.863 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4565.292 | 4415.209 | 4603.000 | 4634.720 | 187.791 | 70.750 | 15.11× | validated |
| join_inner | duckdb | single_operation_latency | 2778.334 | 2757.917 | 2802.166 | 2828.047 | 44.249 | 23.832 | 9.20× | validated |
| join_inner | pandas | single_operation_latency | 4079.541 | 4044.666 | 4250.000 | 4378.840 | 205.334 | 131.041 | 13.50× | validated |
| join_filter | lin | batch_average | 155.573 | 155.510 | 161.288 | 180.585 | 5.777 | 1.655 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2312.083 | 2268.646 | 2314.938 | 2337.798 | 46.291 | 26.667 | 14.86× | validated |
| join_filter | duckdb | batch_average | 1570.847 | 1547.708 | 1604.514 | 1742.487 | 56.806 | 29.152 | 10.10× | validated |
| join_filter | pandas | batch_average | 2276.146 | 2261.625 | 2307.396 | 2511.116 | 45.771 | 31.250 | 14.63× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
