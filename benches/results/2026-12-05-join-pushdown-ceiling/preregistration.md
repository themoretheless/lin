# Pre-registered verdict (written before the baseline arm ran)

Ceiling probe: `JOIN_PUSHDOWN = false` replaces the four `pick_index_with_coverage` calls in
src/exec/join.rs (544, 3663, 4183, 4816) with a constant-folded `None`. Patched source sha256
93134041a061085b1cfe43a85bf236cf51abb7d9193fcd2a08e88b9a2e221287, restored original sha256
ac3f543f5c62df2707dc0f37e0537d7782f2557f3f5a41a96ea0f7fed5d52c39 (verified by copy, not git).
Five rounds each arm, `--filter join --profile quick`, one prebuilt binary per arm. Peer arms
(sqlite/duckdb) are unaffected by the patch and serve as the drift control.

- lin arm differs by < 5% on min-of-mean -> verdict: no measurable effect. The pushdown is then
  described as a wired code path, never as a proven speedup.
- >= 5% and same direction in >= 4/5 rounds -> verdict: effect exists, quantified per case.
- anything else -> undetermined, do not act.

## Amendment, same day (appended, not a rewrite)

The block design above is confounded and its numbers are superseded. Each arm ran as five back to
back rounds in a separate time block, and the arms that the patch cannot touch moved with it:
`join_inner/sqlite` -11.3%, `cold_join_inner/sqlite` -10.5%, `join_filter/sqlite` -19.9%,
`join_filter/duckdb` -13.7% in the second block. A ~10-20% host drift across blocks is larger than
the lin deltas being read, so the block table (`summary.txt`) cannot support any of the three
verdicts. Recorded as a failed protocol, not as a finding.

Redone as an interleaved A/B from two saved prebuilt binaries (`bin-nopush` sha256
538cc5132220f761c2b627d679ef1cf9260cecc348425ad1a5530bfe13f0b0c5, `bin-pushdown` sha256
a7572d35e8c9f5fc0eecbb1d863b24cfd1cef5516ed22e1e82f4f88eebe6b4b2 — distinct, so the two arms are not
the same binary re-hashed), order flipping with round parity, 12 rounds per arm, `scripts/bench_join_pushdown_ab.sh`.
The same thresholds apply; sqlite/duckdb cases are the control, and a lin delta only counts if it
clears the control movement in the same rounds.

## Amendment 2, same day (appended, not a rewrite)

The 12-round interleaved A/B above was still an A/A run: `benches/compare.rs:803` indexes only
`orders [user_id]`, while every join fixture filters on `total`, so `pick_index_with_coverage`
returned `None` in both arms and the lin rows measured compiler noise. `compare/join_pushdown/lin`
(equality on the indexed `user_id`) was added to the bench, both arms were rebuilt from the same
patch pair, and the 12-round interleaved protocol was repeated unchanged. New pair: `bin-pushdown`
sha256 51f493cc5cb546535417a292622e330628084304df85f6a649a2698b68fb9144, `bin-nopush` sha256
78f1bc17175acdd82808c44deaa1220552e69b01e2a4ede12de0bde5c95733b4 — distinct. The thresholds are
unchanged and are applied to `summary-ab.txt` in `report.md`.

## Amendment 3, same day — written before either new arm was timed

The 31.12× in `report.md` belongs to the specialized `orders`/`users` path only. Two sites were left
unmeasured, and the goal ("compare before/after") is not closed while they are. This round measures
both, with new cases added to `benches/compare.rs` and both arms rebuilt from scratch.

Scope of the extended probe:

1. `src/exec/join.rs` as in Amendment 2 (sites 544, 3663, 4183, 4816), source sha before patch
   `ac3f543f5c62df2707dc0f37e0537d7782f2557f3f5a41a96ea0f7fed5d52c39`.
2. `src/disk/mod.rs`, **only** the `extract_index_pushdown` call inside `query_filter` (line 7533) is
   gated. `has_index_pushdown` (5609) is left live on purpose: gating it would also change cold
   *filter* queries and confound the cold join reading. Source sha before patch
   `f1dededba80fe5ad3f811a65fa3934c46dcab2f35a0ca2b55b395b51be982f9b`.

New cases: `compare/join_pushdown_generic/lin` (1 000 suppliers, 10 000 parts, `index parts [sid]`,
`sid == "s-42"`, 10 rows out) and `compare/cold_join_pushdown/lin` (the existing cold fixture, which
already declares `index orders [user_id]` before loading, same equality predicate).

Verdict thresholds are unchanged: `< 5%` min-of-mean means no measurable effect; `>= 5%` plus same
direction in `>= 4/5` (here `>= 10/12`) rounds means the effect is quantified; anything else is
undetermined. The control band printed by `scripts/summarize_join_pushdown.py` is the floor a lin
delta has to clear.

Falsifiable predictions, recorded before measuring:

- **Generic site**: its scan fallback is `ColMirror::select` (`src/exec/mirror.rs:500`), a
  word-parallel bitmap pass over the whole column, not a row loop. So the expected ratio is
  single-digit multiples, far below 31×. If it lands near 31×, the fixture is still caught by the
  specialized guard at `src/exec/join.rs:4140` and the measurement is invalid.
- **Disk site**: only `cold_join_pushdown/lin` may move. If `cold_join_filter/lin` or
  `cold_join_inner/lin` leaves the control band, the gate leaked into the filter path and the round is
  invalid.
- **Either case**: a result inside the control band is reported as "wired code path, no measured
  effect", never as a speedup.

## Amendment 4, same day — the Amendment 3 round is deferred, not run

The host went unusable before the arms could be built: 1-minute load average **403-415 on 16 cores**
with ~300 foreign `cargo`/`rustc` processes (other repositories building release artifacts). The
`cargo build --release --bench compare` for the production arm was killed twice, at 10 and at 45
minutes, still at `Compiling lin`. No number from Amendment 3 exists yet; the two new cases
(`join_pushdown_generic/lin`, `cold_join_pushdown/lin`) are registered in the bench but unmeasured,
and the extended probe was never applied to `src/`.

Nothing in this directory should be read as a generic-site or disk-site result. The only measured
result here remains `compare/join_pushdown/lin` at 31.12x.

`scripts/bench_join_pushdown_ab.sh` now refuses to run under load (abort, exit 3, unless
`SKIP_LOAD_CHECK=1`), so a saturated host cannot produce a table by accident. Verified while load was
403: it aborted before launching either binary. The deferred round is expected to be a normal
build-and-run of both arms once the host is quiet; the thresholds and predictions above are unchanged.

Later the same day, while the host was still at load 503 (248 foreign `cargo`/`rustc`): the two new
cases were compile-verified, which is the part of Amendment 3 that does not need a quiet machine —
`cargo check --benches` finished the dev profile in 18m24s with no errors, only the pre-existing
`proc-macro-error2` future-incompat warning. So the remaining work is exactly two release builds plus
12 interleaved rounds. The guard also gained a non-macOS core count (`nproc`/`getconf` fallback) and a
comma strip so the `uptime` parse works on Linux load strings; re-verified by running it at load 511
(abort, exit 3) and by parsing both uptime formats into a bare number. The unconditional plan print in
the fixture was then made opt-in (`LIN_BENCH_PLAN=1`, `benches/compare.rs:832-839`), and that edit is
compile-verified too: `cargo check --bench compare` finished the dev profile in 21m07s, no errors.

## Amendment 5, same day — the deferral is lifted, the round runs under load

Waiting for a quiet host is not an option here: the machine is shared with other long builds and the
measurement is worth more in the hand than the load average. Amendment 4's abort stays as the default
(a bare run cannot silently produce a table), but this round runs deliberately with
`SKIP_LOAD_CHECK=1`, and every figure it yields is labelled **contention-inflated**.

What still makes the reading valid under load, and what does not:

- Absolute ns/op is **not** comparable to the 31.12× round or to any other day's numbers; it is only
  recorded with its load covariate (`uptime` captured at arm build and at each round).
- The paired ratio **is** still meaningful, because the two arms alternate round by round with order
  flipping on parity, so both see the same interference, and because the sqlite/duckdb cases in the
  same logs measure whatever the interleaving does not cancel. A lin delta only counts if it clears
  that control band, and the band is expected to be wider than the quiet-host ±30%.
- If the control band grows so wide that the lin delta cannot clear it, the verdict is **undetermined
  under contention**, written as such. That is a measurement outcome, not a reason to discard the run.

The patch is applied by `scripts/probe_join_pushdown_patch.py` (`apply` / `status` / `restore --from`).
Its anchors were dry-run on copies first: exactly 4 join sites and exactly 1 disk site match, the disk
anchor `extract_index_pushdown(table, p, now_ms)` is unique because the 5609 call passes `pred`, so
`has_index_pushdown` cannot be gated by accident. `apply` refuses to patch anything that is not the
recorded pristine sha, and `restore` refuses a backup whose sha does not match before writing it
(verified: it aborted on a tampered backup and left the tree pristine).

### Routing check, written after the patch was applied and before any nopush row existed

Reading the callers settled the disk-site question the code, not by argument. `has_index_pushdown`
(`src/disk/mod.rs:5603`) has exactly one non-test caller, `src/exec/join.rs:3614`, and its result is
used negated there: that cold join branch runs only when the predicate *cannot* be index-pushed. So
with 5609 live and 7533 gated, the cold pushdown query still skips the `:3614` branch and still
enters `query_filter`, where its own seek is now folded to `None` and it scans. That is the reading
Amendment 3 wanted: the round measures the cost of the seek inside `query_filter` with routing held
constant. Had 5609 been gated too, the query would have moved to a different branch and the delta
would have been a routing change, not a lost seek.

Expected ordering, from that: `cold_join_pushdown/lin` should show the largest effect (arm A sanity
143,488 ns, and the fallback is a cold scan), `join_pushdown_generic/lin` the smallest (arm A sanity
5,715 ns, fallback `ColMirror::select`), `join_pushdown/lin` reproducing the quiet-host 31.1x at a
contention-inflated absolute (arm A sanity 3,617 ns against 2,810 ns on the earlier round).

### The arm-freshness guard I added was wrong, and it fired before the round could

The extended round was launched, and the script aborted with `bin-nopush is older than
src/exec/join.rs`. That check was mine, added an hour earlier to stop a Dec-3 binary (silently still in
`target/release`) from being quoted as a fresh arm. It is backwards for this protocol: restoring the
probe by copy rewrites `src/exec/join.rs` with a *newer* timestamp than the binary built from the
patched file, so any arm produced by apply-build-restore always fails it. The abort was correct as a
signal that something was off, wrong as a verdict.

Replaced by what actually establishes identity: `arms-manifest.txt` records each arm's binary sha plus
the sha of the engine sources at build time (`bin-pushdown` from pristine `ac3f543f`/`f1dededb`,
`bin-nopush` from patched `e9baf0e6`/`6f9c7b56`), and the mtime check now runs only against
`benches/compare.rs`, which the probe never touches and which both arms share (`6530d699…`, so the arms
differ in the engine only). The manifest is echoed into the head of every round log, so each artifact
carries its own provenance. Missing manifest now aborts too, because an A/B with no recorded source
identity is not quotable at all.

## Amendment 6, same day — round 2 ran, and the cold prediction was invalid rather than wrong

The round ran under Amendment 5's terms: `SKIP_LOAD_CHECK=1 PREFIX=ext- ROUNDS=12`, both arms built
from the same `benches/compare.rs` (`6530d699…`), load 250–547 on 16 cores, 41 case rows per log.

Against the Amendment 3 predictions:

- `join_pushdown/lin` reproduced the quiet-host effect: ×44.28 min-of-mean, 12/12 same direction,
  per-round median 44.3. The absolute moved the way contention predicts — fast arm +5.8%, slow arm
  +50% — so **×31.1 from the quiet round stays the estimate**, not ×44.
- `join_pushdown_generic/lin` came in single-digit as predicted (×5.87, 12/12, median 5.5), which was
  the falsifiable part: the prediction rested on the fallback being `ColMirror::select` rather than a
  row scan, so hitting it also confirms the fixture bypassed the `orders`/`users`/`user_id` guard.
- `cold_join_pushdown/lin` was predicted to show the **largest** effect. The prediction is void, not
  falsified: the case turned out to be A/A at the gated site. `join_disk_batch`
  (`src/exec/join.rs:4348`) streams the left side through `scan_cells` (`:4520`, `:4551`) →
  `scan_filter_late` zone-map pruning (`src/disk/mod.rs:5616`), and reaches `query_filter` — the only
  route to `extract_index_pushdown` (`:7533`) — just at `:4616`, whose comment says *"Predicate on a
  nested field"*. A flat `user_id == "u-42"` never gets there, so both arms executed the same code.

### Two citations in this file were wrong, and they are why the routing check proved the wrong thing

The routing check treated `src/exec/join.rs:3614` as the cold-join branch. It is inside
`try_window_sparse_rows` (`:2354`) and is the only non-definition caller of `has_index_pushdown`; the
disk join does not call it. The round-1 report likewise cited `join_disk_batch` as `:3614`/`:7533`,
and `src/exec/join.rs` has no disk-join code at `:7533` at all (that line is in the tests module).

What the check actually verified — that gating `:7533` does not flip a branch decision — was true and
useful. What it did not verify is the prior question: **does the target case reach the site at all**.
A round can be perfectly interleaved, perfectly provenanced, and still measure nothing because the
patch sits on a road the fixture never takes. The `join_pushdown` story in round 1 was the same failure
mode seen from the other side (fixtures filtering on an unindexed column).

### Standing rule for the next probe round, from these two failures

Before building arms, prove reachability from the fixture to each gated call site by tracing the
dispatch (function → guard → callee) and write the trace into the pre-registration. Where the trace is
ambiguous, settle it with a counter or a `debug_assert`, not with a timing delta. A case whose reach is
unproven is recorded as a control, never as a target. This costs minutes and reads the code; the
alternative costs two 50-minute builds.

Consequence for the catalog: the disk-side pushdown item stays **not proven**. Options are (a) wire a
seek route for flat indexed equality into `join_disk_batch`/`scan_cells` and A/B that, or (b) record
that cold joins are answered by zone-map pruning by design and close the item without a seek number.
Both change production code, so both belong in «На решение», not in this round.

## Amendment 7, same day — round 3 wires the disk route and measures it (pre-registered before the edit)

The host went quiet (1-min load 19–35 against 250–547 earlier) and the volume freed to ~355 Gi, so the
item above is no longer blocked by resources. It moves from «На решение» to **Делать** because the goal
this thread was given is the pushdown catalog item itself, the change is one condition, and the cold
join already has content-equality tests.

### The change, fixed in advance

In `join_disk_batch`, guard the streaming block at `src/exec/join.rs:4453`
(`if right_on_disk && preloaded.is_none()`) with

```rust
filter.is_none_or(|p| !eng.has_index_pushdown(left_name, p, now))
```

so an index-pushable left predicate skips streaming and lands on the route that already exists at
`:4616` (`eng.query_filter(...)` into `left_owned`, declared `:4382`). No new consumer, no new API, no
plan change. The edit is made with the Edit tool, never by script (a scripted replace has corrupted
this tree before).

### Arms and protocol

- `bin-nopush` = production, route OFF: `src/exec/join.rs ac3f543f…`, `src/disk/mod.rs f1dededb…`,
  `benches/compare.rs 6530d699…`, build log `/tmp/seek-base.log`.
- `bin-pushdown` = the same tree plus the one condition above (recorded sha after the edit).
- Both prebuilt before any timing; `PREFIX=seek- ROUNDS=12`; parity-flipped order as in rounds 1–2.
- The load gate stays **on** for this round: it is the round meant to produce an un-inflated disk
  number. If the 1-min load still exceeds `1.25 x cores` when the arms are ready, the run waits rather
  than overriding; if it has to run above the gate, `MAX_LOAD` is raised explicitly, the value is
  written here before the first round, and the verdict then needs **10/12** same-direction rounds
  instead of 8/12.

### Threshold and falsifiable predictions

Target case `cold_join_pushdown/lin`; it counts as an effect only if it clears the concurrent
sqlite/duckdb control band **and** reaches ≥ 2× with 10/12 rounds in one direction.

- If the seek behaves like the in-memory analogue (10 posting positions instead of a 10,000-row stream),
  expect a **large** multiple (≥ 10×), consistent with ×31 specialized / ×5.9 generic.
- If the cold join's cost is dominated by the per-row right-side lookups rather than the left scan,
  expect **single-digit**.
- If the route is not taken as read, or zone-map pruning already skips most blocks, expect **≈ 1.0**.
  Then the change is reverted and the catalog item closes as *"cold joins are answered by zone-map
  pruning, the disk seek is for nested-field predicates"* — a real result, not a failure.

### Known cost, registered before measuring

`query_filter` materializes `Vec<Row>` while streaming pushes cells straight into columns with no
per-row map, so a *low-selectivity* indexed predicate on a cold join can regress. The fixture's
selectivity is 10/10,000 = 0.1%, which favours the seek, and no bench case covers the broad-predicate
cold join. Two consequences, neither of them quiet:
1. this round cannot say anything about the broad case, and a passing round is not license to ship the
   route unconditionally;
2. if the round wins, the follow-up is to gate the route on estimated coverage (the in-memory site
   already has `pick_index_with_coverage`; the disk path would need its equivalent), and that is a
   separate build-and-measure step.
If the round wins and coverage gating is not done, the change stays out of the tree and the report says
so plainly.

## Amendment 8, same day — the reachability pre-check found benchmark scaffolding in production code

Amendment 7's rule ("prove the fixture reaches the site before arming") was applied to round 3 as
written, and it immediately turned up something that is not about timing:

`src/store/checkpoint.rs:1755-1761` hard-codes two pairs into the cold schema on the spill path:

```rust
if name == "docs"   && !schema.indexed_fields.iter().any(|f| f == "uri")     { ... push("uri") }
if name == "orders" && !schema.indexed_fields.iter().any(|f| f == "user_id") { ... push("user_id") }
```

The general mechanism sits directly below it: `:1762-1770` walks `self.extra_indexes` and adds every
declared index field for that collection, and `extra_indexes` is filled by the DDL path itself
(`Pack::SchemaIndex` → `src/store/mod.rs:1567`). So a collection that ran `index orders [user_id]`
already gets `user_id` in `indexed_fields` without the literal names, and the two conditions above are
scaffolding for the benchmark table names that stayed in the shipping checkpoint path.

What it costs, verified in the code rather than assumed: `has_index_pushdown` and
`extract_index_pushdown` consult `manifest.tables[..].indexed_fields` (`src/disk/mod.rs:7963-7970`), so
**any** cold collection named `orders` or `docs` is claimed to have a secondary index it never declared,
and the engine takes pushdown routes for it. It is not a correctness loss: the seek degrades to a scan
when the index is really absent — memtable branch `src/disk/mod.rs:4648`, segment branch `:4725` — so
rows are found either way. The damage is a wrong cost model and extra per-row work behind a route that
promised a posting list, plus behavior keyed on a literal table name in a storage primitive.

Priority P2, volume S, but the removal is a **behavior change** and therefore its own step: it does not
ride along with the round-3 arm (mixing an optimization and a behavior change in one binary would make
both unreadable), and it needs its own build plus `tests/cold_join.rs` / `tests/persist.rs` cold cases
and a `manifest.indexed_fields` assertion. Until then this file and the round-3 numbers must be read
knowing the cold fixture's index comes from the declared-DDL path, not from the hard-code.

## Amendment 9, same day — the round-3 edit site was dead, caught before the arm was built

The Amendment 6 rule caught the registered change itself. `bin-nopush` was built, then the Amendment 7
edit was applied at `src/exec/join.rs:4453` and the pre-arm trace continued instead of stopping at the
edit. It does not reach that line:

- the cold fixture has `JOIN_USERS = 1_000` (`benches/compare.rs:46`);
- `get_or_preload_join_dim` returns `Some` for any right side up to 65,536 rows and only then `None`
  (`src/disk/mod.rs:4946-4948`), so for this fixture `preloaded` is `Some`;
- the registered guard sat on `if right_on_disk && preloaded.is_none()` (`:4453`) — false here, so that
  block never ran, and the round would have measured a second A/A on a branch I had already proven dead.

Where the cold case actually goes: the fast path at `:4387` calls
`DiskEngine::join_lookup_preloaded_batch` (`src/disk/mod.rs:4993`), which reads the left side by walking
segments directly (`'segments: for seg in segs`, with `tombstones.is_dead` per row) and evaluates the
predicate per row. The whole function body contains no `scan_cells`, no `query_filter`, no
`extract_index_pushdown` and no `for_each_by_eq*` call (grep over `4993..5400`: zero hits), so it never
consults a secondary index. It is not unpruned though: it builds `zone_prunable_terms(p, now_ms)`
(`:5111`) and skips whole blocks through `fc.zones()` / `zone_prune.skips(bi)` (`:5235`, `:5251`) over
`ZONE_BLOCK_ROWS` (`:5250`), then checks every row that survives. That walk is the cost the disk round is
supposed to replace, and it is the reason prediction 3 below is live rather than a formality: on a
cold collection whose `user_id` values arrive grouped, zone maps already drop most blocks, so the
posting-list seek may buy little.

**Corrected change, condition unchanged:** the guard moves to the `let`-chain at `:4387` —

```rust
if let Some(ref pre) = preloaded
    && filter.is_none_or(|p| !eng.has_index_pushdown(left_name, p, now))
{
```

A seekable left predicate now skips the segment-scan fast path, falls past `:4453` (still false) onto the
existing route at `:4614-4618`, and the row join at `:4631+` keeps using `preloaded` for the right side.
The only variable between arms is the left-side access method. `rustfmt --edition 2024 --check` is clean
on the file.

Arms: `bin-nopush` is unchanged and valid — sha `33abb00a4ba264bc2682a803744c89113f848eafa14e03abaceccf0343894641`,
built from the pristine tree (`join.rs ac3f543f…`), and the revert of the wrong-site edit was verified by
re-hashing `join.rs` back to `ac3f543f…` before the corrected edit. `bin-pushdown` is being rebuilt from
`04e15133619a3eb0…` (the wrong-site binary was never saved and its build was stopped; one partial build
wasted, no timings taken).

Amendment 7's thresholds, above-gate 10/12 rule, falsifiable predictions and registered cost all stand:
the armed route is still the same `query_filter` seek, only reached from the correct call site.

One consequence to keep in the open column: the `:4453` streaming branch this round originally targeted
serves cold joins whose right side exceeds 65,536 rows. No fixture in this suite has one, so that branch
remains unmeasured after this round, not cleared.

### Round-3 execution note, written before the first round

Arms are built and saved: `bin-nopush 33abb00a4ba264bc…` (tree == HEAD; the only diff in
`src/exec/join.rs` against HEAD is the round-3 guard itself) and `bin-pushdown 6ab39e61dae61a1a…`.
The host is **not** quiet: 1-min load at launch is ~145 against 16 cores, because other sessions are
compiling in this tree's neighbourhood. Per Amendment 7 the gate is therefore raised explicitly rather
than silently skipped:

- `MAX_LOAD=200` for this run only (the gate still evaluates and still aborts above that);
- the verdict bar for `cold_join_pushdown/lin` is **10/12** same-direction rounds, not 8/12;
- absolute ns from this round are not comparable to rounds 1–2 — only paired ratios and the peer band.

Rounds still number 12, order still flips with parity, and the peer sqlite/duckdb cases plus the four
lin cases that cannot reach the guarded branch (`cold_join_filter/lin`, `cold_join_inner/lin`,
`join_pushdown/lin`, `join_pushdown_generic/lin`) are the leak check for this round.

### Tree state at the moment of measuring, and what changed after the arms were built

Both arms predate a concurrent modification of this working tree by another session. Verified by mtime
and sha, not assumed:

- between arm A's build start (19:54) and arm B's build end (21:21) exactly one file under `src/` changed —
  `src/exec/join.rs` at 20:34:55, my own guard — so the two binaries differ by that condition and nothing
  else, and the A/B is internally clean;
- after 21:21 another session rewrote `src/store/checkpoint.rs` (21:46:05, +146/−18 vs HEAD),
  `src/disk/mod.rs` (21:46:26, hunks at `:8083–8236`, the manifest/`indexed_fields` area),
  `src/store/mod.rs` (21:47:17) and `src/exec/mod.rs` (22:12:41), plus `src/async_db.rs`, `src/cluster.rs`,
  `src/migration.rs`, `src/persist/wal_archive.rs`, `src/exec/dml.rs`, `src/exec/tx.rs` and two test files;
- `src/exec/join.rs` is still `e9283db7f3f7b1de108c…`, the sha arm B was built from, so the guarded function
  itself has not moved under the measurement.

Consequences that must travel with the numbers:

1. the round measures the tree as of ~21:20, not the tree as it stands when this file is read — the disk
   manifest and checkpoint paths it depends on have been edited since by someone else;
2. the Amendment 8 step (removing the hard-coded cold `indexed_fields` in `src/store/checkpoint.rs`) is
   **not** done in this session: that file is actively being modified by another session, and editing it
   now risks clobbering their in-flight work. Its line numbers also moved — the hard-code is at
   `:1789-1794` now, not `:1755-1761` as recorded above;
3. correctness runs and the final build/test gate will execute on the *current* tree, i.e. including those
   foreign in-flight edits, so any red there has to be attributed to its actual source before it is called
   a regression of this change.

## Amendment 10, same day — round 3 ran, the bar was not met, and the run is void rather than negative

Outcome against the Amendment 7 bar (above-gate variant: ≥ 2× **and** outside the control band **and**
10/12):

- `cold_join_pushdown/lin`: 26 021.0 ns vs 35 057.2 ns, **+25.8 %, ×1.35, 9/12** — all three conditions
  fail, so the guard at `src/exec/join.rs:4387-4389` is reverted and the file is back at `ac3f543f…`,
  identical to HEAD.
- The run is **void for verdict purposes**, not a falsification: the leak check `cold_join_inner/lin`,
  which executes identical code in both arms, swung per-round from ×0.09 to ×8.38, and
  `cold_join_filter/lin` from ×0.14 to ×2.79. An untouched case moving by a factor of ~90 means the host
  decided every round; the target's own ×0.57…×15.78 spread cannot be separated from drift.
- Prediction status: the ≥ 10× branch did not appear; the *single-digit* and *≈ 1.0* branches both remain
  live and this artifact cannot separate them. The only weak pro-effect signal is 9/12 direction
  agreement against 5, 6, 5 and 8 for the four A/A cases, plus the largest min-of-12 ratio among lin
  cases — suggestive, not evidence.
- Nothing here proves the route fires at all: `explain` prints the same tree in both arms and the engine
  has no counter, so "seek ran" and "guard inert" are indistinguishable from outside.

Follow-up ladder, fixed now so the next round cannot be argued after the fact:

1. **Instrumented probe first, timing second.** Assert the seek route returns the same 10 rows while
   touching ~10 rows instead of ~10 000 (rows-touched counter per route, plus content equality against
   the in-memory answer). Verdict branches:
   - route does not fire → the catalog item closes as *"the cold join answers flat indexed equality with
     a segment walk by design"* and **no** further timing round is spent;
   - route fires and touches ~10 rows → re-run these exact arms on a quiet host with the original bar
     (≥ 2×, outside the control band, 10/12); a failure there is a measured negative, not a void round;
   - route fires but the win is single-digit → still not adopted, because the registered cost stands:
     `query_filter` materializes `Vec<Row>`, so a broad-predicate cold join can regress and the disk
     route has no coverage gating yet.
2. The arms are still on disk (`bin-nopush 33abb00a4ba264bc…`, `bin-pushdown 6ab39e61dae61a1a…`), so a
   quiet re-run costs no build — it only needs a host where an untouched case stops swinging by 90×.

Two defects of my own harness, recorded rather than quietly fixed: the per-round `load:` covariate went to
stdout instead of into the round log (so neither round 2 nor round 3 carries per-round load; the script
now writes it inside the log, after the truncate), and the first `arms-manifest.txt` entry for
`bin-pushdown` carried the wrong-site patch's `join.rs` sha — corrected in a dated block before any
round-3 row was read.

## Amendment 11, 2026-12-06 — rung 1 of the Amendment 10 ladder, answered without a build

The ladder's first rung asked for an instrumented probe (rows touched per route) before any further
timing. No build was made: the production release binary was used through the CLI REPL, and the
question was restated as a **scaling** question, which needs no counter.

**Method.** Per-query cost by N-difference (`(T(n2) - T(n1)) / (n2 - n1)`, so process startup
cancels exactly), 8 interleaved pairs with parity-flipped order per fixture, min-of-8 reported, all
four fixtures measured inside one run so drift hits every arm equally. Fixtures built through the
CLI (`index orders [user_id]` → chunked `insert` via `run --file` → `compact orders`/`compact users`),
each verified to carry one `orders` segment with `sec_user_id.ht` and
`manifest.tables.orders.indexed_fields = ["user_id"]`. Host load 56–76 on 16 cores throughout; every
figure below is contention-inflated and only within-run comparisons are read.

**Verdict: ladder branch 1 ("the route does not fire") is refuted.** The filter-only query
`orders | user_id == "u-42" | { id, user_id, total } | take all` costs the same on every fixture:

| fixture | orders | `user_id` encoding | seek, min of 8 |
|---|---|---|---|
| spread 10k | 10 000 | TextDict | 2 868 ns |
| clustered 10k | 10 000 | TextDict | 3 665 ns |
| spread 40k | 40 000 | TextZstd | 2 500 ns |
| clustered 40k | 40 000 | TextDict | 2 791 ns |

A full segment scan would grow ×4 between the 10k and 40k fixtures; on the spread pair the measured ratio is 2 500 / 2 868 = 0.87. An
earlier, non-interleaved run of the same pair gave B/M = 0.88 (min-of-mean) and 0.83 (mean) — the
direction is stable across both runs. This is consistent with the code path:
`query_filter` → `extract_index_pushdown` (`src/disk/mod.rs:7533`) → `for_each_by_eq_projected`
(`:7626` for a single-key equality, `:7697` in the general key loop) → per-segment posting list
`sec_idx.for_each_key` (`:4543-4780`), never `for rid in 0..seg.meta.row_count`.

**What bounds the win is not the route, it is the fallback the round-3 guard switches to.** The
guard skips `join_lookup_preloaded_batch` and falls through to
`left_owned = Some(eng.query_filter(...))` (`src/exec/join.rs:4615`) and then the row-oriented loop
at `:4631-4657`, which builds the batch with `push_join_batch_row_slots`. The path it leaves is
columnar and zone-map-pruned: `zone_prunable_terms` (`src/disk/mod.rs:5111`),
`ZonePrune::compile` / `zone_prune.skips(bi)` (`:5158-5240`), `ZONE_BLOCK_ROWS = 4096`. Measured
consequence — the join is only expensive when the predicate's hits are spread across blocks:

| fixture | join, min of 8 | seek, min of 8 |
|---|---|---|
| spread 10k | 38 824 ns | 2 868 ns |
| clustered 10k | 12 722 ns | 3 665 ns |
| clustered 40k | 14 636 ns | 2 791 ns |

so the unprunable walk over 10 000 left rows costs ≈ 26 µs, and the fixed part of the pruned path is
≈ 10–13 µs. The bench-shaped fixture (`benches/compare.rs:747`, `user_id = u-{i % 1000}`) is the
spread case, which is why round 3 saw an effect at all. Round 3's own numbers fit this split (inferred from round 3, not measured here, since the
production binary has no guard): inert 35 057 ns ≈ fixed 10 µs + walk 25 µs, armed 26 021 ns ≈
fixed 25 µs + seek < 1 µs — the armed arm
pays roughly 2.5× the fixed cost of the path it replaces, and that is what caps the ratio at ×1.35.

**Registered next step (unchanged bar, new mechanism).** Feed the posting-list row ids into the
preloaded columnar path instead of switching to the row join — `join_lookup_preloaded_batch`
already materialises columns from a `sel_rids: Vec<u32>` selection vector (`src/disk/mod.rs:5222`,
consumed at `:5433-5523`), so the change is to fill that vector from the secondary index rather
than from the block scan. Predicted effect on the bench-shaped fixture, as `J(spread) / (J(clustered) + S)`: **×2.49**
at load 76 (38 824 / (12 722 + 3 665)), **×3.43** on the dict-clean 10k/40k pair, **×5.70** on the
gate binary at load 160 (183 241 / (30 922 + 1 224)). Every run is above the ×2 bar, but the figure
moves with host load because the long walk inflates more than the short fixed part — so this is a
direction, not a measured ceiling. **Гипотеза** — it needs a build and a quiet host, and it is not
implemented here.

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

**Two measurements discarded, recorded rather than deleted.** (a) A 10-order "tiny left" fixture
never reached the disk tier — `compact` left no `orders` segment at all — so its 0.9 µs join
measured the hot path, not the cold one; the spread-vs-clustered pair replaced it. (b) The first
40k spread fixture encoded `user_id` as TextZstd (4000 distinct values) while every other fixture
used TextDict, and its join cost 5 789 943 ns; the "join grows ×21 with table size" reading taken
from it was an encoding artifact, not a size effect. Rebuilt with 901 distinct values (TextDict) the
40k spread join costs 682 581 ns.

**Undetermined, not claimed.** walk(40k) / walk(10k) = 12.6 where linearity predicts 4.0. Under load
76 with per-pair spreads of 3–10× this cannot be separated from scheduling, and no superlinearity is
asserted in either direction.
