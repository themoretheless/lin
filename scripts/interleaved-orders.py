import json
import os
from itertools import permutations
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

orders = list(permutations(("ordered", "late", "shuffled")))
data = []
for block in range(48):
    for size in ((1000, 10000) if block % 2 == 0 else (10000, 1000)):
        for position, order in enumerate(orders[block % 6]):
            env = dict(os.environ, LIN_BENCH_KEY_ORDER=order, LIN_EXTRA_DIR=str(Path(os.environ["RUNNER_TEMP"]) / order))
            times = {}
            # Each key order sees all six engine permutations eight times.
            schedule = list(permutations(("baseline", "candidate", "sqlite")))
            engines = schedule[block % 6]
            for engine in engines:
                binary = Path(os.environ["RUNNER_TEMP"]) / ("baseline" if engine == "sqlite" else engine)
                mode = "sqlite" if engine == "sqlite" else "lin-wal"
                with TemporaryDirectory() as path:
                    raw = subprocess.check_output([str(binary), mode, str(size), "1", path], env=env)
                total, = json.loads(raw)
                times[engine] = total
            data.append([block, size, order, position, engines, times])
Path("interleaved-orders.json").write_text(json.dumps(data))
