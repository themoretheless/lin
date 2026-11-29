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
            line, elapsed = run.stderr.splitlines()
            label, nanos, checked = line.split()
            assert label == "unique" and checked == "true" and elapsed.startswith("lin ")
            results.append([i, size, order, int(nanos)])
Path("unique-results.json").write_text(json.dumps(results))
