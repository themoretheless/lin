import json
import subprocess
import tempfile


def measure(worker, output, env):
    samples = []
    for rows in (1000, 10000, 100000):
        for repetition in range(12):
            sample = {"n": rows}
            order = ("lin", "mssql") if repetition % 2 == 0 else ("mssql", "lin")
            for engine in order:
                if engine == "lin":
                    with tempfile.TemporaryDirectory() as directory:
                        elapsed = subprocess.check_output([worker, directory, str(rows)])
                else:
                    elapsed = subprocess.check_output(
                        [worker.with_name("sql-tcp-full"), "mssql", str(rows)], env=env
                    )
                sample[engine] = int(elapsed)
            samples.append(sample)
            (output / "tcp-pairs.json").write_text(json.dumps(samples))
