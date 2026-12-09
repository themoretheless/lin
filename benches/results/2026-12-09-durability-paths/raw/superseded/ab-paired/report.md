# Benchmark results

1 report entries. Practical margin: 5%. Family confidence: 95.0%.

Independent experiments are never pooled. Family correction covers all candidate runs, compared variants and metrics. Uncompared/diagnostic/incomplete/unsupported does not mean passed.

| Run | Status | Outcome | Cases | Observations | Missing observations |
|---|---|---|---:|---:|---:|
| run | complete | Inconclusive | 9 | 864 | 0 |

# run — Inconclusive

Source: benches/results/2026-12-09-durability-paths/raw/ab-paired/run.json
SHA256: 108df6bab94262b599ced951e7783a04ccba0e69ebf7db64befacfba05a1ca3b

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_1_docs | wall (ns) | 11326427.0000 | 1380812.5000 | -87.5148 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_1_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_16_docs | wall (ns) | 11774635.5000 | 1394292.0000 | -88.1166 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_16_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_128_docs | wall (ns) | 12186697.7500 | 1624010.5000 | -86.2457 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_128_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/compact_l0_8_runs | wall (ns) | 12838979.2500 | 1760583.2500 | -86.1854 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/compact_l0_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/reopen_8_runs | wall (ns) | 423270.8125 | 12076583.5000 | 2715.3058 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/reopen_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_sync_all | wall (ns) | 4528593.7500 | 4056625.2500 | -7.0204 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_sync_all / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_raw_fsync | wall (ns) | 1715.9836 | 1658.2722 | 0.5404 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_raw_fsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_fcntl_fullfsync | wall (ns) | 3809510.2500 | 3750281.2500 | 0.4495 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_fcntl_fullfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

Variant: candidate
# bench comparison

1 metrics · 0 regressions · 1 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/sync/dir_fcntl_barrierfsync | wall (ns) | 167332.0312 | 178005.3438 | 3.1074 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/sync/dir_fcntl_barrierfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.
# bench 1796837304612012000-31540

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [baseline] | wall | 11264833.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 1388000.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/flush_16_docs [baseline] | wall | 11727354.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 1392333.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/flush_128_docs [baseline] | wall | 12253958.5000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 1664521.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/compact_l0_8_runs [baseline] | wall | 12672021.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 1752895.5000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/reopen_8_runs [baseline] | wall | 438682.1250 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 12301854.5000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_sync_all [baseline] | wall | 4423771.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_sync_all [candidate] | wall | 3903917.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_raw_fsync [baseline] | wall | 1773.5034 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_raw_fsync [candidate] | wall | 1613.9380 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_fcntl_fullfsync [baseline] | wall | 3756062.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_fcntl_fullfsync [candidate] | wall | 3861375.0000 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_fcntl_barrierfsync [baseline] | wall | 168150.9375 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |
| durability/sync/dir_fcntl_barrierfsync [candidate] | wall | 171830.6250 | ns | current thread wall clock; scheduler included / batch_total | 48 | 6 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [baseline] | 88.7719 | docs/s |
| durability/lsm_manifest/flush_1_docs [candidate] | 720.5127 | docs/s |
| durability/lsm_manifest/flush_16_docs [baseline] | 1364.4389 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 11491.5713 | docs/s |
| durability/lsm_manifest/flush_128_docs [baseline] | 10445.6133 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 76899.2065 | docs/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Sequential processes; AB/BA order balanced. Whole-process wall includes startup and polling (1 ms). Global lease covers bench only; thermals, frequency and other applications are uncontrolled. Inherited environment is not fully captured; use explicit plan.env for relevant settings.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.

- durability/lsm_manifest/reopen_8_runs: some samples below half the requested duration; iteration cap or workload drift may limit precision
