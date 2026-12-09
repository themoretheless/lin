# bench comparison

9 metrics · 0 regressions · 9 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_1_docs | wall (ns) | 11326427.0000 | 1380812.5000 | -87.5148 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/flush_16_docs | wall (ns) | 11774635.5000 | 1394292.0000 | -88.1166 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/flush_128_docs | wall (ns) | 12186697.7500 | 1624010.5000 | -86.2457 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/compact_l0_8_runs | wall (ns) | 12838979.2500 | 1760583.2500 | -86.1854 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/reopen_8_runs | wall (ns) | 423270.8125 | 12076583.5000 | 2715.3058 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_sync_all | wall (ns) | 4528593.7500 | 4056625.2500 | -7.0204 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_raw_fsync | wall (ns) | 1715.9836 | 1658.2722 | 0.5404 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_fcntl_fullfsync | wall (ns) | 3809510.2500 | 3750281.2500 | 0.4495 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_fcntl_barrierfsync | wall (ns) | 167332.0312 | 178005.3438 | 3.1074 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_1_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_16_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_128_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/compact_l0_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/reopen_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_sync_all / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_raw_fsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_fullfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_barrierfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

