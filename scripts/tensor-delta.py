#!/usr/bin/env python3
"""Opt-in native VCDIFF derivative using upstream xdelta3, never canonical storage.

CLI only; use trusted immutable local inputs/authorized manifests, not hostile
untrusted decoders. Keep the base independently pinned and available.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import resource
import shutil
import subprocess
import tempfile

MAX_MANIFEST=16*1024
DEFAULT_LIMIT=4*1024**3

def describe(path,limit=DEFAULT_LIMIT):
    with path.open("rb") as f:
        size=os.fstat(f.fileno()).st_size
        if not 0<size<=limit:raise ValueError("input size limit")
        h=hashlib.sha256();remaining=size
        while remaining:
            data=f.read(min(1024*1024,remaining))
            if not data:raise ValueError("input truncated")
            h.update(data);remaining-=len(data)
        if f.read(1):raise ValueError("input grew")
        return dict(size=size,sha256=h.hexdigest())

def run(exe,args,limit):
    # Child resource bound before exec; this CLI is single-threaded.
    def limits():
        resource.setrlimit(resource.RLIMIT_FSIZE,(limit,limit))
        resource.setrlimit(resource.RLIMIT_CORE,(0,0))
    env=dict(os.environ);env.pop("XDELTA",None)
    subprocess.run([str(exe),*map(str,args)],check=True,timeout=300,env=env,preexec_fn=limits)

def restore(base,folder,output,pin,exe,limit=DEFAULT_LIMIT):
    with (folder/"manifest.json").open("rb") as f:raw=f.read(MAX_MANIFEST+1)
    if len(raw)>MAX_MANIFEST or hashlib.sha256(raw).hexdigest()!=pin:raise ValueError("manifest pin")
    m=json.loads(raw)
    if m["version"]!=1 or m["codec"]!="vcdiff-xdelta3":raise ValueError("manifest codec")
    for name in ("base","delta","target"):
        if type(m[name]["size"]) is not int or not 0<m[name]["size"]<=limit:raise ValueError("size limit")
    if output.exists():raise FileExistsError(output)
    if describe(base,limit)!=m["base"]:raise ValueError("base pin")
    delta=folder/"payload.vcdiff"
    if describe(delta,limit)!=m["delta"]:raise ValueError("delta pin")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        path=Path(tmp)/"verified"
        run(exe,["-d","-D","-R","-s",base,delta,path],m["target"]["size"])
        if describe(path,limit)!=m["target"] or describe(base,limit)!=m["base"] or describe(delta,limit)!=m["delta"]:
            raise ValueError("target or input changed")
        with path.open("rb") as f:os.fsync(f.fileno())
        os.link(path,output)

def pack(base,target,folder,exe,limit=DEFAULT_LIMIT):
    b,t=describe(base,limit),describe(target,limit)
    if not 0<b["size"]<=limit or not 0<t["size"]<=limit:raise ValueError("size limit")
    if folder.exists():raise FileExistsError(folder)
    with tempfile.TemporaryDirectory(dir=folder.parent) as tmp:
        root=Path(tmp);delta=root/"payload.vcdiff"
        # No external decompression, no filename metadata, no implicit secondary codec.
        run(exe,["-e","-D","-S","none","-A","-s",base,target,delta],limit)
        m=dict(version=1,codec="vcdiff-xdelta3",base=b,target=t,delta=describe(delta,limit))
        raw=json.dumps(m,sort_keys=True,separators=(",",":")).encode()
        pin=hashlib.sha256(raw).hexdigest()
        if len(raw)+m["delta"]["size"]>=t["size"]:raise ValueError("uneconomic delta; retain canonical raw")
        (root/"manifest.json").write_bytes(raw)
        restored=root/"verified"
        restore(base,root,restored,pin,exe,limit)
        if describe(target,limit)!=t:raise ValueError("target changed")
        restored.unlink()
        # mkdir refuses overwrite, manifest is the publication marker, emit only after verification.
        folder.mkdir()
        try:
            os.link(delta,folder/"payload.vcdiff")
            os.link(root/"manifest.json",folder/"manifest.json")
        except BaseException:
            shutil.rmtree(folder);raise
        return pin

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--xdelta3",type=Path,required=True)
    p.add_argument("--max-bytes",type=int,default=DEFAULT_LIMIT)
    s=p.add_subparsers(dest="action",required=True)
    a=s.add_parser("pack");a.add_argument("base",type=Path);a.add_argument("target",type=Path);a.add_argument("folder",type=Path)
    a=s.add_parser("restore");a.add_argument("base",type=Path);a.add_argument("folder",type=Path);a.add_argument("target",type=Path);a.add_argument("--manifest-sha256",required=True)
    a=p.parse_args();exe=a.xdelta3.resolve(strict=True)
    if not 0<a.max_bytes<=DEFAULT_LIMIT:p.error("max bytes bound")
    if a.action=="pack":print(pack(a.base.resolve(),a.target.resolve(),a.folder.resolve(),exe,a.max_bytes))
    else:restore(a.base.resolve(),a.folder.resolve(),a.target.resolve(),a.manifest_sha256,exe,a.max_bytes)
if __name__=="__main__":main()
