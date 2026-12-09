# bench comparison

20 metrics · 0 regressions · 20 unresolved. Regressions and unresolved results appear first.

| Case | Metric | A | B | Change % | Interval % | Independent units | Decision |
|---|---|---:|---:|---:|---|---:|---|
| durability/lsm_manifest/flush_1_docs | wall (ns) | 12805906.0000 | 1392760.2500 | -89.1241 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/flush_16_docs | wall (ns) | 12651729.2500 | 1356896.0000 | -89.2750 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/flush_128_docs | wall (ns) | 12299156.2500 | 1861989.5000 | -84.8608 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/compact_l0_8_runs | wall (ns) | 12876292.0000 | 1728791.7500 | -86.5738 | insufficient data | 6 | Inconclusive |
| durability/lsm_manifest/reopen_8_runs | wall (ns) | 457666.8750 | 3849020.7500 | 741.0092 | insufficient data | 6 | Inconclusive |
| durability/reverse_alias/open_flat_32 | wall (ns) | 504796.6250 | 527580.8125 | 4.5135 | insufficient data | 6 | Inconclusive |
| durability/reverse_alias/open_chain_8 | wall (ns) | 413572.9375 | 440825.3750 | 6.5895 | insufficient data | 6 | Inconclusive |
| durability/reverse_alias/open_chain_32 | wall (ns) | 653885.5000 | 678796.7500 | 3.8097 | insufficient data | 6 | Inconclusive |
| durability/reverse_alias/open_chain_64 | wall (ns) | 1319718.5000 | 1261708.2500 | -4.3957 | insufficient data | 6 | Inconclusive |
| durability/wal_frame/plain_encode_4kb | wall (ns) | 1133.3110 | 1117.0554 | -1.4343 | insufficient data | 6 | Inconclusive |
| durability/wal_frame/aead_seal_4kb | wall (ns) | 9968.1777 | 10273.3535 | 3.0615 | insufficient data | 6 | Inconclusive |
| durability/wal_frame/aead_open_4kb | wall (ns) | 6552.3682 | 6625.8135 | 1.1209 | insufficient data | 6 | Inconclusive |
| durability/wal_frame/aead_seal_64kb | wall (ns) | 140244.8438 | 139708.3750 | -0.3825 | insufficient data | 6 | Inconclusive |
| durability/wal_frame/aead_open_64kb | wall (ns) | 101763.0000 | 103190.1406 | 1.4024 | insufficient data | 6 | Inconclusive |
| durability/quorum/record_ack_5_of_5 | wall (ns) | 132.2034 | 133.5971 | 1.0542 | insufficient data | 6 | Inconclusive |
| durability/quorum/wait_satisfied_3_of_5 | wall (ns) | 21.9159 | 22.4409 | 2.3955 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_sync_all | wall (ns) | 4567291.5000 | 3151104.2500 | -31.0072 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_raw_fsync | wall (ns) | 1630.3577 | 1507.6960 | -7.5236 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_fcntl_fullfsync | wall (ns) | 3853479.2500 | 3393708.5000 | -11.9313 | insufficient data | 6 | Inconclusive |
| durability/sync/dir_fcntl_barrierfsync | wall (ns) | 165046.7500 | 153528.5625 | -6.9787 | insufficient data | 6 | Inconclusive |

WithinMargin concerns the declared median metric, not tail latency or all possible workloads.

- durability/lsm_manifest/flush_1_docs / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_16_docs / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/flush_128_docs / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/compact_l0_8_runs / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/lsm_manifest/reopen_8_runs / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/reverse_alias/open_flat_32 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/reverse_alias/open_chain_8 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/reverse_alias/open_chain_32 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/reverse_alias/open_chain_64 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/wal_frame/plain_encode_4kb / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/wal_frame/aead_seal_4kb / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/wal_frame/aead_open_4kb / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/wal_frame/aead_seal_64kb / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/wal_frame/aead_open_64kb / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/quorum/record_ack_5_of_5 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/quorum/wait_satisfied_3_of_5 / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_sync_all / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_raw_fsync / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_fullfsync / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

- durability/sync/dir_fcntl_barrierfsync / wall: Ratio of process medians; conservative simultaneous median intervals, Bonferroni correction. Historical runs may be confounded by environment drift. Next: predeclare a new experiment with more independent processes/pairs; more inner iterations do not increase independent units. Scope: current thread wall clock; scheduler included.

