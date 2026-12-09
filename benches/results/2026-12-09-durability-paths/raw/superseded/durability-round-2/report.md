# bench 1796835169469274000-8320

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| durability/lsm_manifest/flush_1_docs [candidate] | wall | 12476896.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_16_docs [candidate] | wall | 11238583.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/flush_128_docs [candidate] | wall | 12937854.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/compact_l0_8_runs [candidate] | wall | 13260000.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/lsm_manifest/reopen_8_runs [candidate] | wall | 2482989.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_flat_32 [candidate] | wall | 570333.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_8 [candidate] | wall | 476968.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_32 [candidate] | wall | 630510.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/reverse_alias/open_chain_64 [candidate] | wall | 1357604.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/plain_encode_4kb [candidate] | wall | 1120.2803 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_4kb [candidate] | wall | 9844.2383 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_4kb [candidate] | wall | 7318.6035 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_seal_64kb [candidate] | wall | 141351.6250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/wal_frame/aead_open_64kb [candidate] | wall | 99811.1875 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/record_ack_5_of_5 [candidate] | wall | 127.5100 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| durability/quorum/wait_satisfied_3_of_5 [candidate] | wall | 21.2336 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| durability/lsm_manifest/flush_1_docs [candidate] | 80.1677 | docs/s |
| durability/lsm_manifest/flush_16_docs [candidate] | 1423.7655 | docs/s |
| durability/lsm_manifest/flush_128_docs [candidate] | 9893.7351 | docs/s |
| durability/wal_frame/aead_seal_4kb [candidate] | 396.8067 | MiB/s |
| durability/wal_frame/aead_open_4kb [candidate] | 542.0132 | MiB/s |
| durability/wal_frame/aead_seal_64kb [candidate] | 442.1849 | MiB/s |
| durability/wal_frame/aead_open_64kb [candidate] | 626.1824 | MiB/s |
| durability/quorum/record_ack_5_of_5 [candidate] | 39212607.7883 | acks/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.
