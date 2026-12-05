# Bitmap posting lists: measured effect on `count`, `IN` and materialization

2026-12-05, branch `main` at 937adb93b plus uncommitted work. One release binary
`target/release/build/lin/024b7fb675718e8c/out/bitmap-024b7fb675718e8c`,
sha256 `4291d1f7c001fe1d78c9b02596d1c6ccb25d0d99d7419d0eba1d4f784dbe0b4d` (see `provenance.txt`).
Apple M4 Max, no other build or test process during timing.

## Protocol

Both arms (index present / absent) live in the same binary, so there is no cross-process ordering
to alternate: each of nine rounds re-runs the whole suite and the summarizer takes the minimum of
the per-case sample means across rounds. `max_iterations = 1`, so every reported `batch_total` is
exactly one operation and is comparable across cases. 40 samples per case, `--profile quick`.
100 000 rows, 50 regions (2 000 rows per posting list), so every region list is bitmap-encoded.
Read-only cases share one seeded `Fixture`; only `build_index` re-seeds per sample.

The comparison is configuration-level: identical data, identical prepared query text, the only
difference being whether `index tasks [region]` / `[active]` / `[bucket]` exist. That is what a user
actually gets from the feature; it deliberately does not measure an encoding the query never reads.

## Effect proof (runs before any timing, `--list` gate)

The claim is rejected if any of these fails: the indexed plan names `tasks[region]` and the
unindexed plan does not; the live index holds exactly 50 `PostingList::Bitmap` and 0 `Standard`
lists for `tasks[region]`; the indexed count equals a full-scan count equals `n / 50`; `AND`, `IN`
and `take all` answers match their scan oracles; and update, delete and insert each move exactly
the expected number of rows through the bitmap. `effect-proof.log` records the pass. The same
invariants are asserted permanently in `tests/bitmap_index_effect_qualification.rs` (6 tests).

## Result

Per-operation, minimum of mean over nine rounds.

| Group | `scan_no_index` ns | `bitmap_index` ns | Best paired speedup | Median paired speedup | Rounds index faster | Verdict |
|---|---:|---:|---:|---:|---:|---|
| `eq_lowcard` | 29 562.5 | 208 | ×147.94 | ×144.23 | 9/9 | result |
| `in_list_lowcard` | 27 917.0 | 500 | ×59.58 | ×58.58 | 9/9 | result |
| `materialize_lowcard` | 73 666.5 | 44 083.0 | ×1.72 | ×1.65 | 9/9 | result |
| `and_two_lowcard` | 42 979.5 | 41 959.0 | ×1.04 | ×1.02 | 7/9 | noise (<5%) |

Per-round paired ratios stay inside 142–148, 53–60, 1.64–1.72 and 0.986–1.043 respectively.
Up-front cost: `build_index/lin` 7.65 ms minimum for 100 000 rows.

`eq_lowcard` and `in_list_lowcard` are O(1) rather than O(matched rows): `BitSet::count()` returns a
maintained length counter, so a whole posting list costs one read. That is why the ratio is large;
it is not a cache artifact, because the same query on the unindexed arm walks 100 000 cells.

## `IN` regression found and fixed by this measurement

An earlier run of this same suite (binary sha256
`0ea0886f597bae88f682d086f4c86307e02f6b1222c50454ea4516622063ac09`, round logs since replaced by
the post-fix ones) measured `in_list_lowcard` at 57 500 ns scanned versus 104 729 ns indexed:
×0.55, index slower in 9/9 rounds. Root cause was `Store::index_seek_count`: with more than one
`IndexUse` it materialized every position into a `Vec` behind an `FxHashSet` to dedupe overlapping
OR branches, i.e. 4 × 2 000 = 8 000 positions for a four-value `IN`, instead of reading four
cardinalities.

`LiveIndex::eq_union_count` (src/index.rs) now sums posting cardinalities when every branch is a
full-key equality against the same index. This is exact rather than approximate because `key_of`
derives exactly one key per row, so lists under distinct keys are disjoint - the same invariant the
existing single-use `seek_count` already relies on across a key range. Duplicate keys are deduped,
and any branch needing a range scan returns `None` so the caller keeps the deduplicating path.
Cross-index `OR` (branches landing on different indexes, where sets genuinely overlap) still goes
through materialization; that case is covered by a test asserting the sum would over-count.

Indexed `IN` moved 104 729 ns → 500 ns. The scan arm also differs between the two runs (57 500 →
27 917 ns) with no code change, which is host state, not the fix; the paired within-round ratio is
the number to read.

## Kept losses and limits

`materialize_lowcard` was ×2.18 in the earlier run and ×1.72 here, on an unchanged code path. Treat
the materialization win as roughly ×1.7-×2.2 and do not quote a single figure from one run.

`and_two_lowcard` buys nothing, and the reason is structural rather than thermal:
`pick_conjunct_atoms` returns at most one `IndexUse` per DNF branch, and `uses` is interpreted as an
OR union everywhere downstream, so a conjunction over two separately indexed columns never reaches
full coverage and falls back to a scan plus residual filter. `PostingList::and_assign` and
`or_assign` (src/index.rs) have no production caller at all - only a unit test. Bitmap set algebra
is therefore implemented and tested but unwired; closing that needs a change to the use-list
semantics, which is outside this measurement.

`IndexDef::bitmap_card_field` is hardcoded `None` at every production construction site
(src/catalog.rs, `index_def_of` in src/store/mod.rs), `should_use_bitmap` is `#[cfg(test)]`, there
is no `bitmap` grammar in src/parse.rs, and `IndexSnap` has no such field so it cannot round-trip
through snapshots. The only way bitmaps are reached in production is automatic density promotion in
`PostingList::insert` / `promote_to_bitmap` / `maybe_promote_batch`. The 16-18x figure in
`docs/benchmark-history.md` belongs to sampling-enabled index insertion, not to these query paths.

`index_seek_count_with_threshold` retains the materializing fallback and has no caller; left alone.

## Reproduce

```sh
ROUNDS=9 SAMPLES=40 ./scripts/bench_bitmap_effect.sh
cargo test --test bitmap_index_effect_qualification
```

Artifacts: `build.json`, `build.log`, `provenance.txt`, `effect-proof.log`, `round-1..9.log`,
`summary.json`, `summary.md`.
