# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | duckdb | batch_average | 96.296 | 94.296 | 97.260 | 97.552 | 2.964 | 1.268 | 6266.55× | validated |
| point_get | pandas | batch_average | 4.434 | 4.402 | 4.586 | 4.762 | 0.185 | 0.123 | 288.56× | validated |
| point_get | lin | batch_average | 0.015 | 0.015 | 0.016 | 0.016 | 0.001 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.006 | 1.004 | 1.007 | 1.008 | 0.003 | 0.001 | 65.50× | validated |
| filter_eq | duckdb | batch_average | 221.619 | 213.850 | 239.797 | 245.235 | 25.947 | 18.178 | 1770.30× | validated |
| filter_eq | pandas | batch_average | 276.177 | 266.026 | 279.372 | 289.225 | 13.346 | 10.151 | 2206.11× | validated |
| filter_eq | lin | batch_average | 0.125 | 0.124 | 0.138 | 0.140 | 0.014 | 0.002 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 69.859 | 69.777 | 70.778 | 71.820 | 1.001 | 0.126 | 558.04× | validated |
| text_substr | duckdb | batch_average | 186.838 | 180.081 | 196.439 | 207.650 | 16.358 | 9.601 | 16.20× | validated |
| text_substr | pandas | batch_average | 494.093 | 478.542 | 509.366 | 519.721 | 30.824 | 15.551 | 42.84× | validated |
| text_substr | lin | batch_average | 11.533 | 11.510 | 11.635 | 12.097 | 0.126 | 0.102 | 1.00× | validated |
| text_substr | sqlite | batch_average | 340.435 | 332.226 | 345.652 | 350.175 | 13.426 | 8.208 | 29.52× | validated |
| materialize | duckdb | batch_average | 1371.889 | 1363.069 | 1389.097 | 1425.671 | 26.028 | 17.208 | 60.32× | validated |
| materialize | pandas | batch_average | 1859.688 | 1859.604 | 1922.333 | 6052.533 | 62.729 | 62.645 | 81.77× | validated |
| materialize | lin | batch_average | 22.742 | 22.458 | 22.882 | 22.948 | 0.424 | 0.209 | 1.00× | validated |
| materialize | sqlite | batch_average | 1842.625 | 1839.604 | 1850.417 | 1888.457 | 10.812 | 7.104 | 81.02× | validated |
| join_inner | duckdb | single_operation_latency | 2868.542 | 2691.417 | 3026.750 | 6350.550 | 335.333 | 177.125 | 9.54× | validated |
| join_inner | pandas | single_operation_latency | 3942.500 | 3937.792 | 4051.000 | 4107.280 | 113.208 | 6.625 | 13.11× | validated |
| join_inner | lin | batch_average | 300.690 | 297.518 | 300.760 | 306.948 | 3.242 | 3.172 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4441.750 | 4418.125 | 4503.750 | 4562.709 | 85.625 | 46.083 | 14.77× | validated |
| join_filter | duckdb | batch_average | 1616.306 | 1543.958 | 1664.250 | 1700.903 | 120.292 | 72.347 | 10.59× | validated |
| join_filter | pandas | batch_average | 2326.688 | 2307.458 | 2369.375 | 2405.895 | 61.917 | 42.688 | 15.25× | validated |
| join_filter | lin | batch_average | 152.567 | 148.332 | 152.786 | 153.673 | 4.454 | 1.142 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2267.416 | 2238.541 | 2362.750 | 7083.230 | 124.209 | 51.270 | 14.86× | validated |

Uncertainty budget: {"flagged_cases": [], "max_rel_iqr": 0.25, "within_budget": true}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
