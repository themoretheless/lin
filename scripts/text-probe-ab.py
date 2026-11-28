import os
from subprocess import run
from tempfile import TemporaryDirectory
from itertools import permutations
from statistics import median
import json
from pathlib import Path
base='target/release/control'
program={'base':base,'copy':'target/release/embedded-native','sqlite':base}
sizes=(1000,1500,2047,2048,4095,4096,10000)
rows=[]
for i in range(24):
 for n in sizes:
  group={}
  for k in list(permutations(program))[i%6]:
   with TemporaryDirectory() as path:
    r=run([program[k], 'sqlite' if k=='sqlite' else 'lin-wal',str(n),'1',path],env=dict(os.environ, **({"LIN_BENCH_DICT":"1"} if k=="copy" else {})),capture_output=True,text=True,check=True)
   total,=json.loads(r.stdout)
   _,a,b=r.stderr.split()
   assert int(a)+int(b)==total
   group[k]=[int(a),total]
  rows.append([i,n,group])
Path('text-probe-results.json').write_text(json.dumps(rows))
for n in sizes:
 groups=[g for _,size,g in rows if size==n]
 for k,j in [('base',0),('base',1),('sqlite',1)]:
  ds=[g['copy'][j]-g[k][j] for g in groups]
  print(n,k,j,median(ds)/1e6,sum(d<0 for d in ds))
