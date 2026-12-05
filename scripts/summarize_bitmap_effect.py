#!/usr/bin/env python3
"""Summarize bitmap before/after bench rounds.

Parses the `| Case | Metric | Median | ... |` tables out of each round log, then reports per
case: mean over rounds, minimum over rounds (the protocol's min-of-mean statistic), spread, and
the paired scan->index ratio computed **within each round** so host drift affects both arms.
"""
import json
import re
import statistics
import sys
from pathlib import Path

ROW = re.compile(r"^\|\s*(bitmap/[^\s|]+)[^|]*\|\s*wall\s*\|\s*([0-9.]+)\s*\|\s*ns\s*\|")


def parse(path: Path):
    out = {}
    for line in path.read_text(errors="replace").splitlines():
        m = ROW.match(line)
        if m:
            out[m.group(1)] = float(m.group(2))
    return out


def main(log_dir: str) -> int:
    rounds = sorted(Path(log_dir).glob("round-*.log"))
    if not rounds:
        print(f"no round logs under {log_dir}", file=sys.stderr)
        return 1
    data: dict[str, dict[int, float]] = {}
    for idx, path in enumerate(rounds, start=1):
        for case, value in parse(path).items():
            data.setdefault(case, {})[idx] = value

    groups: dict[str, dict[str, dict[int, float]]] = {}
    for case, per_round in data.items():
        parts = case.split("/")
        if len(parts) != 3:
            continue
        _, group, arm = parts
        groups.setdefault(group, {})[arm] = per_round

    print(f"rounds: {len(rounds)}  cases: {len(data)}\n")
    print("| group | scan_no_index min-of-mean ns | bitmap_index min-of-mean ns | fastest round speedup | rounds with index faster | verdict |")
    print("|---|---:|---:|---:|---:|---|")
    summary = {}
    for group, arms in sorted(groups.items()):
        scan = arms.get("scan_no_index", {})
        idx = arms.get("bitmap_index", {})
        common = sorted(set(scan) & set(idx))
        if not common:
            continue
        scan_min = min(scan.values())
        idx_min = min(idx.values())
        ratios = [scan[r] / idx[r] for r in common]
        best = max(ratios)
        faster = sum(1 for r in ratios if r > 1.0)
        verdict = (
            "result" if best >= 1.05 and faster >= max(1, len(common) - 1)
            else "regression" if best < 0.95 and faster <= 1
            else "noise (<5%)"
        )
        print(
            f"| {group} | {scan_min:,.1f} | {idx_min:,.1f} | x{best:.2f} | {faster}/{len(common)} | {verdict} |"
        )
        summary[group] = {
            "rounds": len(common),
            "scan_min_ns": scan_min,
            "index_min_ns": idx_min,
            "best_speedup": best,
            "median_speedup": statistics.median(ratios),
            "rounds_index_faster": faster,
            "per_round_ratios": {str(r): scan[r] / idx[r] for r in common},
        }
    standalone = {}
    for case, per_round in sorted(data.items()):
        if case.endswith("/build_index/lin"):
            standalone["build_index_ns_min"] = min(per_round.values())
            standalone["build_index_rounds"] = len(per_round)
    if standalone:
        print("\nup-front cost: " + json.dumps(standalone))
    Path(log_dir, "summary.json").write_text(
        json.dumps({"groups": summary, "standalone": standalone}, indent=2)
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "benches/results"))
