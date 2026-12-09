# bench 1796835322411379000-10807

Status: Complete

| Case | Metric | Median | Unit | Scope / statistic | Observations | Processes |
|---|---|---:|---|---|---:|---:|
| compare/point_get/lin [candidate] | wall | 16.9732 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/point_get/sqlite [candidate] | wall | 255.3152 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/point_get/duckdb [candidate] | wall | 139541.6250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/point_get/hashmap [candidate] | wall | 6.8766 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_eq/lin [candidate] | wall | 240.5751 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_eq/sqlite [candidate] | wall | 67173.1875 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_eq/duckdb [candidate] | wall | 175760.4375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_range/lin [candidate] | wall | 271.9218 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_range/sqlite [candidate] | wall | 68000.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/filter_range/duckdb [candidate] | wall | 185380.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/text_substr/lin [candidate] | wall | 12023.4375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/fts_lex_selective/lin [candidate] | wall | 279.3224 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/fts_lex_common/lin [candidate] | wall | 1242.4316 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/fts_lex_miss/lin [candidate] | wall | 271.9624 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/fts_hybrid_common/lin [candidate] | wall | 203604.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/text_substr/sqlite [candidate] | wall | 328901.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/text_substr/duckdb [candidate] | wall | 200000.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/materialize/lin [candidate] | wall | 17212.2422 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/materialize/sqlite [candidate] | wall | 851270.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/materialize/duckdb [candidate] | wall | 679708.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_inner/lin [candidate] | wall | 131294.2812 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_pushdown/lin [candidate] | wall | 2058.9199 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_pushdown_generic/lin [candidate] | wall | 1179.1382 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_inner/lin_cursor [candidate] | wall | 225466.1250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_inner/lin_cursor_projected [candidate] | wall | 228692.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_inner/sqlite [candidate] | wall | 2095083.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_inner/duckdb [candidate] | wall | 1373958.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_filter/lin [candidate] | wall | 68975.2188 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_filter/lin_cursor [candidate] | wall | 119934.9375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_filter/sqlite [candidate] | wall | 1234229.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/join_filter/duckdb [candidate] | wall | 797292.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum/lin [candidate] | wall | 5719.5664 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum/sqlite [candidate] | wall | 201635.4375 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum/duckdb [candidate] | wall | 111901.0312 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_running_sum/lin [candidate] | wall | 609302.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_running_sum/lin_batch [candidate] | wall | 526687.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_running_sum/sqlite [candidate] | wall | 6020625.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_running_sum/duckdb [candidate] | wall | 2974417.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_rank/lin [candidate] | wall | 440661.3750 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_rank/lin_batch [candidate] | wall | 369244.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_rank/sqlite [candidate] | wall | 4644250.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/window_rank/duckdb [candidate] | wall | 2162271.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum_by/lin [candidate] | wall | 21106.7812 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum_by/sqlite [candidate] | wall | 1327063.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_sum_by/duckdb [candidate] | wall | 307500.2500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_count_by/lin [candidate] | wall | 2366.7812 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_count_by/sqlite [candidate] | wall | 227721.3750 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/agg_count_by/duckdb [candidate] | wall | 233338.6250 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_1k/lin [candidate] | wall | 318369.8750 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_1k/sqlite [candidate] | wall | 810166.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_1k/duckdb [candidate] | wall | 139354458.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_10k/lin [candidate] | wall | 2671479.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_10k/sqlite [candidate] | wall | 10530812.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_bulk_10k/duckdb [candidate] | wall | 1439344687.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_native_1k/duckdb_appender [candidate] | wall | 1449021.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/insert_native_10k/duckdb_appender [candidate] | wall | 10181187.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_1k/lin [candidate] | wall | 38902.3281 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_1k/sqlite [candidate] | wall | 402619.8750 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_1k/duckdb [candidate] | wall | 838041.7500 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_10k/lin [candidate] | wall | 372916.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_10k/sqlite [candidate] | wall | 4594583.0000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/append_log_10k/duckdb [candidate] | wall | 5111916.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/group_commit_16/lin_sequential_full [candidate] | wall | 2911937.5000 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/group_commit_16/lin_grouped_full [candidate] | wall | 210901.0625 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/plan_dnf_6/lin [candidate] | wall | 4543.4590 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/plan_dnf_10/lin [candidate] | wall | 7059.2480 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/plan_dnf_14/lin [candidate] | wall | 8609.5430 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/graph_depth_1/lin [candidate] | wall | 99.5306 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/graph_depth_2/lin [candidate] | wall | 121.0150 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/graph_depth_3/lin [candidate] | wall | 153.7119 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |
| compare/reader_snapshot/lin [candidate] | wall | 141.9092 | ns | current thread wall clock; scheduler included / batch_total | 8 | 1 |

# Useful work throughput

| Case | Median batch throughput | Unit |
|---|---:|---|
| compare/join_inner/lin [candidate] | 76166548.8565 | rows/s |
| compare/join_pushdown/lin [candidate] | 4856960.4397 | rows/s |
| compare/join_pushdown_generic/lin [candidate] | 8481239.2926 | rows/s |
| compare/join_inner/lin_cursor [candidate] | 44353907.1637 | rows/s |
| compare/join_inner/lin_cursor_projected [candidate] | 43732506.9840 | rows/s |
| compare/join_inner/sqlite [candidate] | 4776926.9075 | rows/s |
| compare/join_inner/duckdb [candidate] | 7279327.4428 | rows/s |
| compare/join_filter/lin [candidate] | 72492565.0841 | rows/s |
| compare/join_filter/lin_cursor [candidate] | 41690900.3860 | rows/s |
| compare/join_filter/sqlite [candidate] | 4051114.6196 | rows/s |
| compare/join_filter/duckdb [candidate] | 6271969.2581 | rows/s |
| compare/agg_sum/lin [candidate] | 1748428638.5787 | rows/s |
| compare/agg_sum/sqlite [candidate] | 49594462.4163 | rows/s |
| compare/agg_sum/duckdb [candidate] | 89365165.2992 | rows/s |
| compare/window_running_sum/lin [candidate] | 16412735.5283 | rows/s |
| compare/window_running_sum/lin_batch [candidate] | 18986732.1563 | rows/s |
| compare/window_running_sum/sqlite [candidate] | 1661141.1865 | rows/s |
| compare/window_running_sum/duckdb [candidate] | 3362823.7695 | rows/s |
| compare/window_rank/lin [candidate] | 22693756.4117 | rows/s |
| compare/window_rank/lin_batch [candidate] | 27082941.8496 | rows/s |
| compare/window_rank/sqlite [candidate] | 2153208.2799 | rows/s |
| compare/window_rank/duckdb [candidate] | 4625263.4012 | rows/s |
| compare/agg_sum_by/lin [candidate] | 473823594.1881 | rows/s |
| compare/agg_sum_by/sqlite [candidate] | 7535448.2863 | rows/s |
| compare/agg_sum_by/duckdb [candidate] | 32520399.7039 | rows/s |
| compare/agg_count_by/lin [candidate] | 4225148395.3230 | rows/s |
| compare/agg_count_by/sqlite [candidate] | 43913583.3705 | rows/s |
| compare/agg_count_by/duckdb [candidate] | 42868216.3357 | rows/s |
| compare/insert_bulk_1k/lin [candidate] | 3141004.2527 | rows/s |
| compare/insert_bulk_1k/sqlite [candidate] | 1234727.6998 | rows/s |
| compare/insert_bulk_1k/duckdb [candidate] | 7175.9711 | rows/s |
| compare/insert_bulk_10k/lin [candidate] | 3743246.9009 | rows/s |
| compare/insert_bulk_10k/sqlite [candidate] | 949599.5915 | rows/s |
| compare/insert_bulk_10k/duckdb [candidate] | 6947.6482 | rows/s |
| compare/insert_native_1k/duckdb_appender [candidate] | 690136.7539 | rows/s |
| compare/insert_native_10k/duckdb_appender [candidate] | 982354.8005 | rows/s |
| compare/append_log_1k/lin [candidate] | 25705896.6612 | rows/s |
| compare/append_log_1k/sqlite [candidate] | 2483743.3703 | rows/s |
| compare/append_log_1k/duckdb [candidate] | 1193264.0793 | rows/s |
| compare/append_log_10k/lin [candidate] | 26821356.8218 | rows/s |
| compare/append_log_10k/sqlite [candidate] | 2177247.0300 | rows/s |
| compare/append_log_10k/duckdb [candidate] | 1956226.8775 | rows/s |
| compare/group_commit_16/lin_sequential_full [candidate] | 5506.7275 | commits/s |
| compare/group_commit_16/lin_grouped_full [candidate] | 75873.3151 | statements/s |

Derived from positive wall batches and declared units per operation; zero/unavailable durations omitted.

Medians above summarize observations, not pooled operation-latency percentiles. Comparisons aggregate within each process first.

- Raw batches are not independent process replications. Batch averages are not individual-operation latency. CPU frequency and background load are uncontrolled.

- compare/fts_hybrid_common/lin: some samples below half the requested duration; iteration cap or workload drift may limit precision

