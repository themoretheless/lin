# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | sqlite | batch_average | 1.058 | 1.057 | 1.068 | 1.085 | 0.011 | 0.008 | 65.05× | validated |
| point_get | duckdb | batch_average | 84.818 | 84.692 | 90.384 | 97.581 | 5.692 | 3.890 | 5215.55× | validated |
| point_get | pandas | batch_average | 4.484 | 4.439 | 4.503 | 4.503 | 0.064 | 0.020 | 275.70× | validated |
| point_get | lin | batch_average | 0.016 | 0.016 | 0.016 | 0.017 | 0.000 | 0.000 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.662 | 69.599 | 69.707 | 181.117 | 0.107 | 0.062 | 545.28× | validated |
| filter_eq | duckdb | batch_average | 262.722 | 260.269 | 273.203 | 283.184 | 12.933 | 8.444 | 2056.47× | validated |
| filter_eq | pandas | batch_average | 280.892 | 266.351 | 281.792 | 285.450 | 15.441 | 4.711 | 2198.69× | validated |
| filter_eq | lin | batch_average | 0.128 | 0.123 | 0.135 | 0.146 | 0.012 | 0.005 | 1.00× | validated |
| text_substr | sqlite | batch_average | 330.720 | 326.470 | 334.455 | 336.798 | 7.985 | 4.250 | 29.59× | validated |
| text_substr | duckdb | batch_average | 206.310 | 203.741 | 210.652 | 235.966 | 6.911 | 4.342 | 18.46× | validated |
| text_substr | pandas | batch_average | 489.496 | 480.704 | 489.933 | 496.685 | 9.229 | 7.471 | 43.79× | validated |
| text_substr | lin | batch_average | 11.178 | 11.136 | 11.376 | 11.483 | 0.239 | 0.198 | 1.00× | validated |
| materialize | sqlite | batch_average | 1875.854 | 1868.688 | 1884.271 | 1931.931 | 15.584 | 8.417 | 83.28× | validated |
| materialize | duckdb | batch_average | 1456.972 | 1418.097 | 1474.694 | 1525.681 | 56.597 | 38.875 | 64.68× | validated |
| materialize | pandas | batch_average | 2011.646 | 2004.312 | 2014.583 | 2053.603 | 10.271 | 7.333 | 89.30× | validated |
| materialize | lin | batch_average | 22.526 | 22.294 | 22.901 | 23.208 | 0.607 | 0.322 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4529.208 | 4494.708 | 4582.750 | 17743.630 | 88.042 | 53.542 | 15.14× | validated |
| join_inner | duckdb | single_operation_latency | 2930.125 | 2912.625 | 2986.750 | 6057.950 | 74.125 | 56.625 | 9.79× | validated |
| join_inner | pandas | single_operation_latency | 4003.250 | 3942.458 | 4018.250 | 4152.690 | 75.792 | 60.792 | 13.38× | validated |
| join_inner | lin | batch_average | 299.161 | 299.138 | 302.977 | 310.839 | 3.838 | 3.138 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2283.271 | 2273.229 | 2292.271 | 2329.671 | 19.041 | 10.042 | 14.91× | validated |
| join_filter | duckdb | batch_average | 1672.208 | 1619.750 | 1715.500 | 1880.720 | 95.750 | 52.459 | 10.92× | validated |
| join_filter | pandas | single_operation_latency | 2585.125 | 2561.500 | 2665.167 | 10840.326 | 103.667 | 80.042 | 16.88× | validated |
| join_filter | lin | batch_average | 153.114 | 151.024 | 153.519 | 153.666 | 2.495 | 0.558 | 1.00× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
