# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | sqlite | batch_average | 1.072 | 1.071 | 1.074 | 1.086 | 0.004 | 0.002 | 69.26× | validated |
| point_get | duckdb | batch_average | 97.939 | 97.268 | 101.980 | 102.369 | 4.713 | 4.042 | 6327.12× | validated |
| point_get | pandas | batch_average | 4.508 | 4.442 | 4.571 | 4.623 | 0.129 | 0.066 | 291.23× | validated |
| point_get | lin | batch_average | 0.015 | 0.015 | 0.015 | 0.016 | 0.000 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.408 | 69.244 | 69.852 | 70.785 | 0.608 | 0.444 | 546.02× | validated |
| filter_eq | duckdb | batch_average | 204.535 | 196.414 | 205.377 | 225.937 | 8.963 | 8.121 | 1609.03× | validated |
| filter_eq | pandas | batch_average | 264.373 | 264.343 | 273.037 | 273.783 | 8.694 | 0.726 | 2079.76× | validated |
| filter_eq | lin | batch_average | 0.127 | 0.127 | 0.138 | 0.145 | 0.011 | 0.001 | 1.00× | validated |
| text_substr | sqlite | batch_average | 329.232 | 317.568 | 334.765 | 354.099 | 17.196 | 11.664 | 29.21× | validated |
| text_substr | duckdb | batch_average | 191.226 | 183.402 | 202.917 | 208.246 | 19.514 | 7.886 | 16.97× | validated |
| text_substr | pandas | batch_average | 497.125 | 490.940 | 499.838 | 514.082 | 8.898 | 6.185 | 44.11× | validated |
| text_substr | lin | batch_average | 11.270 | 11.080 | 11.337 | 11.572 | 0.257 | 0.190 | 1.00× | validated |
| materialize | sqlite | batch_average | 1854.083 | 1844.562 | 1892.458 | 9935.618 | 47.896 | 20.792 | 82.16× | validated |
| materialize | duckdb | batch_average | 1370.958 | 1367.597 | 1377.736 | 2638.603 | 10.139 | 6.778 | 60.75× | validated |
| materialize | pandas | batch_average | 1906.708 | 1893.250 | 1957.312 | 1964.773 | 64.062 | 36.583 | 84.49× | validated |
| materialize | lin | batch_average | 22.566 | 22.498 | 22.569 | 22.630 | 0.071 | 0.067 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4503.250 | 4474.042 | 4505.459 | 4556.498 | 31.417 | 29.208 | 15.01× | validated |
| join_inner | duckdb | single_operation_latency | 2793.416 | 2789.125 | 2894.125 | 2922.805 | 105.000 | 44.708 | 9.31× | validated |
| join_inner | pandas | single_operation_latency | 4133.833 | 4085.166 | 4142.959 | 4174.518 | 57.793 | 42.000 | 13.78× | validated |
| join_inner | lin | batch_average | 299.969 | 297.750 | 301.857 | 304.524 | 4.107 | 2.219 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2303.000 | 2204.896 | 2308.896 | 2317.136 | 103.999 | 14.479 | 15.07× | validated |
| join_filter | duckdb | batch_average | 1646.375 | 1582.139 | 1667.139 | 1679.312 | 85.000 | 33.444 | 10.77× | validated |
| join_filter | pandas | batch_average | 2399.834 | 2332.646 | 2422.041 | 2459.042 | 89.396 | 60.750 | 15.70× | validated |
| join_filter | lin | batch_average | 152.817 | 150.452 | 153.977 | 154.088 | 3.525 | 1.275 | 1.00× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
