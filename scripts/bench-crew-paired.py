"""Run beside bench-cocoindex-crew.py. Argument is the Rust example binary."""
from pathlib import Path
import sys, tempfile, os, subprocess, statistics, collections, time
bin_path = Path(sys.argv[1]).resolve()
oracle = Path(__file__).resolve().with_name("bench-cocoindex-crew.py")
results = collections.defaultdict(list)
for i in range(7):
    for kind in (["rust", "coco"] if i%2 else ["coco", "rust"]):
        with tempfile.TemporaryDirectory(dir=".") as folder:
            path = Path(folder).resolve()
            env = dict(os.environ, COCOINDEX_DB=str(path/"state.db"))
            command = [str(bin_path)] if kind=="rust" else [sys.executable,str(oracle)]
            for phase in ("first", "restart"):
                start = time.perf_counter()
                rows = subprocess.check_output(command+[phase],cwd=path,env=env,text=True)
                elapsed = 1000*(time.perf_counter()-start)
                if phase=="restart":
                    results[kind,"restart_wall"].append(elapsed)
                for line in rows.splitlines():
                    label,count,ms = line.split()
                    assert int(count)==dict(initial=100,repeat=0,single=1,group=10,retract=1,unsubscribe=0,restart=0)[label]
                    results[kind,label].append(float(ms))
            files=[p for p in path.rglob("*") if p.is_file() and p.name!="calls"]
            results[kind,"files"].append(len(files))
            results[kind,"allocated"].append(sum(p.stat().st_blocks*512 for p in files))
            print(i,kind,flush=True)
for k,v in results.items():
    print(*k,round(statistics.median(v),3),round(min(v),3),round(max(v),3))
