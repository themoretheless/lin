# bench 1796835156642126000-8182

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 11226250.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 11167229.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 12211833.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 12912375.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 927479.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_flat_32 [candidate] | wall | 510948.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_8 [candidate] | wall | 528874.8750 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_32 [candidate] | wall | 620187.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_64 [candidate] | wall | 1338645.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/plain_encode_4kb [candidate] | wall | 1431.5391 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_4kb [candidate] | wall | 10824.2188 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_4kb [candidate] | wall | 6405.8438 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_64kb [candidate] | wall | 141885.4375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_64kb [candidate] | wall | 102645.8438 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/record_ack_5_of_5 [candidate] | wall | 129.2242 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/wait_satisfied_3_of_5 [candidate] | wall | 21.9603 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [candidate] | 89.0770 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 1432.7655 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 10481.7802 | docs/s |
| durability/wal_frame/aead_seal_4kb [candidate] | 360.8807 | MiB/s |
| durability/wal_frame/aead_open_4kb [candidate] | 609.7998 | MiB/s |
| durability/wal_frame/aead_seal_64kb [candidate] | 440.8793 | MiB/s |
| durability/wal_frame/aead_open_64kb [candidate] | 608.9823 | MiB/s |
| durability/quorum/record_ack_5_of_5 [candidate] | 38692746.3398 | acks/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.
