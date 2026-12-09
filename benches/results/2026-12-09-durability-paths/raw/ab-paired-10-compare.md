# bench comparison

9 metrics · 1 regressions · 4 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/reopen_8_runs | wall (ns) | 463143.2500 | 3919552.0000 | 721.1532 | [138.977, 2611.360] | 10 | Regression |
| durability/sync/dir_sync_all | wall (ns) | 4176375.2500 | 3423469.0000 | -16.2328 | [-37.351, 1.371] | 10 | Inconclusive |
| durability/sync/dir_raw_fsync | wall (ns) | 1478.8030 | 1474.0825 | -0.1716 | [-6.837, 4.873] | 10 | Inconclusive |
| durability/sync/dir_fcntl_fullfsync | wall (ns) | 3456468.7500 | 3218385.7500 | -0.0383 | [-22.622, 56.622] | 10 | Inconclusive |
| durability/sync/dir_fcntl_barrierfsync | wall (ns) | 151752.6562 | 149967.5625 | -1.8265 | [-17.201, 12.906] | 10 | Inconclusive |
| durability/lsm_manifest/flush_1_docs | wall (ns) | 9413750.2500 | 1324312.5000 | -85.9504 | [-89.363, -83.977] | 10 | Improvement |
| durability/lsm_manifest/flush_16_docs | wall (ns) | 11219895.7500 | 1361687.5000 | -88.1597 | [-89.240, -85.331] | 10 | Improvement |
| durability/lsm_manifest/flush_128_docs | wall (ns) | 11645176.7500 | 1436395.7500 | -88.0127 | [-88.651, -87.021] | 10 | Improvement |
| durability/lsm_manifest/compact_l0_8_runs | wall (ns) | 12462385.5000 | 1774031.5000 | -85.5091 | [-86.838, -84.923] | 10 | Improvement |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/reopen_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

- durability/sync/dir_sync_all / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_raw_fsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_fullfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_barrierfsync / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled. Next: inspect raw process plots and environment drift; use a separately planned larger experiment if needed. Do not rerun until a desired verdict appears. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_1_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_16_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_128_docs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/compact_l0_8_runs / wall: Median of process-pair ratios; exact median interval, Bonferroni family correction. Independence across pairs assumed; background drift is not controlled.  Scope: current thread wall clock; scheduler included.

