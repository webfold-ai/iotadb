"""Exact paired sign-flip test. Each seed is a block across all nine cells.
The null assumes joint symmetry of per-seed paired differences.
Use the maximum absolute standardized sum over nine cells and two outcomes.
"""
import csv,itertools,math,statistics,sys
rows=list(csv.DictReader(open(sys.argv[1])))
cells={}
for r in rows:
 for metric in ["ns","slots"]:
  key=(int(r["n"]),int(r["edits"]),metric)
  seed=int(r["seed"])
  d=cells.setdefault(key,{})
  assert seed not in d
  a=int(r["scan_"+metric])
  b=int(r["delta_"+metric])
  d[seed]=math.log(a/b) if metric=="ns" else a-b
assert len(cells)==18 and all(set(d)==set(range(1,13)) for d in cells.values())
scores={}
for key,d in cells.items():
 norm=math.sqrt(sum(x*x for x in d.values())) or 1
 scores[key]=[d[i]/norm for i in range(1,13)]
maxima=[max(abs(sum(s*x for s,x in zip(signs,v))) for v in scores.values())
        for signs in itertools.product((-1,1),repeat=12)]
for k,v in scores.items():
 p=sum(x>=abs(sum(v))-1e-12 for x in maxima)/len(maxima)
 m=statistics.median(cells[k].values())
 print(*k,"median",round(math.exp(m) if k[2]=="ns" else m,3),"adjusted_p",round(p,6))
