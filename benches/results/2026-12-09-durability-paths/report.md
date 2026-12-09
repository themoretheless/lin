# Durability paths: LSM-FTS manifest commit, catalog replay, WAL AEAD, quorum

2026-12-09, `main` at `7fd14cf11` plus the uncommitted durability hardening
(`src/fts_engine.rs`, `src/store/checkpoint.rs`, `CHANGELOG.md`) and the new
[`benches/durability.rs`](../../../benches/durability.rs) (sha256 in `raw/source-sha256.txt`).
Apple M4 Max, 16 cores, macOS 27.3. All runs go through the airbug tooling:
`cargo-airbug-bench 0.8.0`, worker `airbug-bench 0.11.0`, `run.json` schema 1.
The host carried foreign load through the session (1-min averages 6–24 on 16 cores,
`raw/airbug-load.log`, `raw/compare-load.log`), so absolute values are upper bounds; the paired
intervals and the within-process sync comparison are the readable quantities.

## Protocol

1. **Suite experiment, current code** — 20 cases in five groups, 6 independent sequential processes,
   8 samples per case per process:

   ```sh
   cargo airbug-bench bench --target lin/durability -o raw/airbug-with-sync-6x \
     --repetitions 6 -- --profile quick
   ```

   The target is registered in `[package.metadata.airbug_bench]`; the binary uses
   `airbug_bench::Suite::main`, so the CLI drives the normal `--json` worker protocol, writes the
   experiment tree and produces `report.html`.

2. **A/B of the manifest syncs** — two prebuilt binaries from the same tree, one with the two
   `sync_dir_checked` calls in `LsmCore::save_manifest` and one with them removed
   (the exact edit is `raw/probes/no-dir-sync-arm.patch`; binaries `bin-with-sync` /
   `bin-no-sync`, sha256 recorded by the runner in `run.json`), run as 10 balanced process pairs
   in one session:

   ```sh
   cargo airbug-bench run --plan raw/ab-plan.json -o raw/ab-paired-10
   cargo airbug-bench compare raw/ab-paired-10 --threshold 5
   ```

   Paired median of process-pair ratios, exact median interval, Bonferroni correction over the 9
   cases. Removing the syncs is a measurement arm, not a production candidate.

3. **CI sweep** — the repo's `compare` exclusion set, 71 case rows, run through
   `cargo bench --output` exactly as `scripts/ci-bench.sh` does (the script itself is blocked by
   the file sandbox's `/dev/fd` refusal), then `scripts/check-bench-budget.py`.

Effect proofs run inside every suite process before timing (skippable with
`LIN_SKIP_DURABILITY_PROOF=1`): the manifest names only segments that exist, no orphan `.seg`
survives a durable save, and the compacted tier reopens with all 128 documents searchable; flat
and chained alias catalogs reproduce every `reverse_of`/`from`/`to`; AEAD roundtrips, rejects a
one-bit tamper and opens through a rotated keyring; the quorum barrier reports ≥3 acks and returns
`DeadlineExceeded` for 6-of-5; all four directory-sync variants succeed on a pending rename.

## Suite results (6 processes, current code)

Per-case ns/op: median over the six process medians, with min–max in parentheses.

| Case | median (min–max) |
|---|---:|
| `lsm_manifest/flush_1_docs` | 12 805 906 (10 487 771–13 182 084) |
| `lsm_manifest/flush_16_docs` | 12 651 729 (12 243 270–13 145 562) |
| `lsm_manifest/flush_128_docs` | 12 299 156 (11 560 375–13 192 667) |
| `lsm_manifest/compact_l0_8_runs` | 12 876 292 (12 466 062–13 908 459) |
| `lsm_manifest/reopen_8_runs` | 457 667 (358 698–1 341 906) |
| `reverse_alias/open_flat_32` | 504 797 (486 833–542 552) |
| `reverse_alias/open_chain_8` | 413 573 (391 693–438 547) |
| `reverse_alias/open_chain_32` | 653 886 (616 000–712 948) |
| `reverse_alias/open_chain_64` | 1 319 718 (1 221 666–1 451 271) |
| `wal_frame/plain_encode_4kb` | 1 133 (1 022–1 244) |
| `wal_frame/aead_seal_4kb` | 9 968 (9 841–10 265) |
| `wal_frame/aead_open_4kb` | 6 552 (6 398–6 763) |
| `wal_frame/aead_seal_64kb` | 140 245 (132 302–143 891) |
| `wal_frame/aead_open_64kb` | 101 763 (96 871–106 125) |
| `quorum/record_ack_5_of_5` | 132 (123–138) |
| `quorum/wait_satisfied_3_of_5` | 22 (21–23) |
| `sync/dir_sync_all` | 4 567 292 (4 218 688–5 340 542) |
| `sync/dir_raw_fsync` | 1 630 (1 609–2 160) |
| `sync/dir_fcntl_fullfsync` | 3 853 479 (3 205 375–4 247 167) |
| `sync/dir_fcntl_barrierfsync` | 165 047 (151 411–196 657) |

A one-document flush and a 128-document flush differ by less than the between-process spread:
the cost is per commit, not per document. Chained alias replay is quadratic in the alias count —
8 links are indistinguishable from the flat catalog, 32 links cost ~1.3×, 64 links 2.6× — but the
6-process spread at 32 links does not resolve a 1.3× effect, so only the 64-link point is claimed.
AEAD sealing costs ~8.8× a plain `LIN\x07` encode at 4 KiB (9.97 µs vs 1.13 µs); opening is cheaper
than sealing (6.55 µs), and 64 KiB scales linearly (~140 µs / ~102 µs).

## A/B: what the two directory syncs cost

Paired comparison of the same 20-case binary with and without the two `sync_dir_checked` calls,
10 balanced pairs. `A` = current code (syncs), `B` = measurement arm (no syncs), ns/op.

| Case | A | B | Change | Interval % | Decision |
|---|---:|---:|---:|---|---|
| `lsm_manifest/flush_1_docs` | 9 413 750 | 1 324 313 | −85.95 % | [−89.36, −83.98] | Improvement |
| `lsm_manifest/flush_16_docs` | 11 219 896 | 1 361 688 | −88.16 % | [−89.24, −85.33] | Improvement |
| `lsm_manifest/flush_128_docs` | 11 645 177 | 1 436 396 | −88.01 % | [−88.65, −87.02] | Improvement |
| `lsm_manifest/compact_l0_8_runs` | 12 462 386 | 1 774 032 | −85.51 % | [−86.84, −84.92] | Improvement |
| `lsm_manifest/reopen_8_runs` | 463 143 | 3 919 552 | +721.15 % | [138.98, 2611.36] | Regression |
| `sync/dir_sync_all` (control) | 4 176 375 | 3 423 469 | −16.23 % | [−37.35, 1.37] | Inconclusive |
| `sync/dir_raw_fsync` (control) | 1 479 | 1 474 | −0.17 % | [−6.84, 4.87] | Inconclusive |
| `sync/dir_fcntl_fullfsync` (control) | 3 456 469 | 3 218 386 | −0.04 % | [−22.62, 56.62] | Inconclusive |
| `sync/dir_fcntl_barrierfsync` (control) | 151 753 | 149 968 | −1.83 % | [−17.20, 12.91] | Inconclusive |

At 10 pairs the flush and compaction effects are resolved as improvements; the four control cases
run identical code in both binaries and stay inconclusive (−16 % … 0 %), which bounds the
between-binary drift at roughly ±20 % for these hosts. The ~86–88 % saving is far outside it.

`reopen` is not a real regression: the no-sync arm still has to persist the directory entries it
skipped, and the next directory sync — in the reopened index's own `sync_dir_checked(&data_dir)` —
pays for them (~3.9 ms versus 0.46 ms). The saving is relocated, not free. That is why removing the
syncs is only a measurement arm: a production "fix" would need one of the options below.

## The mechanism, measured inside the suite

`LsmCore::save_manifest` syncs the segment directory before publishing and again after the rename
(`sync_dir_checked` → `File::open(dir).sync_all()`). In one and the same 6-process experiment:

| Directory sync after a pending rename | median | min–max |
|---|---:|---:|
| Rust `File::sync_all` (= `F_FULLFSYNC` on Darwin) | 4.57 ms | 4.22–5.34 ms |
| `fcntl(F_FULLFSYNC)` | 3.85 ms | 3.21–4.25 ms |
| `fcntl(F_BARRIERFSYNC)` | 165 µs | 151–197 µs |
| raw `fsync(2)` | 1.6 µs | 1.6–2.2 µs |

So each `save_manifest` pays ~2 × 4.5 ms for the two full syncs; the rest of a flush is segment
building (`write_fts_v3_redundant` ≈ 1.1–4.6 ms in standalone probes, `raw/probes/`) and JSON
serialization. The `sync/` cases live in the suite, so this attribution is reproducible with the
same command as the rest.

The raw `fsync(2)` number is this host's syscall cost for a directory with a pending rename; it
does not by itself prove an equal drive-cache guarantee. Whether plain `fsync` is acceptable for
directory entries is the durability decision behind options 1–2, not something this benchmark can
settle.

Options, none applied:

1. **`sync_dir` uses raw `fsync(2)` on Darwin** (SQLite parity; 1.6 µs vs 4.57 ms here).
   `F_FULLFSYNC` additionally flushes the drive cache; plain `fsync` is the usual directory-entry
   durability primitive and is what SQLite uses for journal directory operations.
2. **`sync_dir` uses `F_BARRIERFSYNC`** (165 µs), matching the semantics `durable_sync_os` already
   chose for WAL files.
3. **Skip the pre-publish sync when the save adds no new segment** (a `dir_dirty` flag set by
   `write_and_open_engine_run`): helps `mark_deleted`-only workloads, not flush/compaction.
4. Accept the cost as the price of the crash fix.

## Full quick sweep (`compare`, CI exclusion set)

`scripts/ci-bench.sh` cannot run under the file sandbox (its `2> >(tee …)` process substitution is
refused on `/dev/fd`), so the identical cargo invocation and budget gate were run directly:

```sh
cargo bench --locked --bench compare -- --profile quick \
  --exclude 'compare/durable*' --exclude 'compare/cold*' --exclude 'compare/wal*' \
  --exclude 'compare/hot_reopen*' --exclude 'compare/*1row*' --exclude 'compare/*phase*' \
  --output raw/ci
BENCH_RUN_JSON=raw/ci/run.json python3 scripts/check-bench-budget.py
```

71 case rows in 32 groups, 8 samples each, run `complete`. The budget gate passed
(`raw/bench-budget.txt`): `point_get` 17.0 ns/op = 0.07× the legacy limit (SQLite 255 ns,
DuckDB 139.5 µs), `filter_eq` 240.6 ns = 0.23× (67.2 µs / 175.8 µs), `join_inner` 131.3 µs = 0.86×
(2.10 ms / 1.37 ms); no peer loss and no compatible-platform hard limit.

| Group | Lin ns/op | SQLite | vs | DuckDB | vs |
|---|---:|---:|---:|---:|---:|
| `point_get` | 17.0 | 255.3 | 15.0× | 139 541.6 | 8221.3× |
| `filter_eq` | 240.6 | 67 173.2 | 279.2× | 175 760.4 | 730.6× |
| `filter_range` | 271.9 | 68 000.0 | 250.1× | 185 380.2 | 681.7× |
| `text_substr` | 12 023.4 | 328 901.0 | 27.4× | 200 000.0 | 16.6× |
| `materialize` | 17 212.2 | 851 270.5 | 49.5× | 679 708.5 | 39.5× |
| `join_inner` | 131 294.3 | 2 095 083.5 | 16.0× | 1 373 958.5 | 10.5× |
| `join_filter` | 68 975.2 | 1 234 229.0 | 17.9× | 797 292.0 | 11.6× |
| `agg_sum` | 5 719.6 | 201 635.4 | 35.3× | 111 901.0 | 19.6× |
| `agg_sum_by` | 21 106.8 | 1 327 063.0 | 62.9× | 307 500.2 | 14.6× |
| `agg_count_by` | 2 366.8 | 227 721.4 | 96.2× | 233 338.6 | 98.6× |
| `window_running_sum` | 609 302.0 | 6 020 625.0 | 9.9× | 2 974 417.0 | 4.9× |
| `window_rank` | 440 661.4 | 4 644 250.0 | 10.5× | 2 162 271.0 | 4.9× |
| `insert_bulk_1k` | 318 369.9 | 810 166.8 | 2.5× | 139 354 458.0 | 437.7× |
| `insert_bulk_10k` | 2 671 479.0 | 10 530 812.0 | 3.9× | 1 439 344 687.5 | 538.8× |
| `append_log_1k` | 38 902.3 | 402 619.9 | 10.3× | 838 041.8 | 21.5× |
| `append_log_10k` | 372 916.5 | 4 594 583.0 | 12.3× | 5 111 916.5 | 13.7× |
| `fts_lex_selective` | 279.3 | — | — | — | — |
| `fts_lex_common` | 1 242.4 | — | — | — | — |
| `fts_lex_miss` | 272.0 | — | — | — | — |
| `fts_hybrid_common` | 203 604.0 | — | — | — | — |
| `join_pushdown` | 2 058.9 | — | — | — | — |
| `join_pushdown_generic` | 1 179.1 | — | — | — | — |
| `graph_depth_1/2/3` | 99.5 / 121.0 / 153.7 | — | — | — | — |
| `reader_snapshot` | 141.9 | — | — | — | — |
| `plan_dnf_6/10/14` | 4 543.5 / 7 059.2 / 8 609.5 | — | — | — | — |

Two groups have no plain `lin` arm: `insert_native_1k/10k` contain only the DuckDB appender
(1.45 ms / 10.18 ms), and `group_commit_16` has two Lin arms — sequential full-sync 2.91 ms versus
grouped full-sync 0.21 ms, a 13.8× grouping effect.

Cross-check against [`docs/benchmark-and-evidence-guide.md`](../../../docs/benchmark-and-evidence-guide.md)
§1.3: `point_get` 13.6 → 17.0 ns (+25 %), `filter_eq` 218 → 240.6 ns (+10 %), `fts_lex_common`
1.16 → 1.24 µs (+7 %), `join_inner` 128 → 131.3 µs (+3 %), `reader_snapshot` 148 → 141.9 ns (−4 %) —
consistent with host load rather than a code regression.

## Reproduce

```sh
# suite experiment (6 processes, 20 cases)
cargo airbug-bench bench --target lin/durability \
  -o benches/results/2026-12-09-durability-paths/raw/airbug-with-sync-6x \
  --repetitions 6 -- --profile quick
cargo airbug-bench report <run-dir>            # report.html/.json/.md for one run

# paired A/B (10 balanced pairs)
cargo airbug-bench run --plan benches/results/2026-12-09-durability-paths/raw/ab-plan.json \
  -o benches/results/2026-12-09-durability-paths/raw/ab-paired-10
cargo airbug-bench compare benches/results/2026-12-09-durability-paths/raw/ab-paired-10 --threshold 5

# CI sweep + budget
cargo bench --locked --bench compare -- --profile quick \
  --exclude 'compare/durable*' --exclude 'compare/cold*' --exclude 'compare/wal*' \
  --exclude 'compare/hot_reopen*' --exclude 'compare/*1row*' --exclude 'compare/*phase*' \
  --output benches/results/2026-12-09-durability-paths/raw/ci
BENCH_RUN_JSON=benches/results/2026-12-09-durability-paths/raw/ci/run.json \
  python3 scripts/check-bench-budget.py

# browse saved experiments
cargo airbug-bench serve benches/results/2026-12-09-durability-paths/raw --port 8789
```

## Artifacts

- `raw/airbug-with-sync-6x/0-lin-durability/` — suite experiment: `run.json`, `plan.json`,
  per-process `partial-*.json`, `logs/`, `report.html`.
- `raw/airbug-no-sync-6x/0-lin-durability/` — the same suite on the no-sync binary as an
  independent run (kept for completeness; the paired run is the evidence).
- `raw/ab-paired-10/` — paired A/B experiment: `run.json` (10 pairs, 1 440 observations),
  `report.html`, `report.md`, `report.json`, `logs/`, `status-final.json`; comparison in
  `raw/ab-paired-10-compare.md`.
- `raw/ab-plan.json`, `raw/ab-paired-10.log`, `raw/airbug-load.log`.
- `raw/ci/` (`run.json`, `report.html`), `raw/compare-report.md`, `raw/bench-budget.txt`.
- `raw/probes/` — standalone sync/flush probes kept for the mechanism (superseded in the report by
  the `sync/*` suite cases).
- `raw/source-sha256.txt`, `raw/provenance.txt`, `raw/dirty.diff`.
- `raw/superseded/` — first-pass single-process rounds, the 16-case CLI run and the 6-pair attempt;
  superseded by the experiments above.
- Binaries: `bin-with-sync` sha256 `5d5194a6…`, `bin-no-sync` sha256 `c4be1f1e…` (recorded by the
  runner in `raw/ab-paired-10/run.json`).
