import json
import subprocess
import tempfile


def measure(connection, worker, output, env):
    samples = []
    for n in (1000, 10000, 100000):
        rows = [(f"d-{i}", f"bench://{i}", "rag" if i%2==0 else "sys",
                 f"doc {i} " + ("wal note" if i%10==0 else "plain"), 123456, f"body {i}", "wiki") for i in range(n)]
        for rep in range(12):
            sample = dict(n=n)
            for engine in (("lin", "mssql") if rep%2==0 else ("mssql","lin")):
                if engine == "lin":
                    with tempfile.TemporaryDirectory() as d:
                        sample[engine] = int(subprocess.check_output([worker,d,str(n)]))
                else:
                    with connection.cursor() as c:
                        c.execute("CREATE TABLE dbo.docs(id nvarchar(64) PRIMARY KEY,uri nvarchar(128) UNIQUE,wing nvarchar(16),title nvarchar(128),ts bigint,body nvarchar(128),layer nvarchar(16))")
                        c.execute("CREATE INDEX docs_wing_ts ON dbo.docs(wing,ts)")
                        sample[engine] = int(subprocess.check_output([worker.with_name("mssql-full"), str(n)], env=env))
                        c.execute("SELECT id,uri,wing,title,ts,body,layer FROM dbo.docs")
                        assert sorted(c.fetchall()) == sorted(rows)
                        c.execute("DROP TABLE dbo.docs")
            samples.append(sample)
            (output/"tcp-pairs.json").write_text(json.dumps(samples))
