from pathlib import Path
import tempfile,subprocess,os,time,sys
binary=Path(sys.argv[1]).resolve()
for n in [100,1000,10000,100000]:
    for i in range(3):
        with tempfile.TemporaryDirectory(dir=".") as d:
            for mode in ("first","restart"):
                print(n,i,mode,flush=True)
                subprocess.run([str(binary),mode],env=dict(os.environ,CREW_SIZE=str(n)),cwd=d,check=True)
            files=[p for p in Path(d).rglob('*') if p.is_file()]
            print("allocated",sum(p.stat().st_blocks*512 for p in files),"files",len(files),flush=True)
