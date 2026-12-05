#!/usr/bin/env python3
"""Apply or restore the extended join/disk index-pushdown probe.

Five call sites are gated so each one can be measured without changing anything else:

* `src/exec/join.rs` - the four `crate::index::pick_index_with_coverage` calls (544, 3663, 4183,
  4816). Each becomes `(JOIN_PUSHDOWN.then(|| <call>).flatten())`, and the const is `false`, so the
  whole expression constant-folds to `None` and the operator falls back to `mirror_select` / `Scan`.
* `src/disk/mod.rs` - only the `extract_index_pushdown(table, p, now_ms)` call inside `query_filter`
  (7533). The `has_index_pushdown` call at 5609 takes `pred`, not `p`, so it is not matched by this
  anchor: gating it would also change cold *filter* queries and confound the cold join reading.

Nothing else in the two files is touched, and the patched text carries a `PROBE` marker so a stray
partial patch is visible in `git diff`. The pristine sources are never written by git: restore copies
from a saved file and re-hashes it, refusing unless the sha matches what `apply` recorded.

Usage:
    ./scripts/probe_join_pushdown_patch.py apply
    ./scripts/probe_join_pushdown_patch.py restore --from /tmp/join.rs.orig /tmp/disk-mod.rs.orig
    ./scripts/probe_join_pushdown_patch.py status
"""

import argparse
import hashlib
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
JOIN = ROOT / "src/exec/join.rs"
DISK = ROOT / "src/disk/mod.rs"

# Verified pristine hashes of the two files (see baseline-hashes.txt in the results dir).
JOIN_SHA = "ac3f543f5c62df2707dc0f37e0537d7782f2557f3f5a41a96ea0f7fed5d52c39"
DISK_SHA = "f1dededba80fe5ad3f811a65fa3934c46dcab2f35a0ca2b55b395b51be982f9b"

JOIN_CALL = re.compile(r"crate::index::pick_index_with_coverage\(([^\n]*)\)")
DISK_CALL = re.compile(r"self\.extract_index_pushdown\(table, p, now_ms\)")
JOIN_CONST = (
    "\n// PROBE(join-pushdown): constant-folded gate for the ceiling A/B. Not for a commit.\n"
    "const JOIN_PUSHDOWN: bool = false;\n"
)
DISK_CONST = (
    "\n// PROBE(join-pushdown): gates only query_filter's own seek, not has_index_pushdown.\n"
    "const DISK_JOIN_PUSHDOWN: bool = false;\n"
)
MARKER = "PROBE(join-pushdown)"


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def die(msg: str) -> None:
    sys.exit(f"ABORT: {msg}")


def apply() -> None:
    if sha(JOIN) != JOIN_SHA:
        die(f"{JOIN} is not the pristine probe base (sha {sha(JOIN)[:16]}, expected {JOIN_SHA[:16]})")
    if sha(DISK) != DISK_SHA:
        die(f"{DISK} is not the pristine probe base (sha {sha(DISK)[:16]}, expected {DISK_SHA[:16]})")

    join_text = JOIN.read_text()
    n = len(JOIN_CALL.findall(join_text))
    if n != 4:
        die(f"expected 4 join pushdown call sites, found {n}")
    patched = JOIN_CALL.sub(lambda m: f"(JOIN_PUSHDOWN.then(|| {m.group(0)}).flatten())", join_text)
    patched += JOIN_CONST
    JOIN.write_text(patched)

    disk_text = DISK.read_text()
    n = len(DISK_CALL.findall(disk_text))
    if n != 1:
        die(f"expected exactly 1 gated disk call site, found {n}")
    disk_patched = DISK_CALL.sub("(DISK_JOIN_PUSHDOWN.then(|| self.extract_index_pushdown(table, p, now_ms)).flatten())", disk_text)
    disk_patched += DISK_CONST
    DISK.write_text(disk_patched)

    if patched.count("JOIN_PUSHDOWN.then(||") != 4:
        die("join patch did not land on all four sites")
    print(f"applied. join.rs sha  {sha(JOIN)[:16]}")
    print(f"         disk/mod.rs sha {sha(DISK)[:16]}")
    print("next: cargo build --release --bench compare, then restore before anything else.")


def restore(from_join: str, from_disk: str) -> None:
    for src, dst, want in ((from_join, JOIN, JOIN_SHA), (from_disk, DISK, DISK_SHA)):
        p = Path(src)
        if not p.is_file():
            die(f"backup {p} is missing")
        got = sha(p)
        if got != want:
            die(f"backup {p} has sha {got[:16]}, expected {want[:16]} - refusing to install it")
        shutil.copyfile(p, dst)
        if sha(dst) != want:
            die(f"{dst} did not come back byte-identical")
        print(f"restored {dst} to {want[:16]}")


def status() -> None:
    for path, want in ((JOIN, JOIN_SHA), (DISK, DISK_SHA)):
        text = path.read_text()
        state = "PATCHED" if MARKER in text else ("pristine" if sha(path) == want else "DIVERGED")
        print(f"{str(path.relative_to(ROOT)):20} {state:8} {sha(path)[:16]}")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["apply", "restore", "status"])
    ap.add_argument("--from", dest="srcs", nargs=2, metavar=("JOIN_RS", "DISK_MOD_RS"), default=None)
    args = ap.parse_args()
    if args.cmd == "apply":
        apply()
    elif args.cmd == "status":
        status()
    else:
        if not args.srcs:
            die("restore needs --from <join.rs backup> <disk/mod.rs backup>")
        restore(*args.srcs)


main()
