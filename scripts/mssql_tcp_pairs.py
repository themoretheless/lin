import json
import subprocess
import tempfile


def measure(connection, worker, output, env):
    samples = []
    for n in (1000, 10000, 100000):
        for rep in range(12):
            sample = dict(n=n)
            for engine in (("lin", "mssql") if rep%2==0 else ("mssql","lin")):
                if engine == "lin":
                    with tempfile.TemporaryDirectory() as d:
                        sample[engine] = int(subprocess.check_output([worker,d,str(n)]))
                else:
                    sample[engine] = int(subprocess.check_output(
                        [worker.with_name("sql-tcp-full"), "mssql", str(n)], env=env))
            samples.append(sample)
            (output/"tcp-pairs.json").write_text(json.dumps(samples))
