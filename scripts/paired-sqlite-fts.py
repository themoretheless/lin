from itertools import permutations
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

orders = list(permutations(("lin-wal", "sqlite", "sqlite-fts")))
results = []
for pair in range(24):
    for size in (1000, 10000):
        group = {}
        for engine in orders[pair % len(orders)]:
            with TemporaryDirectory() as path:
                output = subprocess.check_output(["target/release/embedded-native", engine, str(size), "1", path], text=True)
            total, = json.loads(output)
            group[engine] = total
        results.append([pair, size, group])
Path("fts-results.json").write_text(json.dumps(results))
