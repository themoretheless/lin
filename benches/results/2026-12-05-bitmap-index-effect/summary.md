rounds: 9  cases: 9

| group | scan_no_index min-of-mean ns | bitmap_index min-of-mean ns | fastest round speedup | rounds with index faster | verdict |
|---|---:|---:|---:|---:|---|
| and_two_lowcard | 42,979.5 | 41,959.0 | x1.04 | 7/9 | noise (<5%) |
| eq_lowcard | 29,562.5 | 208.0 | x147.94 | 9/9 | result |
| in_list_lowcard | 27,917.0 | 500.0 | x59.58 | 9/9 | result |
| materialize_lowcard | 73,666.5 | 44,083.0 | x1.72 | 9/9 | result |

up-front cost: {"build_index_ns_min": 7651687.0, "build_index_rounds": 9}
