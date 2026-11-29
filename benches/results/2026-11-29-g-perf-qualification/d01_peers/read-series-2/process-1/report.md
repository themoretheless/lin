# Validated read API benchmark

Rows: 10000; process repetitions: 1; profile: standard; host: macOS-27.3-arm64-arm-64bit-Mach-O

Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values.
Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.
Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).

| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| point_get | lin | batch_average | 0.016 | 0.016 | 0.017 | 0.017 | 0.001 | 0.000 | 1.00× | validated |
| point_get | sqlite | batch_average | 1.068 | 1.062 | 1.070 | 1.080 | 0.007 | 0.006 | 66.71× | validated |
| point_get | duckdb | batch_average | 97.050 | 94.322 | 101.472 | 111.443 | 7.150 | 4.422 | 6060.87× | validated |
| point_get | pandas | batch_average | 4.497 | 4.494 | 4.571 | 4.834 | 0.077 | 0.005 | 280.83× | validated |
| filter_eq | lin | batch_average | 0.126 | 0.126 | 0.146 | 0.148 | 0.020 | 0.001 | 1.00× | validated |
| filter_eq | sqlite | batch_average | 70.108 | 69.547 | 70.733 | 71.201 | 1.186 | 0.625 | 555.59× | validated |
| filter_eq | duckdb | batch_average | 206.516 | 202.060 | 222.337 | 225.890 | 20.278 | 12.020 | 1636.58× | validated |
| filter_eq | pandas | batch_average | 676.461 | 630.359 | 880.167 | 962.647 | 249.807 | 62.075 | 5360.76× | validated |
| text_substr | lin | batch_average | 11.880 | 11.295 | 12.159 | 12.271 | 0.864 | 0.395 | 1.00× | validated |
| text_substr | sqlite | batch_average | 330.039 | 325.202 | 339.958 | 344.304 | 14.756 | 6.497 | 27.78× | validated |
| text_substr | duckdb | batch_average | 837.146 | 746.125 | 868.812 | 880.399 | 122.688 | 43.736 | 70.47× | validated |
| text_substr | pandas | batch_average | 497.304 | 489.050 | 501.825 | 524.145 | 12.775 | 8.254 | 41.86× | validated |
| materialize | lin | batch_average | 22.793 | 22.409 | 22.965 | 23.230 | 0.556 | 0.384 | 1.00× | validated |
| materialize | sqlite | batch_average | 1864.146 | 1851.021 | 1889.271 | 1893.151 | 38.249 | 25.125 | 81.78× | validated |
| materialize | duckdb | batch_average | 1369.306 | 1369.292 | 1400.125 | 1454.778 | 30.833 | 30.819 | 60.07× | validated |
| materialize | pandas | single_operation_latency | 2971.916 | 2589.833 | 3885.334 | 5262.054 | 1295.501 | 720.250 | 130.39× | validated |
| join_inner | lin | batch_average | 304.120 | 300.802 | 305.714 | 306.849 | 4.911 | 2.776 | 1.00× | validated |
| join_inner | sqlite | single_operation_latency | 4454.625 | 4367.500 | 4512.083 | 4549.163 | 144.583 | 87.125 | 14.65× | validated |
| join_inner | duckdb | single_operation_latency | 8557.667 | 7920.709 | 8612.917 | 9307.596 | 692.208 | 636.958 | 28.14× | validated |
| join_inner | pandas | single_operation_latency | 3881.292 | 3799.666 | 4038.083 | 4293.803 | 238.417 | 124.792 | 12.76× | validated |
| join_filter | lin | batch_average | 152.651 | 152.626 | 154.184 | 155.957 | 1.557 | 0.426 | 1.00× | validated |
| join_filter | sqlite | batch_average | 2287.542 | 2280.354 | 2343.291 | 3562.492 | 62.938 | 55.749 | 14.99× | validated |
| join_filter | duckdb | batch_average | 1620.583 | 1488.083 | 1673.333 | 1687.334 | 185.250 | 67.334 | 10.62× | validated |
| join_filter | pandas | batch_average | 2423.166 | 2377.354 | 2489.584 | 2490.643 | 112.229 | 49.229 | 15.87× | validated |

Uncertainty budget: {"flagged_cases": [{"budget": 0.25, "case": "filter_eq/pandas", "rel_iqr": 0.369286}, {"budget": 0.25, "case": "materialize/pandas", "rel_iqr": 0.435914}], "max_rel_iqr": 0.25, "within_budget": false}

Versions: {"duckdb": "2.0.0", "lin": "0.7.1", "pandas": "3.0.6", "sqlite": "3.54.1"}

Missing/failed peers are never counted as wins.
