"""Compare the join-pushdown ceiling probe arms.

Rows look like: `| compare/join_inner/lin [candidate] | wall | 194898.3750 | ns | ... | 8 | 1 |`.
Takes the minimum of the per-round sample means per case, reports the paired ratio and how many
rounds agree on direction. Peer arms (sqlite/duckdb) are unaffected by the patch and act as drift
controls: any movement there is host state, not the pushdown.
"""

import re
import sys
from pathlib import Path

ROW = re.compile(r"^\| (compare/\S+) \[candidate\] \| wall \| ([0-9.]+) \| ns \|")

# Cases the probe can reach. Everything else in the same run is a reference: peers (sqlite/duckdb)
# move with host state only, and the other lin cases have predicates the collector cannot index.
TARGETS = ("join_pushdown/lin", "join_pushdown_generic/lin")

# A/A in the extended round, so there it is a leak check and not a target: join_disk_batch streams a
# flat equality through scan_cells (zone-map pruning) and reaches the query_filter seek only for
# nested-field predicates. Round 3 wires that route, so the same case is scored as a target when the
# logs come from seek-routed arms (PREFIX=seek-).
UNREACHABLE = ("cold_join_pushdown/lin",)
SEEK_ROUTED_PREFIX = "seek-"

# Round 3 arms differ only in how the disk join reads its left side, so the two indexed in-memory cases
# above and the unfiltered / non-indexed cold join cases are A/A leak checks there, not targets.
SEEK_TARGETS = ("cold_join_pushdown/lin",)
SEEK_AA = ("cold_join_filter/lin", "cold_join_inner/lin") + TARGETS


def role(case: str) -> str:
    name = case.split("/", 1)[1] if case.startswith("compare/") else case
    if name.endswith(("sqlite", "duckdb", "postgres", "mysql", "hashmap")):
        return "control"
    if prefix.startswith(SEEK_ROUTED_PREFIX):
        if name in SEEK_TARGETS:
            return "target"
        if name in SEEK_AA:
            return "lin-aa"
        return "lin-untouched"
    if name in UNREACHABLE:
        return "lin-aa-gated"
    if name in TARGETS:
        return "target"
    return "lin-unreach"


def collect(arm: str, prefix: str) -> dict[str, list[float]]:
    out: dict[str, list[float]] = {}
    for log in sorted(Path(sys.argv[1]).glob(f"{prefix}{arm}-r*.log")):
        for line in log.read_text().splitlines():
            m = ROW.match(line)
            if m:
                out.setdefault(m.group(1), []).append(float(m.group(2)))
    return out


prefix = sys.argv[2] if len(sys.argv) > 2 else ""
off = collect("nopush", prefix)
on = collect("push*", prefix)
header = f"{'case':44} {'role':13} {'pushdown ns':>12} {'no-pushdown ns':>15} {'gain %':>8} {'rounds on<off':>14}"
print(header)
print("-" * len(header))
gains: dict[str, float] = {}
for case in sorted(on, key=lambda c: (role(c) != "target", role(c) != "control", c)):
    a, b = on[case], off.get(case, [])
    if not a or not b:
        continue
    best_on, best_off = min(a), min(b)
    pairs = min(len(a), len(b))
    faster = sum(1 for i in range(pairs) if a[i] < b[i])
    gain = (best_off - best_on) / best_off * 100
    gains[case] = gain
    note = f"  ratio x{best_off / best_on:.2f}" if role(case) == "target" else ""
    print(f"{case:44} {role(case):13} {best_on:12.1f} {best_off:15.1f} {gain:+8.1f} {faster:>9}/{pairs}{note}")

control = [g for c, g in gains.items() if role(c) == "control"]
if control:
    print(
        f"\ncontrol gain range over the same rounds: {min(control):+.1f}% .. {max(control):+.1f}%"
        "  (a lin delta must clear this band)"
    )
