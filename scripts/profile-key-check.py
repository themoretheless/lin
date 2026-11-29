from itertools import permutations
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

orders = list(permutations(("ordered", "late", "shuffled")))
results = []
for i in range(24):
    for size in (1000, 10000):
        for order in orders[i % 6]:
            with TemporaryDirectory() as path:
                run = subprocess.run(["target/release/embedded-native", "lin-wal", str(size), "1", path],
                                     env=dict(os.environ, LIN_BENCH_KEY_ORDER=order),
                                     capture_output=True, text=True, check=True)
            lines = run.stderr.splitlines()
            start = lines.index("insert-start") + 1
            end = next(i for i in range(start, len(lines)) if lines[i].startswith("lin "))
            phases = [line.split() for line in lines[start:end]]
            checks = [int(ns) for label, ns, *rest in phases if label == "unique" and rest == ["true"]]
            syncs = [int(ns) for label, ns, *rest in phases if label == "sync"]
            assert len(checks) == 1 and syncs, phases
            _, prepare, insert = lines[end].split()
            results.append(dict(block=i, rows=size, order=order, unique_ns=checks[0],
                                sync_ns=syncs, prepare_ns=int(prepare), insert_ns=int(insert)))
Path("unique-results.json").write_text(json.dumps(results))
