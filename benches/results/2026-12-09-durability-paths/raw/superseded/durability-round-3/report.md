# bench 1796835180437490000-8489

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 11069854.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 12760250.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 12043166.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 13080208.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 828791.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_flat_32 [candidate] | wall | 623062.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_8 [candidate] | wall | 690656.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_32 [candidate] | wall | 815302.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_64 [candidate] | wall | 1586146.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/plain_encode_4kb [candidate] | wall | 1188.3540 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_4kb [candidate] | wall | 10548.9922 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_4kb [candidate] | wall | 7284.2617 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_64kb [candidate] | wall | 349703.1250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_64kb [candidate] | wall | 265341.1250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/record_ack_5_of_5 [candidate] | wall | 142.4510 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/wait_satisfied_3_of_5 [candidate] | wall | 23.8457 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [candidate] | 90.3563 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 1254.4106 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 10630.5981 | docs/s |
| durability/wal_frame/aead_seal_4kb [candidate] | 370.2962 | MiB/s |
| durability/wal_frame/aead_open_4kb [candidate] | 537.9638 | MiB/s |
| durability/wal_frame/aead_seal_64kb [candidate] | 178.7623 | MiB/s |
| durability/wal_frame/aead_open_64kb [candidate] | 235.8417 | MiB/s |
| durability/quorum/record_ack_5_of_5 [candidate] | 35099902.2001 | acks/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.

- durability/lsm_manifest/reopen_8_runs: some samples below half the requested duration; iteration cap or workload drift may limit precision
