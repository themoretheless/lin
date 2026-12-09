#!/usr/bin/env python3
"""Summarize durability bench rounds: per-case min/median and paired per-round ratios."""
from __future__ import annotations

import glob
import json
import statistics
import sys
from pathlib import Path

PREFIX = "durability/"


def per_case_ns(run_path: Path) -> dict[str, float]:
    data = json.loads(run_path.read_text())
    if data.get("status") != "complete":
        raise SystemExit(f"{run_path}: status {data.get('status')!r}, not complete")
    samples: dict[str, list[float]] = {}
    for obs in data.get("observations", []):
        if obs.get("metric") != "wall":
            continue
        if (obs.get("availability") or {}).get("state") != "available":
            raise SystemExit(f"{run_path}: unavailable observation for {obs.get('case')}")
        ops = int(obs["operations"])
        if ops <= 0:
            raise SystemExit(f"{run_path}: nonpositive operations")
        samples.setdefault(obs["case"], []).append(float(obs["value"]) / ops)
    return {case: statistics.fmean(values) for case, values in samples.items()}


def short(case: str) -> str:
    return case[len(PREFIX):] if case.startswith(PREFIX) else case


def main(rounds_dir: str) -> None:
    paths = sorted(glob.glob(str(Path(rounds_dir) / "run-*.json")))
    if not paths:
        paths = sorted(glob.glob(str(Path(rounds_dir) / "durability-round-*" / "run.json")))
    if not paths:
        raise SystemExit(f"no run.json under {rounds_dir}")
    rounds = [per_case_ns(Path(p)) for p in paths]

    cases = sorted({case for r in rounds for case in r})
    print(f"Rounds: {len(rounds)}\n")
    header = "| Case | " + " | ".join(f"r{i + 1}" for i in range(len(rounds))) + " | min | median |"
    print(header)
    print("|---|---:|" * (len(rounds) + 2))
    for case in cases:
        values = [r[case] for r in rounds if case in r]
        cells = " | ".join(f"{v:,.1f}" for v in values)
        print(f"| `{short(case)}` | {cells} | {min(values):,.1f} | {statistics.median(values):,.1f} |")

    def paired(a: str, b: str, label: str) -> None:
        ratios = [r[a] / r[b] for r in rounds if a in r and b in r]
        if not ratios:
            return
        print(
            f"\n{label}: per-round {', '.join(f'{x:.2f}x' for x in ratios)}; "
            f"min {min(ratios):.2f}x, median {statistics.median(ratios):.2f}x"
        )

    paired(PREFIX + "reverse_alias/open_chain_32", PREFIX + "reverse_alias/open_flat_32", "chain32/flat32")
    paired(PREFIX + "reverse_alias/open_chain_64", PREFIX + "reverse_alias/open_flat_32", "chain64/flat32")
    paired(PREFIX + "reverse_alias/open_chain_64", PREFIX + "reverse_alias/open_chain_32", "chain64/chain32")
    paired(PREFIX + "wal_frame/aead_seal_4kb", PREFIX + "wal_frame/plain_encode_4kb", "aead_seal/plain_encode 4kb")

    # Flush cost model T(n) = commit + n * per_doc, solved per round from 1-doc and 128-doc flushes.
    one = PREFIX + "lsm_manifest/flush_1_docs"
    many = PREFIX + "lsm_manifest/flush_128_docs"
    if all(one in r and many in r for r in rounds):
        print("\nFlush cost model `T(n) = commit + n * per_doc` (ns, per round):")
        commit, per_doc = [], []
        for r in rounds:
            d = (r[many] - r[one]) / 127.0
            c = r[one] - d
            commit.append(c)
            per_doc.append(d)
        print(f"- commit/`save_manifest` intercept: {', '.join(f'{v:,.0f}' for v in commit)}")
        print(f"- per-document segment build: {', '.join(f'{v:,.0f}' for v in per_doc)}")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".")
