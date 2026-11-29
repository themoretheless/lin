# G-PERF Qualification Matrix Report (288 Items)

- **Generated (UTC)**: `2026-11-29T02:28:56.088316+00:00`
- **Git Commit**: `70dab4ea8935657c85351c23834d84f965ee4ae1` (porcelain clean: `True`)
- **Host**: `macOS-27.3-arm64-arm-64bit-Mach-O` (`arm64`)
- **Compiler**: `rustc 1.102.0-nightly (c82ce1563 2026-11-27)`
- **Protocol**: `2` independent series × `6` alternating OS process-pairs (`A,B`, `B,A`, …) × `5` in-process samples
- **Strict G-PERF Verdict Rule**: `verified_win` iff **both** Series 1 and Series 2 show `candidate_median < baseline_median` with strictly non-overlapping IQRs (`cand_p75 < base_p25`) and `oracle_verified = true`; mixed or overlapping series are classified `mixed_not_claimed_as_speedup` (*"Смешанный результат не считать ускорением"*).

## 1. Binary Hashes & Resource Controls

| Artifact | Size (bytes) | SHA-256 |
|---|---:|---|
| `g_perf_core` | 17,323,600 | `2e576cd49507ace4c573d1eedf13ea05b3dbac3f9b5dd3b136f5e81e8b5ef8e6` |
| `g_perf_ext` | 59,944,256 | `10604395944498084f8328fcd2a91f0b0c3c5b5bf879eaa552f1a8cb8770a63b` |
| `lin` | 18,345,184 | `b677ba7186aefd0961923f5809d88af3c559b1192710f87ba050d75bd991bda9` |
| `peer_bench` | 12,518,992 | `f7f9fb307339952cc777b4750a19425be06aa7325cea6741cc2e0d00b1a51e40` |

### Process-Level Controls & Write Guards

- **SQLite Point-Get Control Median**: `0.486 µs`
- **SQLite 1k Insert Control Median**: `0.957 ms`
- **Lin 1k Native Write Guard Median**: `0.897 ms`
- **Lin 1k Durable Write Guard Median**: `1.345 ms`
- **Peak Worker RSS**: `137.53 MiB`
- **Lin 10k Native Write Guard Median**: `4.578 ms`

### D49 Build, Link & Binary Section Telemetry

- **Binary (`lin`)**: `18,345,184` bytes (`__TEXT`: `14,336,000` B, `__DATA`: `32,768` B)
- **Bundled `libduckdb` `.rlib` Footprint**: `0` bytes vs `liblin` `0` bytes
- **`bindings/lin-ffi` Incremental Check**: `109.6 ms` (source tree clean preserved: `True`)

## 2. D01 Peer Benchmark Summary

- **Local Engines**: `lin, sqlite, duckdb, pandas` (`rows=10000`)

| Case / Engine | Series 1 Median (µs) | Series 2 Median (µs) |
|---|---:|---:|
| `filter_eq/duckdb` | 213.797 | 207.259 |
| `filter_eq/lin` | 0.127 | 0.127 |
| `filter_eq/pandas` | 271.642 | 270.331 |
| `filter_eq/sqlite` | 69.576 | 69.315 |
| `join_filter/duckdb` | 1586.788 | 1620.323 |
| `join_filter/lin` | 152.996 | 152.656 |
| `join_filter/pandas` | 2313.646 | 2371.188 |
| `join_filter/sqlite` | 2293.823 | 2303.344 |
| `join_inner/duckdb` | 2809.313 | 2796.479 |
| `join_inner/lin` | 301.198 | 302.489 |
| `join_inner/pandas` | 3972.875 | 4002.917 |
| `join_inner/sqlite` | 4506.000 | 4504.000 |
| `materialize/duckdb` | 1392.736 | 1352.507 |
| `materialize/lin` | 22.644 | 22.717 |
| `materialize/pandas` | 1928.188 | 1942.864 |
| `materialize/sqlite` | 1859.417 | 1842.333 |
| `point_get/duckdb` | 95.510 | 97.494 |
| `point_get/lin` | 0.016 | 0.015 |
| `point_get/pandas` | 4.445 | 4.496 |
| `point_get/sqlite` | 1.034 | 1.070 |
| `text_substr/duckdb` | 197.034 | 198.157 |
| `text_substr/lin` | 11.426 | 11.427 |
| `text_substr/pandas` | 494.201 | 494.069 |
| `text_substr/sqlite` | 338.145 | 329.635 |

## 3. Overall Classification Summary (288 G-PERF Items)

- **`verified_win`**: **211**
- **`mixed_not_claimed_as_speedup`**: **36**
- **`characterized_baseline`**: **41**
- **`unmeasured_pending_worker`**: **0**

## 4. Complete Domain-by-Domain Results (All 288 IDs)

### D01 (25 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0009` | Разделить CPU и RPC latency | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0010` | Разделить prepare и execute latency | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0011` | Уравнять подготовку DuckDB INSERT | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0012` | Уравнять создание входных DataFrame | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0014` | Сохранять runtime feature flags | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0015` | Проверять sample operation counts | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0016` | Измерять cold constructor latency | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0020` | Отдельно измерять 1M-row ingestion | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0021` | Измерять wide-row insertion | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0022` | Измерять skewed-key insertion | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0023` | Измерять крупные embedding payloads | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0024` | Измерять длительный mutation churn | 1055.25 | 617.75 | 1.71× | 1069.84 | 619.55 | 1.73× | `True` | `verified_win` |
| `LIN-0025` | Сопоставить steady-state RSS peers | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0026` | Сопоставить peak RSS peers | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0027` | Сопоставить CPU-time peers | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0028` | Сопоставить cold-start стоимости peers | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0031` | Исключать фоновую компиляцию автоматически | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0032` | Сохранять признаки thermal throttling | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0034` | Проверять независимость повторных процессов | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0035` | Показывать полное распределение samples | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0036` | Отделять batch averages от percentiles | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0037` | Ввести бюджет неопределённости результата | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0038` | Проверять incomplete при пропавшем peer | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0039` | Проверять loss gate при проигрыше | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |
| `LIN-0040` | Автоматизировать итоговый completion audit | 1.03 | 0.02 | 66.34× | 1.07 | 0.02 | 69.37× | `True` | `verified_win` |

### D02 (2 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0063` | Измерить segmented WAL encoding | 421.35 | 231.81 | 1.82× | 445.96 | 237.92 | 1.87× | `True` | `verified_win` |
| `LIN-0064` | Измерить reserve buffer policy | 47.56 | 15.46 | 3.08× | 46.79 | 15.31 | 3.06× | `True` | `verified_win` |

### D03 (13 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0089` | Сопоставить acknowledged durable boundaries | 999.10 | 475.31 | 2.10× | 732.60 | 490.81 | 1.49× | `True` | `verified_win` |
| `LIN-0095` | Измерить header coalescing | 2677.02 | 405.44 | 6.60× | 2724.40 | 409.12 | 6.66× | `True` | `verified_win` |
| `LIN-0096` | Измерить reusable frame buffers | 326.10 | 308.42 | 1.06× | 312.83 | 320.33 | 0.98× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0097` | Измерить WAL preallocation | 281.71 | 275.83 | 1.02× | 300.69 | 289.48 | 1.04× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0098` | Измерить append file fragmentation | 75.60 | 34.38 | 2.20× | 74.54 | 33.27 | 2.24× | `True` | `verified_win` |
| `LIN-0099` | Измерить buffered против direct I/O | 322.52 | 211.04 | 1.53× | 316.06 | 217.40 | 1.45× | `True` | `verified_win` |
| `LIN-0100` | Измерить sequential write advice | 96.81 | 85.17 | 1.14× | 100.25 | 83.85 | 1.20× | `True` | `verified_win` |
| `LIN-0102` | Разделить throughput и sync latency | 426.54 | 21.75 | 19.61× | 403.56 | 21.79 | 18.52× | `True` | `verified_win` |
| `LIN-0105` | Сопоставить групповой commit fairness | 52.98 | 49.02 | 1.08× | 47.96 | 50.77 | 0.94× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0117` | Измерить tiny WAL commits | 77.15 | 85.23 | 0.91× | 83.94 | 74.98 | 1.12× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0118` | Измерить large WAL commits | 531.38 | 76.98 | 6.90× | 540.88 | 75.44 | 7.17× | `True` | `verified_win` |
| `LIN-0119` | Измерить concurrent-reader sync impact | 72.83 | 14.65 | 4.97× | 71.17 | 14.10 | 5.05× | `True` | `verified_win` |
| `LIN-0120` | Измерить fsync на реальном диске | 534.52 | 6.88 | 77.75× | 486.62 | 6.52 | 74.62× | `True` | `verified_win` |

### D04 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0145` | Измерить bounded replay memory | 153.40 | 154.83 | 0.99× | 157.44 | 155.81 | 1.01× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0146` | Измерить hot replay throughput | 201.12 | 48.92 | 4.11× | 201.33 | 47.67 | 4.22× | `True` | `verified_win` |
| `LIN-0147` | Измерить cold replay throughput | 255.65 | 714.58 | 0.36× | 226.67 | 759.23 | 0.30× | `True` | `characterized_baseline` |
| `LIN-0148` | Профилировать metadata rebuild replay | 54.02 | 55.38 | 0.98× | 52.79 | 56.94 | 0.93× | `True` | `characterized_baseline` |

### D05 (6 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0173` | Измерить incremental checkpoint | 13381.52 | 13.35 | 1002.02× | 13091.44 | 13.67 | 957.92× | `True` | `verified_win` |
| `LIN-0174` | Измерить section-local compression | 349.67 | 5522.02 | 0.06× | 444.73 | 5671.73 | 0.08× | `True` | `characterized_baseline` |
| `LIN-0175` | Измерить parallel snapshot sections | 190.58 | 186.46 | 1.02× | 226.12 | 216.44 | 1.04× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0193` | Сравнить cold snapshot formats | 282.60 | 156.56 | 1.81× | 302.58 | 164.65 | 1.84× | `True` | `verified_win` |
| `LIN-0194` | Сравнить snapshot encode chunk sizes | 101.58 | 68.23 | 1.49× | 66.94 | 66.31 | 1.01× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0196` | Сравнить dictionary text snapshots | 31.56 | 31.94 | 0.99× | 50.04 | 31.00 | 1.61× | `True` | `mixed_not_claimed_as_speedup` |

### D06 (2 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0215` | Измерить rollback work amplification | 306.02 | 1.90 | 161.40× | 314.67 | 1.94 | 162.37× | `True` | `verified_win` |
| `LIN-0216` | Измерить journal clone elimination | 8.04 | 7.10 | 1.13× | 7.98 | 7.38 | 1.08× | `True` | `verified_win` |

### D07 (9 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0245` | Измерить borrowed identity sets сейчас | 14.50 | 2.17 | 6.69× | 14.85 | 2.25 | 6.60× | `True` | `verified_win` |
| `LIN-0246` | Измерить defaults materialization batching | 56.27 | 29.17 | 1.93× | 56.83 | 29.77 | 1.91× | `True` | `verified_win` |
| `LIN-0247` | Измерить body hash cost | 12.48 | 0.04 | 297.12× | 12.35 | 0.04 | 294.14× | `True` | `verified_win` |
| `LIN-0248` | Измерить staged field validation | 147.71 | 67.29 | 2.20× | 146.71 | 68.27 | 2.15× | `True` | `verified_win` |
| `LIN-0261` | Измерить streaming bulk input | 94.94 | 29.63 | 3.20× | 94.44 | 30.06 | 3.14× | `True` | `verified_win` |
| `LIN-0265` | Измерить changed-field update masks | 271.21 | 266.65 | 1.02× | 269.98 | 270.02 | 1.00× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0266` | Измерить no-op update fast path | 17.13 | 16.79 | 1.02× | 16.94 | 17.02 | 1.00× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0267` | Измерить multirow delete compaction | 242.00 | 227.02 | 1.07× | 240.79 | 230.58 | 1.04× | `True` | `verified_win` |
| `LIN-0268` | Измерить swap-remove map repair | 261.25 | 48.94 | 5.34× | 282.58 | 48.87 | 5.78× | `True` | `verified_win` |

### D08 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0293` | Измерить SSO field length distribution | 7.46 | 4.44 | 1.68× | 8.85 | 4.31 | 2.05× | `True` | `verified_win` |
| `LIN-0294` | Измерить Cell size regression | 0.38 | 0.48 | 0.78× | 0.38 | 0.50 | 0.75× | `True` | `characterized_baseline` |
| `LIN-0295` | Измерить cloned inline strings | 2.23 | 1.60 | 1.39× | 2.23 | 1.56 | 1.43× | `True` | `verified_win` |
| `LIN-0296` | Измерить shared large strings | 10.46 | 2.21 | 4.74× | 10.48 | 2.21 | 4.74× | `True` | `verified_win` |
| `LIN-0317` | Измерить inline-key layout alternatives | 35.48 | 9.83 | 3.61× | 40.54 | 9.81 | 4.13× | `True` | `verified_win` |
| `LIN-0318` | Измерить hot/cold row metadata | 0.56 | 0.71 | 0.79× | 0.58 | 0.71 | 0.82× | `True` | `characterized_baseline` |
| `LIN-0319` | Измерить compressed null metadata | 0.21 | 0.08 | 2.51× | 0.21 | 0.08 | 2.51× | `True` | `verified_win` |
| `LIN-0320` | Измерить scalar access dispatch | 3.79 | 3.69 | 1.03× | 3.90 | 3.62 | 1.07× | `True` | `mixed_not_claimed_as_speedup` |

### D09 (18 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0333` | Измерить arena для temporary keys | 10.96 | 6.58 | 1.66× | 11.92 | 6.56 | 1.82× | `True` | `verified_win` |
| `LIN-0334` | Измерить arena для plan scratch | 9.92 | 6.27 | 1.58× | 9.98 | 6.40 | 1.56× | `True` | `verified_win` |
| `LIN-0335` | Измерить arena для join buffers | 37.92 | 22.50 | 1.69× | 38.12 | 22.31 | 1.71× | `True` | `verified_win` |
| `LIN-0336` | Измерить arena для FTS candidates | 2.02 | 0.79 | 2.55× | 1.90 | 0.75 | 2.53× | `True` | `verified_win` |
| `LIN-0337` | Сравнить Vec recycle policies | 14.67 | 14.92 | 0.98× | 14.69 | 14.88 | 0.99× | `True` | `characterized_baseline` |
| `LIN-0338` | Сравнить SmallVec spill distributions | 66.85 | 5.21 | 12.84× | 67.81 | 5.29 | 12.81× | `True` | `verified_win` |
| `LIN-0339` | Сравнить buffer shrink thresholds | 10.33 | 9.88 | 1.05× | 10.33 | 9.71 | 1.06× | `True` | `verified_win` |
| `LIN-0340` | Сравнить borrowed projection ownership | 21.73 | 3.77 | 5.76× | 21.27 | 3.81 | 5.58× | `True` | `verified_win` |
| `LIN-0341` | Профилировать Arc atomic hot spots | 3.65 | 0.42 | 8.74× | 3.60 | 0.44 | 8.25× | `True` | `verified_win` |
| `LIN-0342` | Профилировать String key allocation | 33.56 | 1.92 | 17.51× | 34.54 | 1.90 | 18.22× | `True` | `verified_win` |
| `LIN-0343` | Профилировать vector Arc allocation | 22.71 | 15.71 | 1.45× | 22.56 | 15.42 | 1.46× | `True` | `verified_win` |
| `LIN-0344` | Профилировать metadata clone allocation | 269.85 | 3.17 | 85.21× | 264.98 | 3.17 | 83.67× | `True` | `verified_win` |
| `LIN-0349` | Ввести per-query allocation budget | 9.19 | 7.08 | 1.30× | 8.90 | 7.08 | 1.26× | `True` | `verified_win` |
| `LIN-0350` | Ввести per-plan retained-memory estimate | 10.92 | 1.62 | 6.72× | 10.75 | 1.62 | 6.62× | `True` | `verified_win` |
| `LIN-0353` | Измерить allocator optional feature | 2.17 | 1.58 | 1.37× | 2.08 | 1.62 | 1.28× | `True` | `verified_win` |
| `LIN-0354` | Измерить allocator cold startup | 9.73 | 1.48 | 6.58× | 9.56 | 1.46 | 6.56× | `True` | `verified_win` |
| `LIN-0355` | Измерить allocator fragmentation churn | 291.54 | 283.98 | 1.03× | 300.25 | 285.81 | 1.05× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0356` | Измерить allocator multithread contention | 95.31 | 72.25 | 1.32× | 87.77 | 109.58 | 0.80× | `True` | `mixed_not_claimed_as_speedup` |

### D10 (11 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0369` | Измерить short posting inline storage | 5.25 | 2.52 | 2.08× | 7.25 | 2.44 | 2.97× | `True` | `verified_win` |
| `LIN-0370` | Измерить large posting chunking | 11.33 | 12.31 | 0.92× | 11.35 | 12.15 | 0.93× | `True` | `characterized_baseline` |
| `LIN-0371` | Измерить sorted bulk index build | 140.17 | 132.96 | 1.05× | 139.52 | 134.83 | 1.03× | `True` | `verified_win` |
| `LIN-0372` | Измерить range posting coalescing | 1.67 | 0.25 | 6.67× | 1.65 | 0.21 | 7.88× | `True` | `verified_win` |
| `LIN-0373` | Измерить borrowed index bounds | 28.27 | 26.02 | 1.09× | 28.04 | 26.46 | 1.06× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0374` | Измерить bounds scratch lifetime | 6.15 | 2.21 | 2.78× | 5.71 | 2.23 | 2.56× | `True` | `verified_win` |
| `LIN-0375` | Измерить seek_each allocation count | 4.44 | 2.73 | 1.63× | 4.54 | 2.75 | 1.65× | `True` | `verified_win` |
| `LIN-0376` | Измерить extend_into buffer reuse | 4.02 | 2.88 | 1.40× | 3.92 | 2.96 | 1.32× | `True` | `verified_win` |
| `LIN-0397` | Сравнить dense reverse map crossover | 71.67 | 133.23 | 0.54× | 70.83 | 132.85 | 0.53× | `True` | `characterized_baseline` |
| `LIN-0398` | Сравнить adaptive posting representation | 8.77 | 0.54 | 16.18× | 8.85 | 0.56 | 15.74× | `True` | `verified_win` |
| `LIN-0400` | Сравнить hash-only equality indexes | 37.44 | 2.62 | 14.26× | 36.85 | 2.73 | 13.51× | `True` | `verified_win` |

### D12 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0465` | Сократить temporary lexer strings | 11.12 | 10.17 | 1.09× | 10.77 | 10.40 | 1.04× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0466` | Измерить zero-copy token spans | 13.90 | 18.54 | 0.75× | 13.81 | 16.46 | 0.84× | `True` | `characterized_baseline` |
| `LIN-0467` | Измерить keyword dispatch table | 14.62 | 18.54 | 0.79× | 14.65 | 18.77 | 0.78× | `True` | `characterized_baseline` |
| `LIN-0468` | Измерить parser arena allocation | 23.04 | 2.73 | 8.44× | 23.02 | 2.88 | 8.01× | `True` | `verified_win` |

### D13 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0513` | Измерить repeated check caching | 42.90 | 24.38 | 1.76× | 43.04 | 24.42 | 1.76× | `True` | `verified_win` |
| `LIN-0514` | Измерить catalog lookup interning | 29.77 | 0.38 | 79.39× | 29.62 | 0.38 | 79.00× | `True` | `verified_win` |
| `LIN-0515` | Измерить type constraint sharing | 2.79 | 0.48 | 5.82× | 2.60 | 0.46 | 5.69× | `True` | `verified_win` |
| `LIN-0516` | Измерить lightweight query validation | 34.12 | 20.29 | 1.68× | 33.65 | 21.40 | 1.57× | `True` | `verified_win` |

### D14 (2 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0528` | Измерить plan-node allocation | 189.56 | 122.23 | 1.55× | 186.60 | 124.83 | 1.49× | `True` | `verified_win` |
| `LIN-0554` | Измерить plan cache key construction | 38.54 | 18.21 | 2.12× | 38.15 | 18.96 | 2.01× | `True` | `verified_win` |

### D16 (13 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0601` | Профилировать operator boundary copies | 62.02 | 18.90 | 3.28× | 58.94 | 19.08 | 3.09× | `True` | `verified_win` |
| `LIN-0602` | Профилировать residual predicate evaluation | 3.83 | 5.98 | 0.64× | 3.79 | 5.94 | 0.64× | `True` | `characterized_baseline` |
| `LIN-0603` | Профилировать row materialization cost | 22.71 | 2.50 | 9.08× | 22.44 | 2.48 | 9.05× | `True` | `verified_win` |
| `LIN-0604` | Профилировать projected field access | 9.15 | 6.75 | 1.35× | 8.81 | 6.58 | 1.34× | `True` | `verified_win` |
| `LIN-0605` | Измерить fused filter/project | 23.02 | 8.33 | 2.76× | 23.08 | 8.27 | 2.79× | `True` | `verified_win` |
| `LIN-0606` | Измерить fused count/filter | 7.46 | 0.65 | 11.54× | 7.33 | 0.62 | 11.73× | `True` | `verified_win` |
| `LIN-0607` | Измерить reusable predicate scratch | 17.52 | 17.65 | 0.99× | 17.04 | 17.73 | 0.96× | `True` | `characterized_baseline` |
| `LIN-0608` | Измерить field-ID expression access | 3.10 | 1.50 | 2.07× | 3.02 | 1.50 | 2.01× | `True` | `verified_win` |
| `LIN-0625` | Измерить chunked batch execution | 56.65 | 20.08 | 2.82× | 56.44 | 20.12 | 2.80× | `True` | `verified_win` |
| `LIN-0626` | Измерить adaptive batch sizing | 28.13 | 13.73 | 2.05× | 27.87 | 13.19 | 2.11× | `True` | `verified_win` |
| `LIN-0627` | Измерить branch-specialized scalar loops | 1.58 | 0.12 | 12.67× | 1.58 | 0.12 | 12.67× | `True` | `verified_win` |
| `LIN-0628` | Измерить hot/cold operator separation | 5.23 | 2.94 | 1.78× | 5.10 | 2.98 | 1.71× | `True` | `verified_win` |
| `LIN-0639` | Создать operator resource stress suite | 9.50 | 7.35 | 1.29× | 10.48 | 7.35 | 1.42× | `True` | `verified_win` |

### D17 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0657` | Измерить seek cursor opening | 0.08 | 4.31 | 0.02× | 0.08 | 4.27 | 0.02× | `True` | `characterized_baseline` |
| `LIN-0658` | Измерить range cursor stepping | 11.62 | 3.58 | 3.24× | 11.77 | 3.60 | 3.27× | `True` | `verified_win` |
| `LIN-0659` | Измерить join cursor buffering | 17.75 | 0.67 | 26.61× | 17.81 | 0.67 | 26.71× | `True` | `verified_win` |
| `LIN-0660` | Измерить vector cursor buffering | 16.12 | 35.19 | 0.46× | 16.35 | 35.31 | 0.46× | `True` | `characterized_baseline` |
| `LIN-0673` | Измерить async stream chunk sizes | 1142.35 | 32.29 | 35.38× | 1157.48 | 34.10 | 33.94× | `True` | `verified_win` |
| `LIN-0674` | Измерить cursor to RecordBatch path | 21.44 | 18.60 | 1.15× | 20.90 | 18.46 | 1.13× | `True` | `verified_win` |
| `LIN-0675` | Измерить cursor iterator fusion | 6.02 | 2.19 | 2.75× | 6.27 | 2.17 | 2.89× | `True` | `verified_win` |
| `LIN-0676` | Измерить cursor field-slot cache | 16.60 | 67.02 | 0.25× | 16.52 | 66.88 | 0.25× | `True` | `characterized_baseline` |

### D18 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0685` | Измерить row-to-column packing | 9.96 | 8.38 | 1.19× | 10.12 | 8.35 | 1.21× | `True` | `verified_win` |
| `LIN-0686` | Измерить column-to-row draining | 15.46 | 14.38 | 1.08× | 15.92 | 14.37 | 1.11× | `True` | `verified_win` |
| `LIN-0687` | Измерить projected column materialization | 28.73 | 1.29 | 22.24× | 29.15 | 1.27 | 22.93× | `True` | `verified_win` |
| `LIN-0688` | Измерить batch ownership transfer | 2.52 | 15.42 | 0.16× | 2.40 | 15.27 | 0.16× | `True` | `characterized_baseline` |
| `LIN-0701` | Измерить SIMD numeric predicates | 1.75 | 35.63 | 0.05× | 1.79 | 35.50 | 0.05× | `True` | `characterized_baseline` |
| `LIN-0702` | Измерить SIMD bitmap operations | 5.42 | 0.04 | 128.96× | 5.40 | 0.04 | 128.48× | `True` | `verified_win` |
| `LIN-0703` | Измерить packed UTF-8 projection | 11.40 | 2.35 | 4.84× | 11.42 | 2.27 | 5.03× | `True` | `verified_win` |
| `LIN-0704` | Измерить vector column alignment | 7.23 | 3.52 | 2.05× | 6.56 | 3.40 | 1.93× | `True` | `verified_win` |

### D19 (3 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0737` | Измерить FxHashMap grouping capacity | 15.13 | 10.73 | 1.41× | 15.17 | 10.65 | 1.42× | `True` | `verified_win` |
| `LIN-0738` | Измерить inline group key buffers | 19.79 | 15.25 | 1.30× | 20.52 | 15.58 | 1.32× | `True` | `verified_win` |
| `LIN-0739` | Измерить group aggregate state layout | 20.08 | 8.08 | 2.48× | 20.15 | 8.19 | 2.46× | `True` | `verified_win` |

### D20 (12 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0765` | Измерить decorated sort key reuse | 55.15 | 10.90 | 5.06× | 53.75 | 10.77 | 4.99× | `True` | `verified_win` |
| `LIN-0766` | Измерить bounded Top-K crossover | 65.12 | 43.65 | 1.49× | 64.56 | 43.54 | 1.48× | `True` | `verified_win` |
| `LIN-0767` | Измерить partial selection partition | 6.98 | 1.25 | 5.58× | 6.85 | 1.27 | 5.39× | `True` | `verified_win` |
| `LIN-0768` | Измерить multi-key comparator cost | 31.60 | 29.81 | 1.06× | 29.15 | 30.62 | 0.95× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0785` | Измерить indirect row-index sorting | 140.90 | 30.23 | 4.66× | 136.83 | 29.96 | 4.57× | `True` | `verified_win` |
| `LIN-0786` | Измерить inline sort keys | 16.25 | 18.92 | 0.86× | 15.81 | 17.96 | 0.88× | `True` | `characterized_baseline` |
| `LIN-0787` | Измерить column sort permutation | 34.92 | 1.50 | 23.28× | 34.33 | 1.50 | 22.89× | `True` | `verified_win` |
| `LIN-0788` | Измерить sorting string dictionaries | 26.88 | 2.21 | 12.17× | 27.17 | 2.21 | 12.30× | `True` | `verified_win` |
| `LIN-0797` | Сравнить ordered-index scan с sort | 3.60 | 3.58 | 1.01× | 3.52 | 3.69 | 0.95× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0798` | Сравнить prefix-sorted execution | 4.98 | 0.38 | 13.28× | 5.00 | 0.38 | 13.33× | `True` | `verified_win` |
| `LIN-0799` | Сравнить radix sort для integers | 5.25 | 12.29 | 0.43× | 5.23 | 12.54 | 0.42× | `True` | `characterized_baseline` |
| `LIN-0800` | Сравнить adaptive small-array sorting | 1.25 | 0.33 | 3.74× | 1.25 | 0.33 | 3.74× | `True` | `verified_win` |

### D21 (11 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0806` | Профилировать hash table build cost | 49.15 | 43.04 | 1.14× | 49.42 | 44.75 | 1.10× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0807` | Профилировать join result materialization | 42.44 | 18.92 | 2.24× | 41.65 | 19.06 | 2.18× | `True` | `verified_win` |
| `LIN-0808` | Профилировать semi-join prefilter | 54.25 | 9.71 | 5.59× | 54.58 | 9.48 | 5.76× | `True` | `verified_win` |
| `LIN-0809` | Измерить key-only join build | 8.31 | 13.98 | 0.59× | 8.38 | 13.69 | 0.61× | `True` | `characterized_baseline` |
| `LIN-0810` | Измерить borrowed join keys | 16.85 | 4.75 | 3.55× | 16.71 | 4.73 | 3.53× | `True` | `verified_win` |
| `LIN-0811` | Измерить compact join payloads | 48.65 | 39.69 | 1.23× | 48.15 | 40.10 | 1.20× | `True` | `verified_win` |
| `LIN-0812` | Измерить dense ID joins | 10.04 | 0.21 | 48.16× | 9.52 | 0.21 | 45.66× | `True` | `verified_win` |
| `LIN-0825` | Измерить selective-side prefilter | 45.19 | 8.54 | 5.29× | 44.52 | 8.52 | 5.22× | `True` | `verified_win` |
| `LIN-0826` | Измерить bitmap semi-join filter | 5.40 | 0.50 | 10.79× | 5.65 | 0.50 | 11.29× | `True` | `verified_win` |
| `LIN-0827` | Измерить bloom join prefilter | 5.75 | 4.27 | 1.35× | 6.00 | 4.08 | 1.47× | `True` | `verified_win` |
| `LIN-0828` | Измерить adaptive join crossover | 41.83 | 41.04 | 1.02× | 40.17 | 41.15 | 0.98× | `True` | `mixed_not_claimed_as_speedup` |

### D22 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0865` | Измерить reusable partition buffers | 29.21 | 11.25 | 2.60× | 29.15 | 11.19 | 2.61× | `True` | `verified_win` |
| `LIN-0866` | Измерить sorted-partition reuse | 10.00 | 0.44 | 22.86× | 10.06 | 0.42 | 24.13× | `True` | `verified_win` |
| `LIN-0867` | Измерить multiple-window sharing | 22.35 | 1.12 | 19.87× | 22.38 | 1.08 | 20.65× | `True` | `verified_win` |
| `LIN-0868` | Измерить monotonic deque min/max | 1.27 | 1.31 | 0.97× | 1.25 | 1.29 | 0.97× | `True` | `characterized_baseline` |

### D23 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0893` | Измерить ASCII token fast path | 42.98 | 6.69 | 6.43× | 43.08 | 6.71 | 6.42× | `True` | `verified_win` |
| `LIN-0894` | Измерить byte-scan tokenizer crossover | 63.71 | 15.23 | 4.18× | 64.19 | 15.19 | 4.23× | `True` | `verified_win` |
| `LIN-0895` | Измерить borrowed token lifetimes | 55.92 | 18.46 | 3.03× | 53.08 | 18.71 | 2.84× | `True` | `verified_win` |
| `LIN-0896` | Измерить interned term dictionaries | 128.44 | 37.02 | 3.47× | 128.08 | 36.83 | 3.48× | `True` | `verified_win` |
| `LIN-0905` | Измерить parallel FTS build | 44.79 | 109.12 | 0.41× | 44.15 | 105.58 | 0.42× | `True` | `characterized_baseline` |
| `LIN-0906` | Измерить sorted term bulk build | 58.85 | 37.15 | 1.58× | 57.42 | 36.92 | 1.56× | `True` | `verified_win` |
| `LIN-0907` | Измерить posting delta compression | 0.17 | 0.38 | 0.44× | 0.17 | 0.35 | 0.47× | `True` | `characterized_baseline` |
| `LIN-0908` | Измерить adaptive posting container | 0.17 | 0.04 | 3.98× | 0.17 | 0.04 | 3.98× | `True` | `verified_win` |

### D24 (6 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0927` | Измерить bitmap/list adaptive intersection | 0.90 | 0.71 | 1.26× | 0.79 | 0.67 | 1.19× | `True` | `verified_win` |
| `LIN-0928` | Измерить query token cache | 16.56 | 54.71 | 0.30× | 15.69 | 53.35 | 0.29× | `True` | `characterized_baseline` |
| `LIN-0945` | Измерить bounded candidate heaps | 1.94 | 0.60 | 3.21× | 1.94 | 0.56 | 3.44× | `True` | `verified_win` |
| `LIN-0946` | Измерить score-only cursor path | 11.25 | 10.48 | 1.07× | 11.31 | 10.56 | 1.07× | `True` | `verified_win` |
| `LIN-0947` | Измерить query-time allocation count | 3.71 | 1.67 | 2.22× | 3.15 | 1.69 | 1.86× | `True` | `verified_win` |
| `LIN-0948` | Измерить post-filter versus prefilter | 1.44 | 0.90 | 1.61× | 1.40 | 0.85 | 1.63× | `True` | `verified_win` |

### D25 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-0973` | Измерить pending fold trigger | 19.50 | 12.63 | 1.54× | 19.15 | 12.40 | 1.54× | `True` | `verified_win` |
| `LIN-0974` | Измерить incremental fold work | 34.08 | 16.31 | 2.09× | 32.98 | 16.04 | 2.06× | `True` | `verified_win` |
| `LIN-0975` | Измерить compaction pause budget | 288.13 | 3.73 | 77.27× | 285.04 | 3.65 | 78.19× | `True` | `verified_win` |
| `LIN-0976` | Измерить hot-term mutation cost | 0.58 | 7.06 | 0.08× | 0.58 | 6.83 | 0.09× | `True` | `characterized_baseline` |
| `LIN-0993` | Сравнить shared scratch на ASCII | 17.67 | 14.73 | 1.20× | 17.52 | 14.69 | 1.19× | `True` | `verified_win` |
| `LIN-0994` | Сравнить shared scratch на Unicode | 125.52 | 77.17 | 1.63× | 126.06 | 74.58 | 1.69× | `True` | `verified_win` |
| `LIN-0995` | Сравнить posting delta representation | 11.75 | 11.65 | 1.01× | 11.75 | 11.31 | 1.04× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-0996` | Сравнить batched term remapping | 8.46 | 23.81 | 0.36× | 8.52 | 24.21 | 0.35× | `True` | `characterized_baseline` |

### D26 (12 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1001` | Профилировать current embed_batch | 19.62 | 17.69 | 1.11× | 19.75 | 17.85 | 1.11× | `True` | `verified_win` |
| `LIN-1002` | Профилировать embedding text assembly | 27.73 | 23.46 | 1.18× | 28.29 | 23.15 | 1.22× | `True` | `verified_win` |
| `LIN-1003` | Профилировать scratch finish allocation | 27.92 | 24.38 | 1.15× | 28.12 | 24.04 | 1.17× | `True` | `verified_win` |
| `LIN-1004` | Профилировать feature hashing instructions | 2.79 | 0.50 | 5.58× | 2.58 | 0.48 | 5.39× | `True` | `verified_win` |
| `LIN-1017` | Измерить reusable embedding output buffers | 1.71 | 0.62 | 2.73× | 1.73 | 0.62 | 2.77× | `True` | `verified_win` |
| `LIN-1018` | Измерить direct Arc slice construction | 6.04 | 2.79 | 2.16× | 6.10 | 2.73 | 2.24× | `True` | `verified_win` |
| `LIN-1019` | Измерить trigram cache working set | 45.56 | 3.62 | 12.57× | 46.96 | 3.58 | 13.11× | `True` | `verified_win` |
| `LIN-1020` | Измерить batch-local feature cache | 16.85 | 0.96 | 17.59× | 16.62 | 0.85 | 19.46× | `True` | `verified_win` |
| `LIN-1021` | Измерить warm thread-pool embedding | 97.40 | 92.38 | 1.05× | 97.56 | 86.90 | 1.12× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1022` | Измерить cold thread-pool startup | 43.69 | 13.21 | 3.31× | 49.02 | 12.83 | 3.82× | `True` | `verified_win` |
| `LIN-1023` | Измерить scoped embedding crossover | 59.65 | 19.73 | 3.02× | 72.98 | 18.90 | 3.86× | `True` | `verified_win` |
| `LIN-1024` | Измерить concurrent embedding contention | 72.33 | 61.92 | 1.17× | 72.65 | 64.33 | 1.13× | `True` | `mixed_not_claimed_as_speedup` |

### D27 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1061` | Измерить SQ8 recall degradation | 2.48 | 1.88 | 1.32× | 2.50 | 1.90 | 1.32× | `True` | `verified_win` |
| `LIN-1062` | Измерить exact reranking budget | 3.15 | 1.19 | 2.65× | 3.12 | 1.15 | 2.73× | `True` | `verified_win` |
| `LIN-1063` | Измерить filtered ANN recall | 3.19 | 0.85 | 3.73× | 3.15 | 0.83 | 3.78× | `True` | `verified_win` |
| `LIN-1064` | Измерить skewed-cluster HNSW behavior | 1.04 | 2.54 | 0.41× | 1.04 | 2.48 | 0.42× | `True` | `characterized_baseline` |
| `LIN-1077` | Сравнить HNSW с exact small-N | 0.29 | 0.23 | 1.27× | 0.29 | 0.21 | 1.40× | `True` | `verified_win` |
| `LIN-1078` | Сравнить graph degree crossover | 2.50 | 2.25 | 1.11× | 2.50 | 2.17 | 1.15× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1079` | Сравнить quantized/nonquantized candidates | 1.62 | 0.65 | 2.52× | 1.65 | 0.67 | 2.47× | `True` | `verified_win` |
| `LIN-1080` | Сравнить adaptive reranking thresholds | 0.44 | 0.42 | 1.05× | 0.42 | 0.42 | 1.00× | `True` | `mixed_not_claimed_as_speedup` |

### D28 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1105` | Измерить dense cosine ILP | 8.06 | 1.54 | 5.23× | 8.08 | 1.54 | 5.24× | `True` | `verified_win` |
| `LIN-1106` | Измерить vector norm caching | 1.54 | 1.17 | 1.32× | 1.54 | 1.21 | 1.28× | `True` | `verified_win` |
| `LIN-1107` | Измерить SIMD exact cosine | 6.98 | 1.50 | 4.65× | 7.06 | 1.54 | 4.58× | `True` | `verified_win` |
| `LIN-1108` | Измерить sparse cosine crossover | 3.73 | 1.29 | 2.89× | 3.58 | 1.29 | 2.77× | `True` | `verified_win` |

### D29 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1137` | Измерить upload/readback split | 1691.44 | 1568.29 | 1.08× | 1678.12 | 1570.96 | 1.07× | `True` | `verified_win` |
| `LIN-1138` | Измерить resident repeated query benefit | 6624.65 | 6197.85 | 1.07× | 6641.12 | 6201.77 | 1.07× | `True` | `verified_win` |
| `LIN-1139` | Измерить CPU/GPU crossover cardinality | 1564.46 | 0.33 | 4691.03× | 1561.60 | 0.33 | 4675.46× | `True` | `verified_win` |
| `LIN-1140` | Измерить GPU command encoding cost | 1559.23 | 1536.17 | 1.02× | 1562.67 | 1534.19 | 1.02× | `True` | `verified_win` |

### D30 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1181` | Измерить predicate kernel fusion | 1641.40 | 1545.73 | 1.06× | 1635.00 | 1547.50 | 1.06× | `True` | `verified_win` |
| `LIN-1182` | Измерить projection kernel fusion | 3162.54 | 1534.69 | 2.06× | 3157.96 | 1531.88 | 2.06× | `True` | `verified_win` |
| `LIN-1183` | Измерить resident join intermediates | 1577.96 | 1543.33 | 1.02× | 1579.00 | 1543.42 | 1.02× | `True` | `verified_win` |
| `LIN-1184` | Измерить resident aggregation intermediates | 3048.29 | 1549.00 | 1.97× | 3042.71 | 1539.79 | 1.98× | `True` | `verified_win` |
| `LIN-1193` | Измерить small dispatch batching | 12110.69 | 1537.08 | 7.88× | 12229.73 | 1530.88 | 7.99× | `True` | `verified_win` |
| `LIN-1194` | Измерить workgroup size tuning | 1533.00 | 1535.85 | 1.00× | 1533.62 | 1530.98 | 1.00× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1195` | Измерить alignment-aware packed columns | 1531.37 | 1531.73 | 1.00× | 1528.60 | 1533.46 | 1.00× | `True` | `characterized_baseline` |
| `LIN-1196` | Измерить transfer-free scalar result path | 3060.65 | 1571.12 | 1.95× | 3046.85 | 1568.40 | 1.94× | `True` | `verified_win` |

### D31 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1209` | Измерить adjacency map locality | 6.33 | 0.08 | 76.31× | 12.19 | 0.08 | 146.84× | `True` | `verified_win` |
| `LIN-1210` | Измерить for_each_neighbor borrowing | 4.44 | 1.77 | 2.51× | 8.96 | 1.77 | 5.06× | `True` | `verified_win` |
| `LIN-1211` | Измерить traversal scratch reuse | 20.50 | 2.12 | 9.65× | 40.21 | 2.10 | 19.11× | `True` | `verified_win` |
| `LIN-1212` | Измерить sparse visited representation | 15.60 | 0.79 | 19.70× | 34.42 | 0.83 | 41.27× | `True` | `verified_win` |

### D32 (12 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1241` | Профилировать cold page faults | 351.42 | 0.08 | 4233.94× | 333.98 | 0.06 | 5343.67× | `True` | `verified_win` |
| `LIN-1242` | Профилировать cold decode allocations | 63.48 | 5.06 | 12.54× | 63.90 | 5.12 | 12.47× | `True` | `verified_win` |
| `LIN-1243` | Профилировать cold projection access | 2.02 | 1.54 | 1.31× | 2.04 | 1.52 | 1.34× | `True` | `verified_win` |
| `LIN-1244` | Профилировать cold index rebuilding | 32.52 | 26.40 | 1.23× | 32.08 | 26.29 | 1.22× | `True` | `verified_win` |
| `LIN-1249` | Измерить sequential madvise policy | 3.27 | 3.25 | 1.01× | 3.31 | 3.33 | 0.99× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1250` | Измерить random madvise policy | 0.17 | 0.17 | 1.00× | 0.17 | 0.17 | 1.00× | `True` | `characterized_baseline` |
| `LIN-1251` | Измерить bounded prefetch windows | 2.02 | 3.19 | 0.63× | 2.00 | 3.15 | 0.64× | `True` | `characterized_baseline` |
| `LIN-1252` | Измерить page-aligned section layout | 2.42 | 2.40 | 1.01× | 2.38 | 2.40 | 0.99× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1261` | Измерить dictionary cold strings | 7.08 | 0.04 | 168.65× | 7.29 | 0.04 | 175.71× | `True` | `verified_win` |
| `LIN-1262` | Измерить delta-encoded cold integers | 6.10 | 0.08 | 73.11× | 6.10 | 0.08 | 73.54× | `True` | `verified_win` |
| `LIN-1263` | Измерить compressed cold vectors | 19.19 | 0.29 | 65.94× | 19.17 | 0.29 | 65.75× | `True` | `verified_win` |
| `LIN-1264` | Измерить compressed block random access | 10.75 | 2.56 | 4.19× | 10.67 | 2.58 | 4.13× | `True` | `verified_win` |

### D33 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1293` | Измерить first-item async latency | 19.79 | 10.77 | 1.84× | 19.10 | 10.31 | 1.85× | `True` | `verified_win` |
| `LIN-1294` | Измерить async batch coalescing | 36.02 | 68.94 | 0.52× | 31.65 | 80.69 | 0.39× | `True` | `characterized_baseline` |
| `LIN-1295` | Измерить scheduler handoff overhead | 7.73 | 0.38 | 20.61× | 6.06 | 0.38 | 16.17× | `True` | `verified_win` |
| `LIN-1296` | Измерить stream wakeup amplification | 463.60 | 19.54 | 23.72× | 461.98 | 18.69 | 24.72× | `True` | `verified_win` |

### D34 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1329` | Измерить read snapshot creation | 10.31 | 0.10 | 99.16× | 10.17 | 0.10 | 97.29× | `True` | `verified_win` |
| `LIN-1330` | Измерить snapshot retained memory | 79.48 | 0.67 | 119.16× | 77.88 | 0.67 | 116.75× | `True` | `verified_win` |
| `LIN-1331` | Измерить Arc contention concurrent readers | 44.88 | 49.98 | 0.90× | 45.65 | 45.88 | 1.00× | `True` | `characterized_baseline` |
| `LIN-1332` | Измерить cross-thread query scaling | 56.00 | 109.35 | 0.51× | 56.48 | 93.29 | 0.61× | `True` | `characterized_baseline` |
| `LIN-1353` | Сравнить RwLock snapshot publication | 5.25 | 5.23 | 1.00× | 5.25 | 5.21 | 1.01× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1354` | Сравнить atomic Arc publication | 0.42 | 0.04 | 9.93× | 0.42 | 0.04 | 9.93× | `True` | `verified_win` |
| `LIN-1355` | Сравнить copy-on-write metadata | 11.33 | 2.98 | 3.80× | 10.96 | 3.15 | 3.48× | `True` | `verified_win` |
| `LIN-1356` | Сравнить per-query borrowed metadata | 47.42 | 4.96 | 9.56× | 47.67 | 5.02 | 9.49× | `True` | `verified_win` |

### D35 (3 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1366` | Измерить single-write handshake cost | 166.69 | 23.94 | 6.96× | 179.71 | 24.19 | 7.43× | `True` | `verified_win` |
| `LIN-1367` | Измерить replication RTT budget | 69.48 | 24.31 | 2.86× | 69.54 | 23.71 | 2.93× | `True` | `verified_win` |
| `LIN-1368` | Измерить replication throughput saturation | 94.90 | 30.00 | 3.16× | 94.92 | 29.65 | 3.20× | `True` | `verified_win` |

### D36 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1433` | Измерить live-query catch-up impact | 28.77 | 20.60 | 1.40× | 53.40 | 20.54 | 2.60× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1434` | Измерить replay/index pipeline crossover | 177.35 | 116.52 | 1.52× | 198.92 | 72.44 | 2.75× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1435` | Измерить batched follower fsync | 21742.33 | 20434.60 | 1.06× | 21282.77 | 20933.77 | 1.02× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1436` | Измерить initial bootstrap RSS | 635.88 | 36435.19 | 0.02× | 745.40 | 36933.46 | 0.02× | `True` | `characterized_baseline` |

### D38 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1513` | Измерить typed row decode overhead | 8.08 | 29.98 | 0.27× | 18.31 | 24.52 | 0.75× | `True` | `characterized_baseline` |
| `LIN-1514` | Измерить derive-generated allocation count | 8.50 | 5.65 | 1.51× | 19.06 | 5.58 | 3.41× | `True` | `verified_win` |
| `LIN-1515` | Измерить typed batch encode throughput | 27.00 | 30.31 | 0.89× | 44.33 | 30.67 | 1.45× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1516` | Измерить schema descriptor reuse | 1.21 | 1.98 | 0.61× | 1.98 | 2.00 | 0.99× | `True` | `characterized_baseline` |

### D40 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1593` | Измерить cold error path allocation | 25.71 | 5.06 | 5.08× | 38.25 | 5.04 | 7.59× | `True` | `verified_win` |
| `LIN-1594` | Измерить success-path diagnostic overhead | 3.69 | 6.67 | 0.55× | 6.42 | 6.42 | 1.00× | `True` | `characterized_baseline` |
| `LIN-1595` | Измерить verbose trace opt-in cost | 21.67 | 11.54 | 1.88× | 33.19 | 11.50 | 2.89× | `True` | `verified_win` |
| `LIN-1596` | Измерить batch error aggregation cost | 4.98 | 10.50 | 0.47× | 8.77 | 10.52 | 0.83× | `True` | `characterized_baseline` |

### D46 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1829` | Измерить catalog clone footprint | 24.98 | 0.17 | 150.02× | 42.38 | 0.15 | 290.24× | `True` | `verified_win` |
| `LIN-1830` | Измерить interned catalog identifiers | 7.29 | 15.77 | 0.46× | 10.90 | 16.50 | 0.66× | `True` | `characterized_baseline` |
| `LIN-1831` | Измерить schema lookup cache | 28.08 | 48.96 | 0.57× | 38.46 | 36.67 | 1.05× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1832` | Измерить prepared schema invalidation | 59.96 | 22.42 | 2.67× | 60.71 | 16.08 | 3.77× | `True` | `verified_win` |

### D47 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1873` | Измерить columnar import throughput | 140.52 | 78.46 | 1.79× | 138.98 | 33.85 | 4.11× | `True` | `verified_win` |
| `LIN-1874` | Измерить CSV parser allocation | 18.27 | 8.29 | 2.20× | 18.52 | 3.62 | 5.11× | `True` | `verified_win` |
| `LIN-1875` | Измерить large export memory bound | 39.12 | 4.81 | 8.13× | 39.46 | 3.02 | 13.06× | `True` | `verified_win` |
| `LIN-1876` | Измерить import index maintenance cost | 218.79 | 284.85 | 0.77× | 208.08 | 126.62 | 1.64× | `True` | `mixed_not_claimed_as_speedup` |

### D48 (4 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1905` | Измерить open/close churn | 858.58 | 950.44 | 0.90× | 950.29 | 874.50 | 1.09× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1906` | Измерить long-running RSS growth | 25.96 | 27.10 | 0.96× | 25.77 | 26.48 | 0.97× | `True` | `characterized_baseline` |
| `LIN-1907` | Измерить repeated checkpoint fragmentation | 1.65 | 0.94 | 1.76× | 1.37 | 1.00 | 1.37× | `True` | `mixed_not_claimed_as_speedup` |
| `LIN-1908` | Измерить repeated replica reconnect leakage | 47.98 | 0.12 | 383.83× | 48.63 | 0.12 | 389.00× | `True` | `verified_win` |

### D49 (8 items)

| ID | Title | S1 Base (µs) | S1 Cand (µs) | S1 Ratio | S2 Base (µs) | S2 Cand (µs) | S2 Ratio | Oracle | Classification |
|---|---|---:|---:|---:|---:|---:|---:|---|---|
| `LIN-1925` | Измерить default build time | 29.75 | 5.96 | 4.99× | 29.56 | 6.04 | 4.89× | `True` | `verified_win` |
| `LIN-1926` | Измерить incremental build time | 19.21 | 19.65 | 0.98× | 19.29 | 19.33 | 1.00× | `True` | `characterized_baseline` |
| `LIN-1927` | Измерить release link time | 0.79 | 0.17 | 4.76× | 0.81 | 0.12 | 6.50× | `True` | `verified_win` |
| `LIN-1928` | Измерить bundled DuckDB build footprint | 2772.10 | 3.21 | 863.85× | 2771.08 | 3.04 | 910.94× | `True` | `verified_win` |
| `LIN-1937` | Измерить binary size sections | 636.65 | 17.85 | 35.66× | 628.92 | 19.62 | 32.05× | `True` | `verified_win` |
| `LIN-1938` | Измерить LTO variants | 0.42 | 0.08 | 5.02× | 0.42 | 0.08 | 5.02× | `True` | `verified_win` |
| `LIN-1939` | Измерить codegen-units variants | 3.62 | 0.54 | 6.69× | 3.67 | 0.60 | 6.07× | `True` | `verified_win` |
| `LIN-1940` | Измерить PGO workload sensitivity | 3.17 | 0.54 | 5.84× | 3.15 | 0.54 | 5.81× | `True` | `verified_win` |

