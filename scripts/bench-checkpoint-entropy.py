#!/usr/bin/env python3
"""Paired randomized factorial benchmark of independent CPU reference codecs."""
import importlib.util
import json
import math
from pathlib import Path
import random
import resource
import time
import numpy as np
import zstandard as zstd
spec=importlib.util.spec_from_file_location("entropy",Path(__file__).with_name("checkpoint-entropy.py"))
e=importlib.util.module_from_spec(spec);spec.loader.exec_module(e)

def timed(fn):
    t=time.perf_counter_ns();value=fn();return value,(time.perf_counter_ns()-t)/1e6

def fixture(kind,size,changes,seed):
    w,eb,m=e.FORMATS[kind];rng=np.random.default_rng(seed)
    dtype=np.dtype("<u"+str(w//8))
    # Skewed correlated exponent pairs, random sign/mantissa, synthetic only.
    exp=((1<<(eb-1))-2+np.repeat(rng.integers(0,4,(size+1)//2),2)[:size]).astype(dtype)
    a=((exp<<m)|rng.integers(0,1<<m,size,dtype=dtype)|(rng.integers(0,2,size,dtype=dtype)<<(w-1))).astype(dtype)
    b=a.copy()
    if changes=="independent":b=rng.integers(0,np.iinfo(dtype).max,size,dtype=dtype,endpoint=True)
    else:
        n=size if changes=="dense" else max(1,size//100);idx=rng.choice(size,n,replace=False)
        b[idx]+=rng.choice(np.array([1,np.iinfo(dtype).max],dtype=dtype),n)
    return a.tobytes(),b.tobytes(),dtype

def joint(rows,mode,baseline):
    # Block by same fixture (format, size, changes). Sign-flip block averages,
    # preserving size/encode/decode correlation; exploratory two-sided test.
    groups={}
    for row in rows:
        a=row["results"][mode];b=row["results"][baseline]
        d=[math.log(a[k]/b[k]) for k in ("bytes","encode_ms","decode_ms")]
        groups.setdefault(tuple(row[x] for x in ("kind","words","changes")),[]).append(d)
    v=np.array([np.mean(x,axis=0) for x in groups.values()])
    scale=np.sqrt(np.mean(v*v,axis=0));scale[scale==0]=1
    v/=scale;observed=float(np.sum(np.mean(v,axis=0)**2))
    rng=np.random.default_rng(137);sign=rng.choice([-1,1],(8192,len(v)))
    null=np.sum(((sign@v)/len(v))**2,axis=1)
    return {"mode":mode,"baseline":baseline,"blocks":len(v),"draws":len(null),"statistic":observed,
            "p_exploratory":float((1+np.count_nonzero(null>=observed-1e-12))/(len(null)+1))}

def main():
    rows=[];rng=random.Random(137)
    cases=[(k,n,c,r) for k in e.FORMATS for n in (8192,32768) for c in ("sparse","dense","independent") for r in range(3)]
    rng.shuffle(cases)
    for kind,n,changes,trial in cases:
        base,target,dtype=fixture(kind,n,changes,137+n+trial)
        setup,setup_ms=timed(lambda:e.neural_setup(base,kind));setbytes=len(e.canonical(setup))
        array0=np.frombuffer(base,dtype);array1=np.frombuffer(target,dtype)
        def xor_encode():
            return zstd.ZstdCompressor(level=3).compress((array0^array1).view(np.uint8).reshape(-1,dtype.itemsize).T.copy().tobytes())
        def xor_decode(blob):
            diff=np.frombuffer(zstd.ZstdDecompressor().decompress(blob),np.uint8).reshape(dtype.itemsize,-1).T.copy().view(dtype).reshape(-1)
            return (diff^array0).tobytes()
        codecs={"zstd":(lambda:zstd.ZstdCompressor(level=3).compress(target),lambda b:zstd.ZstdDecompressor().decompress(b)),
                "xor":(xor_encode,xor_decode),
                "shared":(lambda:e.encode_neural(target,setup),lambda b:e.restore(b,e.digest(b),e.digest(target),setup=setup)),
                "conditioned":(lambda:e.encode_ul(target,base,kind),lambda b:e.restore(b,e.digest(b),e.digest(target),reference=base))}
        order=list(codecs);rng.shuffle(order);results={}
        for mode in order:
            enc,dec=codecs[mode];blob,enc_ms=timed(enc);raw,dec_ms=timed(lambda:dec(blob))
            if raw!=target:raise AssertionError("bit mismatch")
            results[mode]=dict(bytes=len(blob),encode_ms=enc_ms,decode_ms=dec_ms)
        rows.append(dict(kind=kind,words=n,changes=changes,trial=trial,raw_bytes=len(target),setup_bytes=setbytes,setup_ms=setup_ms,order=order,results=results))
    # Setup charged once per frozen book, independent reference not charged to derivative.
    summary={}
    for mode in ("zstd","xor","shared","conditioned"):
        summary[mode]={k:float(np.median([r["results"][mode][k]/r["raw_bytes"] if k=="bytes" else r["results"][mode][k] for r in rows])) for k in ("bytes","encode_ms","decode_ms")}
    print(json.dumps(dict(scope="synthetic raw words; CPU Python reference versus native Zstd bindings; not paper performance",
        seed=137,rows=rows,median=summary,joint=[joint(rows,"shared","zstd"),joint(rows,"conditioned","xor")],
        peak_process_rss_kib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss),indent=2))
if __name__=="__main__":main()
