# bench 1796835188252088000-8603

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 10978333.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 12185271.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 11553541.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 13158875.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 463333.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_flat_32 [candidate] | wall | 716010.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_8 [candidate] | wall | 702177.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_32 [candidate] | wall | 678416.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_64 [candidate] | wall | 1446146.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/plain_encode_4kb [candidate] | wall | 1212.7275 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_4kb [candidate] | wall | 9844.2383 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_4kb [candidate] | wall | 15463.6250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_64kb [candidate] | wall | 326328.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_64kb [candidate] | wall | 206291.6875 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/record_ack_5_of_5 [candidate] | wall | 292.1956 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/wait_satisfied_3_of_5 [candidate] | wall | 21.3502 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [candidate] | 91.0892 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 1313.3856 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 11078.8720 | docs/s |
| durability/wal_frame/aead_seal_4kb [candidate] | 396.8131 | MiB/s |
| durability/wal_frame/aead_open_4kb [candidate] | 252.6090 | MiB/s |
| durability/wal_frame/aead_seal_64kb [candidate] | 191.9827 | MiB/s |
| durability/wal_frame/aead_open_64kb [candidate] | 320.2312 | MiB/s |
| durability/quorum/record_ack_5_of_5 [candidate] | 17112584.6856 | acks/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.

- durability/lsm_manifest/reopen_8_runs: some samples below half the requested duration; iteration cap or workload drift may limit precision

- durability/wal_frame/aead_open_4kb: some samples below half the requested duration; iteration cap or workload drift may limit precision
