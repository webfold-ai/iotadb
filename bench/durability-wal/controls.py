#!/usr/bin/env python3
"""Two native binaries built with bench.rs against exact base and candidate.
Uses only fresh synthetic files. No live storage. Run on local block filesystem.
"""
import argparse
from pathlib import Path
import subprocess, shutil, hashlib, tempfile
p=argparse.ArgumentParser()
p.add_argument("--base",type=Path,required=True)
p.add_argument("--candidate",type=Path,required=True)
p.add_argument("--scratch",type=Path,required=True)
a=p.parse_args()
with tempfile.TemporaryDirectory(dir=a.scratch,prefix="iotadb-wal-controls-") as root:
 d=Path(root); live=d/"live"; live.mkdir()
 binary=str(a.candidate.resolve())
 writer=subprocess.Popen([binary,"write-iota",str(live),"2200","4096"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
 try:
  line=writer.stdout.readline().strip(); assert line.startswith("RESULT 2200 "); print("writer:", line)
  competing=subprocess.run([binary,"read-iota",str(live),"2200","4096"],capture_output=True,text=True)
  assert competing.returncode!=0 and "WouldBlock" in competing.stderr
  print("competing process refused")
 finally:
  writer.kill();writer.wait()
 for name,path in (("base",a.base),("candidate",a.candidate)):
  dest=d/name;shutil.copytree(live,dest)
  cmd=[str(path.resolve()),"read-iota",str(dest),"2200","4096"]
  results=subprocess.run(cmd,capture_output=True,text=True,check=True)
  assert results.stdout.startswith("EXACT 220 901120 ")
  print(name,results.stdout.strip(),"sha",hashlib.sha256((dest/"rows.log").read_bytes()).hexdigest())
  subprocess.run(cmd,capture_output=True,check=True)
 assert (d/"base"/"rows.log").read_bytes()==(d/"candidate"/"rows.log").read_bytes()
 print("byte-identical compacted files", len((d/"candidate"/"rows.log").read_bytes()))
