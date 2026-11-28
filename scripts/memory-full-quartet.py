from pathlib import Path
from tempfile import TemporaryDirectory
from itertools import permutations
from statistics import median
import subprocess,json
modes=['lin-memory','lin-wal','sqlite-memory','sqlite']
rows=[]
orders=list(permutations(modes))
for i in range(24):
 for n in (1000,10000):
  t={}
  for mode in orders[(i*7)%24]:
   with TemporaryDirectory() as d:
    r=subprocess.run(['target/release/embedded-native',mode,str(n),'1',d],capture_output=True,text=True,check=True)
   total,=json.loads(r.stdout)
   _,a,b=r.stderr.split()
   assert int(a)+int(b)==total
   t[mode]=total
  rows.append([i,n,t])
Path('memory-full-quartet.json').write_text(json.dumps(rows))
for n in (1000,10000):
 g=[t for _,size,t in rows if size==n]
 for a,b in [('lin-memory','sqlite-memory'),('lin-wal','sqlite'),('lin-wal','lin-memory'),('sqlite','sqlite-memory')]:
  ds=[t[a]-t[b] for t in g]
  print(n,a,b,round(median(ds)/1e6,3),sum(d<0 for d in ds))
 print('interaction',round(median((t['lin-wal']-t['sqlite'])-(t['lin-memory']-t['sqlite-memory']) for t in g)/1e6,3))
