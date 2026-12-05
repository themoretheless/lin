# Join predicate pushdown — ceiling A/B (2026-12-05)

## Verdict

**Effect exists, quantified.** With the runtime index probe inside the join operator disabled, the
one case whose predicate can reach it slows from **2,810.3 ns to 87,450.5 ns** — **31.1× slower**
(+96.8% of the time removed by the pushdown), in **12 of 12** paired rounds. Every other `join`
case moved within the control envelope. This clears the pre-registered threshold (≥ 5%, same
direction in ≥ 4/5 rounds) by two orders of magnitude.

## Protocol

Two prebuilt binaries, never rebuilt during timing (`scripts/bench_join_pushdown_ab.sh`,
`ROUNDS=12`, `--filter join --profile quick`, M4 Max):

| arm | source | bench binary sha256 (first 16) |
| --- | --- | --- |
| `bin-pushdown` | `src/exec/join.rs` as committed, sha `ac3f543f…` | `51f493cc5cb54653` |
| `bin-nopush` | same file, 4 `pick_index_with_coverage` call sites (544, 3663, 4183, 4816) routed through `join_index_uses` gated on `const JOIN_PUSHDOWN: bool = false` (constant-folded to `None`), sha `e384b79f…` | `78f1bc17175acdd8` |

Distinct binaries, so the arms are not one file re-hashed. Round order flips with parity, so host
drift cannot accumulate on one arm. The patched file was restored with `cp` from `/tmp/join.rs.orig`
and re-hashed to `ac3f543f…` inside the same command — the tree is provably clean, no `git checkout`
was used. `summary-ab.txt` is the min-of-mean table from
`python3 scripts/summarize_join_pushdown.py benches/results/2026-12-05-join-pushdown-ceiling ab-`.

## The case that fires

`compare/join_pushdown/lin` — 1,000 users, 10,000 orders, `index orders [user_id]`:

```
orders | user_id == "u-42" | join users on user_id | { id, users.email, total } | take all
```

10 output rows, `max_iterations=1`, 8 samples, equality on the indexed column. The fixture's earlier
siblings (`join_filter/lin`, `cold_join_filter/lin`) filter on `total`, which has no index, so
`pick_index_with_coverage` returns `None` in *both* arms and they were A/A — the first block run of
this probe measured nothing. That is why the case was added.

Per-round paired ratios: 33.9, 35.7, 38.7, 25.0, 36.3, 26.3, 36.5, 32.2, 34.6, 26.5, 34.8, 30.3
(min 25.0×, max 38.7×, all 12 in the same direction).

## Control

The sqlite/duckdb cases cannot be reached by the patch, so their movement is pure drift, measured in
the same 12 alternating rounds: −7.7%, −1.4%, +4.8%, +7.3%, +15.1%, +22.3%, +23.6%, +29.4%. The
lin-side A/A cases behave the same way (`join_filter/lin` −1.4%, `join_inner/lin` +1.1%,
`cold_join_inner/lin` +0.7%). Against an envelope of roughly ±30%, a 3,011% delta on
`join_pushdown/lin` is not drift, and it is the only lin case whose predicate is indexable — which
is the sign that the probe hit exactly what it was meant to hit.

## Mechanism, from the code

`orders`/`user_id`/`users` is the shape hard-coded at `src/exec/join.rs:4140-4154`, so this query runs
`join_orders_users_soa_batch`, and the patched site is **4816**, not the general one at 4183. Inside
that function (`src/exec/join.rs:4812-4825`):

- probe live: `(source, need_row_filter) = (JoinLeftSource::Idxs(idxs), !covered)` — the SOA join
  walks the 10 posting-list positions;
- probe disabled: `(JoinLeftSource::Scan { len: n }, true)` — all 10,000 `orders` rows are walked in
  columnar order and filtered per row (87,450 / 10,000 ≈ 8.7 ns/row).

So the 31.1× is *left-side scan elimination*, not a cheaper probe: `10 rows read` versus
`10,000 rows read and tested`.

## What this does not prove

1. **The specialized path only.** The guard at `src/exec/join.rs:4140` is a hard-coded
   `orders`/`users`/`user_id` shape. The general join (`:4183`) reaches the same `pick_index_with_coverage`,
   and its ceiling is unmeasured here. `join_pushdown_generic/lin` (custom `suppliers`/`parts`, equality
   on the indexed `sid`) exists in `benches/compare.rs` and compile-checks, but no round has timed it —
   see Amendment 3 and Amendment 4 in `preregistration.md`. *(Timed later the same day in Round 2:
   ×5.87, 12/12 — see below.)*
2. **`explain` is not a probe for this.** Both arms print an identical plan, including
   `IndexSeek index=orders[user_id]` under the `Filter`: `Db::explain_as` renders the planner's tree,
   while the patched call sites choose the left-hand source at execution time. Printing the plan is
   opt-in (`LIN_BENCH_PLAN=1`, `benches/compare.rs:832-839`) so it can be captured for the record
   without noise on every fixture build; arm identity rests on the binary hashes above.
3. **Disk and cursor paths.** The disk join and `extract_index_pushdown` were left untouched by the
   round-1 patch and are not covered by the ×31.1 measurement. `cold_join_pushdown/lin` is registered
   for that site (Amendment 3) and remains unmeasured.
   *(Round 2 ran it and the result is void for a structural reason, and it also corrects this item's
   line citations, which were wrong: `join_disk_batch` is at `src/exec/join.rs:4348`, not `:3614`/`:7533`
   — `:3614` sits inside `try_window_sparse_rows` (`:2354`) and `:7533` is inside the tests module.
   See "The cold case measured nothing" below.)*
4. **The pushdown code itself is not new.** The four `pick_index_with_coverage` call sites were
   committed in `75ea14afa` (2026-11-08); this round only measures the ceiling they define. No number
   here says anything about when the feature landed or whether a given query reaches it.

## Correctness

- The fixture's row-count assertion (`benches/compare.rs:829`, `done.n == JOIN_ORDERS / JOIN_USERS`)
  runs in both arms and passed 24/24, so the fallback does not emit a different number of rows.
- `tests/index_differential.rs::join_index_sources_match_scan_fallback` compares the full projected
  content of 9 indexed-vs-unindexed join queries (both the `orders`/`users` specialized shape and a
  generic `lines`/`orders` shape that reaches `:4183`) before and after five mutations — passes.
  Re-run later the same day against the shipped tree by executing the already-built debug binary
  directly (no rebuild): 2 passed, 0 failed. `src/index.rs` and `src/store/mod.rs` predate that build,
  so the run covers the code that produced these numbers.
- Non-vacuity: `pick_index_with_coverage` returns `None` at `src/index.rs:2391-2393` when the
  collection has no index, so the unindexed arm of that test cannot take the seek path.

## Reproduce

```sh
cargo build --release --bench compare
# Not `cp target/release/build/lin/*/out/compare-*`: that glob has no mtime filter and in this session
# it silently matched a Dec-3 binary, which was copied as an arm before `stat` caught it. Pick the
# artifact by build time instead, and record the sha in arms-manifest.txt next to the source shas.
find target/release -name "compare-*" ! -name "*.d" -newermt "<build start>" -exec cp {} \
   benches/results/2026-12-05-join-pushdown-ceiling/bin-pushdown \;
shasum -a 256 benches/results/2026-12-05-join-pushdown-ceiling/bin-pushdown
ROUNDS=12 ./scripts/bench_join_pushdown_ab.sh   # needs both saved arms; aborts (exit 3) if the
                                                # 1-minute load exceeds 1.25 x cores unless
                                                # SKIP_LOAD_CHECK=1
```

The patched arms were deleted after this report (rebuilt later the same day for the extended round,
then deleted again — see Round 2 below); `baseline-hashes.txt` keeps their sha256, and
`ab-{nopush,pushdown}-r1..12.log` keep the raw per-round rows. The superseded block design
(`nopush-r1..5.log`, `summary.txt`) is kept as the failed-protocol record described in
`preregistration.md`.

## Round 2 — the extended sites, run under contention (2026-12-05, later)

### Verdict

Two of the three registered targets produced a quantified effect; the third did not measure anything,
and the reason is structural rather than noisy.

| case | `bin-pushdown` | `bin-nopush` | gain | rounds | ratio |
| --- | --- | --- | --- | --- | --- |
| `compare/join_pushdown/lin` (site 4816) | 2,972.3 ns | 131,604.2 ns | **+97.7%** | **12/12** | **×44.28** |
| `compare/join_pushdown_generic/lin` (site 4183) | 1,861.7 ns | 10,926.4 ns | **+83.0%** | **12/12** | **×5.87** |
| `compare/cold_join_pushdown/lin` (disk 7533) | 49,333.0 ns | 45,385.5 ns | −8.7% | 5/12 | ×0.92 — **A/A, no verdict** |

Per-round paired ratios (nopush/pushdown): specialized 3.97, 64.71, 43.09, 45.50, 35.07, 41.79, 79.54,
122.89, 63.24, 34.28, 30.98, 59.36 (median 44.3); generic 10.12, 4.04, 5.07, 13.57, 5.66, 8.20, 5.01,
15.01, 5.42, 3.82, 8.60, 1.40 (median 5.5); cold 0.23, 3.75, 0.57, 0.93, 0.39, 1.01, 0.21, 0.80, 0.49,
1.65, 7.96, 2.39 (median 0.86, direction flips in both ways).

Host was foreign-loaded (250–547 on 16 cores), so the round ran deliberately under
`SKIP_LOAD_CHECK=1` per Amendment 5 and every absolute above is **contention-inflated**. The control
band measured in the same 24 logs is −56.8%…+25.6% min-of-mean, and per-round control ratios reach
2.36× (`join_filter/sqlite`), so only a 12/12 same-direction result is readable here. The specialized
and generic cases clear that band by a wide margin; the cold case sits inside it.

### Why ×44.3 here and ×31.1 on the quiet host

The fast arm barely moved (2,810.3 → 2,972.3 ns, +5.8%); the slow arm inflated 1.5× (87,450.5 →
131,604.2 ns). That is the expected shape — the nopush arm walks 10,000 rows, so it is the arm that
waits for the machine. **×31.1 from the quiet round stays the better estimate of the true effect**;
×44.3 is the same effect plus contention applied to one side. Both rounds agree on direction 12/12 and
on mechanism, which is what the pre-registered threshold asked for.

The two rounds are not even the same bench binary: round-2 arms share `benches/compare.rs`
`6530d699…` (the `LIN_BENCH_PLAN` opt-in edit) while round-1 arms predate it, which is a third reason
to read ratios and not absolutes across them.

### The generic site confirms the predicted mechanism, not just a delta

Amendment 3 predicted a *single-digit* multiple for `join_pushdown_generic/lin` because its fallback is
`mirror_select` → `ColMirror::select` (a word-parallel bitmap pass over the column) rather than the
per-row filter that the specialized path falls back to. Measured: ×5.87 min-of-mean, median 5.5, 12/12.
The prediction held, and it is the sign that the fixture's custom `suppliers`/`parts` shape really
bypassed the hard-coded `orders`/`users`/`user_id` guard at `src/exec/join.rs:4140` and reached `:4183`.

### The cold case measured nothing: it never reached the gated site

This is a code finding, not a timing one, and it retires Amendment 3's ordering prediction
("`cold_join_pushdown/lin` should show the largest effect") as invalid rather than as disproved:

- the disk dispatch at `src/exec/join.rs:4155` sends a cold join to `join_disk_batch` (`:4348`);
- `join_disk_batch` streams the left side through `eng.scan_cells(...)` (`src/exec/join.rs:4520`,
  `:4551`), i.e. `scan_filter_late` with zone-map block skipping (`src/disk/mod.rs:5616` → the
  `zone_prune` path around `:5740`);
- the only disk-join route to `query_filter`, and therefore to the gated `extract_index_pushdown` call
  at `src/disk/mod.rs:7533`, is `src/exec/join.rs:4616`, whose own comment reads *"Predicate on a
  nested field: read projected rows through the row scan."*

The fixture's predicate is a flat `user_id == "u-42"`, so both arms ran identical code for this case.
The routing check in the pre-registration asked the right question (does gating 7533 change which
branch runs?) and answered it against the wrong function: it treated `src/exec/join.rs:3614` as the
cold-join branch, but `:3614` sits inside `try_window_sparse_rows` and is the only non-definition caller
of `has_index_pushdown`, while the disk join goes to `join_disk_batch` at `:4155` and never asks. The
check was not the miss; the missing step was tracing the fixture's own dispatch. Consequences:

1. `cold_join_pushdown/lin` moves from *target* to **lin-side A/A control** — it is now the strongest
   leak check in the round, and −8.7% at 5/12 inside a ±50% band is what an untouched case looks like.
2. The disk-side ceiling of `extract_index_pushdown` **remains unmeasured**. Worse, the code says the
   seek is wired into the disk join only for nested-field predicates, so for the common cold
   equality case the pushdown that actually runs is zone-map pruning, a different mechanism.
3. Settling it needs a code change, not a quieter machine: either route flat indexed equality in
   `join_disk_batch` through `query_filter` (or a seek branch inside the cell stream) and A/B that, or
   record the catalog item as "disk join answers this with zone maps by design". Both are
   **На решение** — see the item at the end.

#### Correction, later the same day (round-3 pre-arm trace)

The mechanism described above is wrong in its middle step, though its conclusion — the cold case ran
identical code in both arms — is right. The cold join never reaches the `scan_cells` streaming at `:4520`
/ `:4551`: `get_or_preload_join_dim` returns `Some` for any right side up to 65,536 rows
(`src/disk/mod.rs:4946-4948`) and the fixture has `JOIN_USERS = 1_000` (`benches/compare.rs:46`), so
`preloaded.is_none()` at `:4453` is false and that block is skipped. The left side is read by
`join_lookup_preloaded_batch` (`src/disk/mod.rs:4993`), which walks segments directly and prunes at block
granularity with its own `zone_prunable_terms` / `zone_prune.skips` (`:5111`, `:5251`) instead of going
through `scan_cells`. Zone-map pruning is therefore still the mechanism running for the flat-equality
case, as claimed — but via a third function that neither the round-2 trace nor the Amendment 7 routing
check named. Consequence: the round-3 edit site registered below at `:4453` was dead for this fixture,
and the guard had to move to `:4387`. See Amendment 9.

### What a real disk round would take (not run here)

The change is one condition inside `join_disk_batch`: guard the streaming block at
`src/exec/join.rs:4453` (`if right_on_disk && preloaded.is_none()`) with
`filter.is_none_or(|p| !eng.has_index_pushdown(left_name, p, now))`, so an index-pushable predicate
skips streaming and lands on the route that already exists at `:4616` (`eng.query_filter(...)` into
`left_owned`, declared at `:4382`). No new consumer is needed: the `left_owned` path already feeds the
same join loop and the same `finish_batch` tail.

Validation set that already exists, no new fixtures needed: `tests/cold_join.rs`,
`tests/persist.rs::cold_join_batch_matches_in_memory` (`:2455`),
`tests/persist.rs::cold_join_on_non_id_key_matches_in_memory` (`:4146`) for content equality, plus the
`cold_join_pushdown/lin` case, which becomes a real target instead of an A/A.

Not run in this session for one reason: the two release arms cost ~100 min of builds, and the data
volume is at 100% (16 Gi free) with `target/` at 178 G that other live sessions are writing into. A
build interrupted by `ENOSPC` can damage that shared cache, so the arm chain needs either freed space
or a window where the other sessions are done. Until it is measured, the disk pushdown stays a
**wired-but-unquantified** path, and no number in this report should be read as its ceiling.

### Round-2 protocol

Arms (`arms-manifest.txt`, echoed into the head of all 24 logs): `bin-pushdown` `f9162305ba623539…`
from pristine `src/exec/join.rs ac3f543f…` / `src/disk/mod.rs f1dededb…`; `bin-nopush`
`271451d2197718cd…` from the patched `e9baf0e6…` / `6f9c7b56…`. Patch applied and reverted by
`scripts/probe_join_pushdown_patch.py` (sha-verified both ways, `git checkout` never used); after the
round both files re-hash to the pristine values and carry no `PROBE(join-pushdown)` markers.
41 `| compare/…` rows per round log, so every registered case ran in every round.
`summary-ext.txt` is the table regenerated after the code finding, with `cold_join_pushdown/lin`
relabeled from `target` to `lin-aa-gated`; `summary-ext-as-run.txt` keeps the table exactly as printed
during the round. The numbers in the two files are identical — only the role label moved, and
`scripts/summarize_join_pushdown.py` now carries that split so a future round cannot score the case as
a target again.

```sh
python3 scripts/probe_join_pushdown_patch.py apply
cargo build --release --bench compare          # ~50 min on this host
cp <newest compare-*> benches/results/2026-12-05-join-pushdown-ceiling/bin-nopush
python3 scripts/probe_join_pushdown_patch.py restore --from <backup>
# record both binary shas + engine source shas in arms-manifest.txt, then:
SKIP_LOAD_CHECK=1 PREFIX=ext- ROUNDS=12 ./scripts/bench_join_pushdown_ab.sh
cat benches/results/2026-12-05-join-pushdown-ceiling/summary-ext.txt
```

## Round 3 — the disk seek, armed at the branch the cold fixture actually takes (2026-12-05, later)

### Verdict: undetermined, and the guard is reverted

| case | role | pushdown ns | no-pushdown ns | gain % | rounds on<off |
|---|---|---|---|---|---|
| `cold_join_pushdown/lin` | **target** | 26 021.0 | 35 057.2 | **+25.8** (×1.35) | 9/12 |
| `cold_join_filter/lin` | lin A/A | 125 765.6 | 114 166.5 | −10.2 | 6/12 |
| `cold_join_inner/lin` | lin A/A | 155 135.2 | 158 794.2 | +2.3 | 5/12 |
| `join_pushdown/lin` | lin A/A | 2 587.9 | 2 776.0 | +6.8 | 5/12 |
| `join_pushdown_generic/lin` | lin A/A | 1 683.6 | 1 699.2 | +0.9 | 8/12 |
| 8 peer cases (sqlite/duckdb) | control | — | — | −19.8 … +31.4 | — |

Pre-registered bar (Amendment 7, above-gate variant): ≥ 2× **and** outside the control band **and** 10/12
same-direction rounds. The round delivers ×1.35, a delta *inside* the −19.8…+31.4 band, and 9/12. All
three conditions fail, so the one-condition guard at `src/exec/join.rs:4387-4389` is **reverted**;
`src/exec/join.rs` is back at `ac3f543f…`, identical to HEAD, `git diff` empty.

This is *undetermined*, not *disproved* — see the noise evidence below.

### The round cannot certify anything: the leak checks moved further than the target

Per-round `nopush / pushdown` ratios, from the 24 logs:

- target `cold_join_pushdown/lin`: ×2.93, ×0.61, ×5.95, ×0.65, ×1.61, ×1.15, ×1.35, ×15.78, ×12.21,
  ×1.48, ×0.57, ×1.58 — median ×1.58, min-of-12 ×1.35;
- A/A `cold_join_inner/lin` (**identical code in both arms**): ×0.56, ×0.76, ×0.83, ×1.17, ×8.38, ×0.22,
  ×0.09, ×0.73, ×5.32, ×0.09, ×5.28, ×1.47 — a factor of ~90 between the extremes;
- A/A `cold_join_filter/lin`: ×0.14 … ×2.79.

An untouched case swinging ×0.09…×8.38 means the host, not the code, decided every round. Under that
floor the target's own ×0.57…×15.78 spread is indistinguishable from drift, and no threshold — including
the one pre-registered — can be read off this artifact. The round is therefore void for verdict
purposes, which is a different statement from "the seek does not help".

### What this does and does not say about the mechanism

The registered prediction was ≥ 10× if the posting-list seek replaces a 10 000-row segment walk. It did
not appear. The two registered alternatives both remain live and this run cannot separate them:

1. *single-digit*: the cold join's cost is dominated by the per-row right-side lookups, not by the left
   scan — the seek then buys little even when it fires;
2. *≈ 1.0*: the route is not taken as read, or zone-map pruning already removes most of the work. The
   fixture's `user_id = u-{i % 1000}` (`benches/compare.rs:747`) spreads every key value across all three
   `ZONE_BLOCK_ROWS = 4096` blocks, so no block can be pruned — that argues against pruning being the
   explanation, but it is a code argument, not a measurement.

The only weak signal in favour of a real effect: the target is the one lin case with 9/12 direction
agreement (the four A/A cases got 5, 6, 5 and 8) and the largest min-of-12 ratio among lin cases
(×1.35 against ×0.91, ×1.02, ×1.07, ×1.01). That is suggestive, not evidence.

Nothing in this round proves the route fires at all. `explain` prints the same tree in both arms, and no
counter exists in the engine, so "the seek ran" and "the guard was inert" look identical from the
outside.

### What would settle it, in the order I would spend the machine time

1. **An instrumented probe, not another timing round.** Count rows touched per route — the preloaded
   segment walk versus the seek — and assert the seek returns the same 10 rows while touching ~10 instead
   of ~10 000. That is deterministic, host-independent, and it is also the effect proof the timing round
   cannot give (`explain` is blind to it). It needs one build.
2. **A quiet-host re-run of these exact arms with the same bar.** `bin-nopush 33abb00a4ba264bc…` and
   `bin-pushdown 6ab39e61dae61a1a…` are still on disk, so this costs no build at all — but it only
   becomes readable when an untouched case stops swinging by a factor of 90.

The catalog item therefore stays open: the disk seek's ceiling is still unmeasured, and the two earlier
wrong mechanisms attached to it (round 2's `scan_cells` story, Amendment 7's dead edit site) are now
both corrected — see Amendment 9 and the correction under "The cold case measured nothing".

### Round-3 protocol, and three provenance notes

- Arms, both prebuilt before any timing: `bin-nopush 33abb00a4ba264bc…` (tree == HEAD; the only diff in
  `src/exec/join.rs` against HEAD was the guard itself) and `bin-pushdown 6ab39e61dae61a1a…`
  (`join.rs e9283db7…`, guard at `:4387-4389`; `src/disk/mod.rs f1dededb…`;
  `benches/compare.rs 6530d699…` for both).
- 12 rounds, order flipped by parity, 24 invocations, 41 rows per log; `MAX_LOAD=200` written into the
  pre-registration **before** the first round, with the 10/12 bar attached.
- **Load covariate is missing from the logs.** The harness printed `load:` to stdout instead of into the
  round log, so neither round 3 nor round 2 carries per-round load. Known samples: ~145 at launch, 160.8
  at 22:47, 101.6 at 23:03 on 16 cores. The script now writes the covariate into the log, after the
  truncate that would otherwise wipe it.
- **Manifest correction.** The `bin-pushdown` block in `arms-manifest.txt` first carried
  `join.rs 04e15133…` — the sha of the *wrong-site* patch, copied from the first provenance file. The
  binary was built from `e9283db7…`, which is also the current file. Corrected in a dated block before
  any round-3 row was read.
- **The measured tree is no longer the current tree.** After both arms were built, another session
  rewrote `src/store/checkpoint.rs` (21:46:05, +146/−18 vs HEAD), `src/disk/mod.rs` (21:46:26, hunks in
  the manifest/`indexed_fields` area), `src/store/mod.rs`, `src/exec/mod.rs` and seven more files. The
  A/B is unaffected — between arm A's build start and arm B's build end exactly one file under `src/`
  changed, my own guard — but the numbers describe the tree as of ~21:20, not the tree as it stands now.

```sh
# arms are already built and saved; nothing to compile
MAX_LOAD=200 PREFIX=seek- ROUNDS=12 ./scripts/bench_join_pushdown_ab.sh
cat benches/results/2026-12-05-join-pushdown-ceiling/summary-seek.txt
# the guard, verbatim, if the probe justifies re-arming it:
#   if let Some(ref pre) = preloaded
#       && filter.is_none_or(|p| !eng.has_index_pushdown(left_name, p, now))
#   {
```

## Amendment 11 — the route fires; the ceiling is capped by the row-join fallback (2026-12-06)

Round 3 could not tell whether the disk seek ran at all, and its timing round was void. This section
answers the first rung of the Amendment 10 ladder **without a build**, by turning "does the route
fire" into a scaling question on the production binary.

### Setup

- Production release binary through the CLI REPL; per-query cost by N-difference so process startup
  cancels; 8 interleaved pairs, parity-flipped, min-of-8; all fixtures inside one run.
- Fixtures built through the CLI with the same recipe as the bench (`index orders [user_id]` before
  the rows, chunked `insert`, `compact`), each verified to have one `orders` segment carrying
  `sec_user_id.ht` and `manifest.tables.orders.indexed_fields = ["user_id"]`.
- Host load 56–76 on 16 cores. Every number below is contention-inflated; only within-run
  comparisons are read, and no absolute figure is carried across runs.

### The seek route fires

`orders | user_id == "u-42" | { id, user_id, total } | take all`, min of 8 interleaved pairs:

| fixture | orders | `user_id` encoding | per query |
|---|---|---|---|
| spread 10k | 10 000 | TextDict | 2 868 ns |
| clustered 10k | 10 000 | TextDict | 3 665 ns |
| spread 40k | 40 000 | TextZstd | 2 500 ns |
| clustered 40k | 40 000 | TextDict | 2 791 ns |

A scan would grow ×4 from 10k to 40k; on the spread pair the measured ratio is 2 500 / 2 868 = 0.87,
and an independent earlier run of the same pair gave 0.88 (min-of-mean) / 0.83 (mean). Ladder branch 1
— "the route does not fire, the catalog item closes as by design" — is therefore refuted. Code path,
for the record:
`query_filter` → `extract_index_pushdown` (`src/disk/mod.rs:7533`) → `for_each_by_eq_projected`
(`:7626`, or `:7697` in the general key loop) → per-segment posting list `sec_idx.for_each_key`
(`:4543-4780`).

### What actually caps the win

The round-3 guard skipped `join_lookup_preloaded_batch` and fell through to
`left_owned = Some(eng.query_filter(...))` (`src/exec/join.rs:4615`) plus the row-oriented loop at
`:4631-4657`, building the batch with `push_join_batch_row_slots`. The path it abandoned is columnar
and zone-map-pruned (`zone_prunable_terms` `src/disk/mod.rs:5111`, `ZonePrune::compile` /
`skips(bi)` `:5158-5240`, `ZONE_BLOCK_ROWS = 4096`). The join is therefore only expensive when the
hits are spread over blocks:

| fixture | join, min of 8 | seek, min of 8 |
|---|---|---|
| spread 10k | 38 824 ns | 2 868 ns |
| clustered 10k | 12 722 ns | 3 665 ns |
| clustered 40k | 14 636 ns | 2 791 ns |

The unprunable 10 000-row walk costs ≈ 26 µs; the fixed part of the pruned path is ≈ 10–13 µs. The
bench fixture spreads `u-42` over every block (`benches/compare.rs:747`), so it is the expensive
case. Round 3's own numbers fit this decomposition (inferred from round 3, not measured here, since the
production binary carries no guard): inert 35 057 ns ≈ fixed 10 µs + walk 25 µs; armed 26 021 ns ≈
fixed 25 µs + seek < 1 µs. The armed arm pays ~2.5× the fixed cost of the path it
replaces — that, not an inert route, is what holds the ratio at ×1.35.

### Recommended mechanism (Гипотеза, not implemented)

Push the posting-list row ids into the preloaded columnar path instead of switching to the row join.
`join_lookup_preloaded_batch` already materialises its columns from a `sel_rids: Vec<u32>` selection
vector (`src/disk/mod.rs:5222`, consumed at `:5433-5523`); the change is to fill that vector from the
secondary index rather than from the block scan. Predicted effect on the bench-shaped fixture, as `J(spread) / (J(clustered) + S)`: ×2.49 at
load 76 (38 824 / (12 722 + 3 665)), ×3.43 on the dict-clean 10k/40k pair, ×5.70 on the gate binary
at load 160 (183 241 / (30 922 + 1 224)). Every run clears the ×2 bar, but the figure tracks host
load — the long walk inflates more than the short fixed part — so it is a direction, not a measured
ceiling. It needs a build and a quiet host; the round-3 bar (≥ 2×, outside the control band, 10/12)
is unchanged.

### Discarded measurements, kept on the record

- A 10-order "tiny left" fixture never reached the disk tier — `compact` produced no `orders`
  segment — so its 0.9 µs join measured the hot path. The spread-vs-clustered pair replaced it.
- The first 40k spread fixture encoded `user_id` as TextZstd (4000 distinct values) while every
  other fixture used TextDict; its join cost 5 789 943 ns and produced a bogus "join grows ×21 with
  table size" reading. Rebuilt with 901 distinct values (TextDict) it costs 682 581 ns.
- `walk(40k) / walk(10k)` = 12.6 where linearity predicts 4.0. Under load 76 with per-pair spreads
  of 3–10× this is undetermined; no superlinearity is asserted in either direction.

### Confirmation on the gate binary (2026-12-06, 01:06)

The probes above ran on a release binary from 21:20, whose query path is identical to the gate tree
(`src/exec/join.rs` == HEAD; the `src/disk/mod.rs` diff is confined to portable-snapshot/backup
code). The gate's own `cargo build --locked --release -p lin` finished at 01:06 and the key probe was
repeated on that binary, at load 160 instead of 76 — absolute figures inflate ~4.7x, ratios hold:

| fixture | join, min of 8 | seek, min of 8 |
|---|---|---|
| spread 10k | 183 241 ns | 2 399 ns |
| clustered 10k | 30 922 ns | 1 224 ns |
| spread 40k (TextZstd) | 9 300 314 ns | 2 626 ns |
| clustered 40k | 29 023 ns | 2 094 ns |

Seek stays flat (40k/10k = 1.09 on the spread pair) and the spread/clustered join ratio stays at 5.9.
Both headline claims therefore hold on the tree the gate verified.
