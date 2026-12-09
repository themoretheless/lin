# bench 1796835198268078000-8769

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 11268021.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 12932208.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 12639520.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 13796625.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 429478.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_flat_32 [candidate] | wall | 559895.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_8 [candidate] | wall | 461354.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_32 [candidate] | wall | 694729.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_64 [candidate] | wall | 1311250.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/plain_encode_4kb [candidate] | wall | 1108.8867 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_4kb [candidate] | wall | 9858.7227 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_4kb [candidate] | wall | 6447.4277 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_64kb [candidate] | wall | 239486.9375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_64kb [candidate] | wall | 110361.9375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/record_ack_5_of_5 [candidate] | wall | 131.6757 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/wait_satisfied_3_of_5 [candidate] | wall | 21.2440 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [candidate] | 88.7469 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 1237.4182 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 10133.5338 | docs/s |
| durability/wal_frame/aead_seal_4kb [candidate] | 396.2232 | MiB/s |
| durability/wal_frame/aead_open_4kb [candidate] | 605.8768 | MiB/s |
| durability/wal_frame/aead_seal_64kb [candidate] | 261.1916 | MiB/s |
| durability/wal_frame/aead_open_64kb [candidate] | 566.4456 | MiB/s |
| durability/quorum/record_ack_5_of_5 [candidate] | 37976594.3752 | acks/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.

- durability/lsm_manifest/reopen_8_runs: some samples below half the requested duration; iteration cap or workload drift may limit precision

- durability/wal_frame/plain_encode_4kb: some samples below half the requested duration; iteration cap or workload drift may limit precision
