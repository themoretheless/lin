# Benchmark results

1 report entries. Practical margin: 5%. Family confidence: 95.0%.

Independent experiments are never pooled. Family correction covers all candidate runs, compared variants and metrics. Uncompared/diagnostic/incomplete/unsupported does not mean passed.

| Run | Status | Outcome | Cases | Observations | Missing observations |
|---|---|---|---:|---:|---:|
| run | complete | Regression | 9 | 1440 | 0 |

# run — Regression

Source: benches/results/2026-12-09-durability-paths/raw/ab-paired-10/run.json
SHA256: 4af3e6cede655c53bec3b554d1d82bdf40b9eae76cffc644f2f4a4b2290e2d43

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 0 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_1_docs | wall (ns) | 9413750.2500 | 1324312.5000 | -85.9504 | [-89.363, -83.977] | 10 | Improvement |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_1_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 0 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_16_docs | wall (ns) | 11219895.7500 | 1361687.5000 | -88.1597 | [-89.240, -85.331] | 10 | Improvement |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_16_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 0 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_128_docs | wall (ns) | 11645176.7500 | 1436395.7500 | -88.0127 | [-88.651, -87.021] | 10 | Improvement |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_128_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 0 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/compact_l0_8_runs | wall (ns) | 12462385.5000 | 1774031.5000 | -85.5091 | [-86.838, -84.923] | 10 | Improvement |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/compact_l0_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 1 regressions · 0 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/reopen_8_runs | wall (ns) | 463143.2500 | 3919552.0000 | 721.1532 | [138.977, 2611.360] | 10 | Regression |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/reopen_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_sync_all | wall (ns) | 4176375.2500 | 3423469.0000 | -16.2328 | [-37.351, 1.371] | 10 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_sync_all / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_raw_fsync | wall (ns) | 1478.8030 | 1474.0825 | -0.1716 | [-6.837, 4.873] | 10 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_raw_fsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_fcntl_fullfsync | wall (ns) | 3456468.7500 | 3218385.7500 | -0.0383 | [-22.622, 56.622] | 10 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_fcntl_fullfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_fcntl_barrierfsync | wall (ns) | 151752.6562 | 149967.5625 | -1.8265 | [-17.201, 12.906] | 10 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_fcntl_barrierfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.
# bench 1796837505179191000-33439

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [baseline] | wall | 9529270.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 1348667.0000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/flush_16_docs [baseline] | wall | 11270291.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 1352854.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/flush_128_docs [baseline] | wall | 11582145.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 1435145.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/compact_l0_8_runs [baseline] | wall | 12308020.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 1774208.0000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/reopen_8_runs [baseline] | wall | 469390.8750 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 4809666.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_sync_all [baseline] | wall | 4229270.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_sync_all [candidate] | wall | 3639188.0000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_raw_fsync [baseline] | wall | 1491.2104 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_raw_fsync [candidate] | wall | 1477.3877 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_fcntl_fullfsync [baseline] | wall | 3470354.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_fcntl_fullfsync [candidate] | wall | 3439812.5000 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_fcntl_barrierfsync [baseline] | wall | 156005.1250 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |
| durability/sync/dir_fcntl_barrierfsync [candidate] | wall | 155096.3125 | ns | current thread wall clock; scheduler included / batch_total | 80 | 10 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [baseline] | 104.9399 | docs/s |
| durability/lsm_manifest/flush_1_docs [candidate] | 741.4882 | docs/s |
| durability/lsm_manifest/flush_16_docs [baseline] | 1419.6617 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 11827.1124 | docs/s |
| durability/lsm_manifest/flush_128_docs [baseline] | 11051.4978 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 89189.5788 | docs/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Sequential processes; AB/BA order balanced. Whole-process wall includes startup and polling (1 ms). Global lease covers bench only; thermals, frequency and other applications are uncontrolled. Inherited environment is not fully captured; use explicit plan.env for relevant settings.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.
