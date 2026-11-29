"""Paired complete inserts, with phase markers outside the measured interval."""
import json
import subprocess
from tempfile import TemporaryDirectory
from pathlib import Path

results = []
for pair in range(24):
    for size in (1000, 10000):
        order = ("lin-wal", "sqlite") if pair % 2 == 0 else ("sqlite", "lin-wal")
        times = {}
        for mode in order:
            with TemporaryDirectory() as path:
                run = subprocess.run(
                    ["target/release/embedded-native", mode, str(size), "1", path],
                    capture_output=True, text=True, check=True,
                )
            total, = json.loads(run.stdout)
            lines = run.stderr.strip().splitlines()
            label, first, second = lines.pop().split()
            first, second = int(first), int(second)
            assert label == mode.split("-")[0] and first + second == total
            assert first > 0 and second > 0
            times[mode] = dict(total=total, first=first, second=second)
            if mode == "lin-wal":
                label, check, build, prepare, execute = lines.pop().split()
                assert label == "rows"
                times[mode].update(check=int(check), build=int(build), prepare=int(prepare), execute=int(execute))
                tag, dispatch, indexes, wait = lines.pop().split()
                assert tag == "overlap"
                times[mode].update(dispatch=int(dispatch), indexes=int(indexes), wait=int(wait))
                tag, gather, row_bytes = lines.pop().split()
                assert tag == "gather"
                times[mode].update(gather=int(gather), row_bytes=int(row_bytes))
                tag, spawn, caller, join = lines.pop().split()
                assert tag == "workers"
                times[mode].update(spawn=int(spawn), caller=int(caller), join=int(join))
            assert not lines
        results.append(dict(pair=pair, size=size, order=order, ns=times))
Path("paired-boundaries.json").write_text(json.dumps(results))
