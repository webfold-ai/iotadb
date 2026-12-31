#!/usr/bin/env python3
"""Opt-in native ZipNN derivative for uniform floating-point safetensors. Original HF bytes remain canonical."""
import argparse
import hashlib
import json
from pathlib import Path
import tempfile
import os

MAX_FRAME=2*1024*1024
MAX_HEADER=4*1024*1024
MAX_FRAMES=16384

def sha(b): return hashlib.sha256(b).hexdigest()

DTYPES={"BF16":("bfloat16",2),"F16":("float16",2),"F32":("float32",4)}

def codec(dtype="BF16"):
    from zipnn import ZipNN
    return ZipNN(input_format="byte", bytearray_dtype=DTYPES[dtype][0], threads=1)

def pack(source, destination):
    from safetensors import safe_open
    # Upstream parser validates tensor layout before streaming data.
    with safe_open(str(source),framework="pt",device="cpu") as f:
        types={f.get_slice(k).get_dtype() for k in f.keys()}
        if len(types)!=1 or not types.issubset(DTYPES):
            raise ValueError("requires uniform BF16/F16/F32 tensors")
        dtype=types.pop()
    destination.mkdir()
    z=codec(dtype); raw_sha=hashlib.sha256(); frames=[]; offset=0
    with source.open("rb") as r, (destination/"payload.znn").open("xb") as w:
        prefix=r.read(8); n=int.from_bytes(prefix,"little")
        if len(prefix)!=8 or n>MAX_HEADER: raise ValueError("header bound")
        header=r.read(n)
        if len(header)!=n: raise ValueError("truncated header")
        def emit(raw,compress):
            nonlocal offset
            if len(frames)>=MAX_FRAMES: raise ValueError("frame bound")
            encoded=bytes(z.compress(bytearray(raw))) if compress else raw
            # ZipNN mutates its input buffer; keep canonical bytes untouched.
            if compress and bytes(z.decompress(encoded)) != raw:
                raise ValueError("upstream codec failed exact roundtrip")
            use=compress and len(encoded)<len(raw)
            payload=encoded if use else raw
            w.write(payload);raw_sha.update(raw)
            frames.append(dict(offset=offset,stored=len(payload),size=len(raw),
                encoding="zipnn" if use else "raw",sha256=sha(raw),stored_sha256=sha(payload)))
            offset+=len(payload)
        emit(prefix+header,False)
        while raw:=r.read(MAX_FRAME):
            if len(raw)%DTYPES[dtype][1]: raise ValueError("unaligned tensor")
            emit(raw,True)
    manifest=dict(version=1,dtype=dtype,source_sha256=raw_sha.hexdigest(),source_bytes=source.stat().st_size,frames=frames)
    data=(json.dumps(manifest,sort_keys=True,separators=(",",":"))+"\n").encode()
    (destination/"manifest.json").write_bytes(data)
    return sha(data)

def restore(directory, destination, trusted_manifest_sha):
    data=(directory/"manifest.json").read_bytes()
    if len(data)>8*1024*1024 or sha(data)!=trusted_manifest_sha:
        raise ValueError("manifest digest mismatch")
    m=json.loads(data);frames=m["frames"]
    if m["version"]!=1 or not 0<len(frames)<=MAX_FRAMES: raise ValueError("manifest format")
    if destination.exists(): raise FileExistsError(destination)
    dtype=m.get("dtype","BF16")
    if dtype not in DTYPES: raise ValueError("manifest dtype")
    z=codec(dtype); raw_sha=hashlib.sha256();total=offset=0
    with tempfile.NamedTemporaryFile(dir=destination.parent,delete=False) as tmp:
        temp=Path(tmp.name)
        try:
            with (directory/"payload.znn").open("rb") as r:
                for i,f in enumerate(frames):
                    limit=MAX_HEADER+8 if i==0 else MAX_FRAME
                    if (f["offset"]!=offset or type(f["size"]) is not int or type(f["stored"]) is not int
                        or not 0<f["stored"]<=f["size"]<=limit or f["encoding"] not in ("raw","zipnn")
                        or (i==0 and f["encoding"]!="raw")): raise ValueError("frame bound or offset")
                    payload=r.read(f["stored"])
                    if len(payload)!=f["stored"] or sha(payload)!=f["stored_sha256"]:
                        raise ValueError("stored frame digest mismatch")
                    # Only decode bytes authorized by the externally trusted manifest digest.
                    raw=bytes(z.decompress(payload)) if f["encoding"]=="zipnn" else payload
                    if len(raw)!=f["size"] or sha(raw)!=f["sha256"]: raise ValueError("raw frame digest mismatch")
                    tmp.write(raw);raw_sha.update(raw);total+=len(raw);offset+=len(payload)
                if r.read(1) or total!=m["source_bytes"] or raw_sha.hexdigest()!=m["source_sha256"]:
                    raise ValueError("source digest mismatch")
            tmp.flush();os.fsync(tmp.fileno());os.link(temp,destination)
        finally:temp.unlink(missing_ok=True)

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__); s=p.add_subparsers(dest="action",required=True)
    a=s.add_parser("pack");a.add_argument("source",type=Path);a.add_argument("directory",type=Path)
    a=s.add_parser("restore");a.add_argument("directory",type=Path);a.add_argument("destination",type=Path);a.add_argument("--trusted-manifest-sha256",required=True)
    a=p.parse_args()
    if a.action=="pack": print(pack(a.source,a.directory))
    else: restore(a.directory,a.destination,a.trusted_manifest_sha256)
