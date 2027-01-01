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

def blosc_codec(dtype):
    import blosc2
    return (lambda raw: blosc2.compress2(raw,typesize=DTYPES[dtype][1],
                                          codec=blosc2.Codec.ZSTD,clevel=3,nthreads=1),
            blosc2.decompress2)

def pack(source, destination,*,encoding="zipnn"):
    if encoding not in ("zipnn","blosc2"):raise ValueError("codec selection")
    from safetensors import safe_open
    # Upstream parser validates tensor layout before streaming data.
    with safe_open(str(source),framework="pt",device="cpu") as f:
        types={f.get_slice(k).get_dtype() for k in f.keys()}
        if len(types)!=1 or not types.issubset(DTYPES):
            raise ValueError("requires uniform BF16/F16/F32 tensors")
        dtype=types.pop()
    destination.mkdir()
    if encoding=="zipnn":
        z=codec(dtype)
        encode,decode=lambda raw:z.compress(bytearray(raw)),z.decompress
    else:encode,decode=blosc_codec(dtype)
    raw_sha=hashlib.sha256(); frames=[]; offset=0
    with source.open("rb") as r, (destination/"payload.znn").open("xb") as w:
        prefix=r.read(8); n=int.from_bytes(prefix,"little")
        if len(prefix)!=8 or n>MAX_HEADER: raise ValueError("header bound")
        header=r.read(n)
        if len(header)!=n: raise ValueError("truncated header")
        def emit(raw,compress):
            nonlocal offset
            if len(frames)>=MAX_FRAMES: raise ValueError("frame bound")
            encoded=bytes(encode(raw)) if compress else raw
            # ZipNN mutates its input buffer; keep canonical bytes untouched.
            if compress and bytes(decode(encoded)) != raw:
                raise ValueError("upstream codec failed exact roundtrip")
            use=compress and len(encoded)<len(raw)
            payload=encoded if use else raw
            w.write(payload);raw_sha.update(raw)
            frames.append(dict(offset=offset,stored=len(payload),size=len(raw),
                encoding=encoding if use else "raw",sha256=sha(raw),stored_sha256=sha(payload)))
            offset+=len(payload)
        emit(prefix+header,False)
        while raw:=r.read(MAX_FRAME):
            if len(raw)%DTYPES[dtype][1]: raise ValueError("unaligned tensor")
            emit(raw,True)
    manifest=dict(version=1 if encoding=="zipnn" else 2,dtype=dtype,source_sha256=raw_sha.hexdigest(),source_bytes=source.stat().st_size,frames=frames)
    data=(json.dumps(manifest,sort_keys=True,separators=(",",":"))+"\n").encode()
    (destination/"manifest.json").write_bytes(data)
    return sha(data)

MAX_MANIFEST=8*1024*1024
MAX_WINDOW=8*1024*1024

def restore_ranges(data, fetch_range, destination, trusted_manifest_sha,
                   *, max_output=MAX_FRAMES*MAX_FRAME+MAX_HEADER+8,
                   window=MAX_WINDOW):
    """Restore from authenticated contiguous byte ranges, without payload staging.

    fetch_range(offset, length, total) must return exactly the requested bytes.
    Its transport must enforce the response bound before allocating.
    """
    if len(data)>MAX_MANIFEST or sha(data)!=trusted_manifest_sha:
        raise ValueError("manifest digest mismatch")
    m=json.loads(data);frames=m["frames"]
    if m["version"] not in (1,2) or not 0<len(frames)<=MAX_FRAMES: raise ValueError("manifest format")
    compressed="zipnn" if m["version"]==1 else "blosc2"
    if not 0<window<=MAX_WINDOW or type(max_output) is not int or max_output<0:
        raise ValueError("restore budget")
    if destination.exists(): raise FileExistsError(destination)
    dtype=m.get("dtype","BF16")
    if dtype not in DTYPES: raise ValueError("manifest dtype")
    stored_total=raw_total=0
    # Validate every extent before issuing any network requests or writing output.
    for i,f in enumerate(frames):
        limit=MAX_HEADER+8 if i==0 else MAX_FRAME
        if (type(f["offset"]) is not int or f["offset"]!=stored_total
            or type(f["size"]) is not int or type(f["stored"]) is not int
            or not 0<f["stored"]<=f["size"]<=limit or f["encoding"] not in ("raw",compressed)
            or (i==0 and f["encoding"]!="raw")
            or (f["encoding"]=="raw" and f["stored"]!=f["size"])
            or f["stored"]>window): raise ValueError("frame bound or offset")
        stored_total+=f["stored"];raw_total+=f["size"]
    if type(m["source_bytes"]) is not int or raw_total!=m["source_bytes"] or raw_total>max_output:
        raise ValueError("output budget or size mismatch")
    decode=None;raw_sha=hashlib.sha256()
    with tempfile.NamedTemporaryFile(dir=destination.parent,delete=False) as tmp:
        temp=Path(tmp.name)
        try:
            i=0
            while i<len(frames):
                first=i;offset=frames[i]["offset"];length=0
                while i<len(frames) and length+frames[i]["stored"]<=window:
                    length+=frames[i]["stored"];i+=1
                payload=fetch_range(offset,length,stored_total)
                if len(payload)!=length:raise ValueError("range length mismatch")
                pos=0
                for f in frames[first:i]:
                    frame=payload[pos:pos+f["stored"]];pos+=f["stored"]
                    if sha(frame)!=f["stored_sha256"]:raise ValueError("stored frame digest mismatch")
                    if f["encoding"]==compressed:
                        if decode is None:
                            decode=codec(dtype).decompress if compressed=="zipnn" else blosc_codec(dtype)[1]
                        raw=bytes(decode(frame))
                    else:raw=frame
                    if len(raw)!=f["size"] or sha(raw)!=f["sha256"]:raise ValueError("raw frame digest mismatch")
                    tmp.write(raw);raw_sha.update(raw)
            if raw_sha.hexdigest()!=m["source_sha256"]:raise ValueError("source digest mismatch")
            tmp.flush();os.fsync(tmp.fileno());os.link(temp,destination)
        finally:temp.unlink(missing_ok=True)

def restore(directory, destination, trusted_manifest_sha):
    with (directory/"manifest.json").open("rb") as manifest:
        data=manifest.read(MAX_MANIFEST+1)
    with (directory/"payload.znn").open("rb") as payload:
        def fetch(offset,length,total):
            if os.fstat(payload.fileno()).st_size!=total:raise ValueError("payload size mismatch")
            payload.seek(offset)
            return payload.read(length)
        restore_ranges(data,fetch,destination,trusted_manifest_sha)

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__); s=p.add_subparsers(dest="action",required=True)
    a=s.add_parser("pack");a.add_argument("source",type=Path);a.add_argument("directory",type=Path);a.add_argument("--codec",choices=("zipnn","blosc2"),default="zipnn")
    a=s.add_parser("restore");a.add_argument("directory",type=Path);a.add_argument("destination",type=Path);a.add_argument("--trusted-manifest-sha256",required=True)
    a=p.parse_args()
    if a.action=="pack": print(pack(a.source,a.directory,encoding=a.codec))
    else: restore(a.directory,a.destination,a.trusted_manifest_sha256)

