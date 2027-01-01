#!/usr/bin/env python3
"""Research-only bit-exact checkpoint baselines; not NeuralZip/ULPack implementations."""
import argparse
import json
import time
import shutil
import subprocess
import tempfile
from pathlib import Path
import numpy as np
import zstandard as zstd

def run(base,current,word):
    def shuffled(a):return a.view(np.uint8).reshape(-1,word).T.copy().tobytes()
    def unshuffle(b):return np.frombuffer(b,np.uint8).reshape(word,-1).T.copy().tobytes()
    dtype=np.dtype("<u"+str(word))
    a=np.frombuffer(base,dtype);b=np.frombuffer(current,dtype)
    # Preserve every bit, including signed zero, infinities and NaN payloads.
    def ordered(x):
        sign=1<<(word*8-1)
        return np.where(x & sign,~x,x ^ sign).astype(dtype)
    def unordered(x):
        sign=1<<(word*8-1)
        return np.where(x & sign,x ^ sign,~x).astype(dtype)
    def delta():return shuffled(ordered(b)-ordered(a))
    def undelta(data):
        d=np.frombuffer(unshuffle(data),dtype)
        return unordered(ordered(a)+d).tobytes()
    modes=[("zstd",lambda:current,lambda x:x),
           ("shuffle-zstd",lambda:shuffled(b),unshuffle),
           ("xor-shuffle-zstd",lambda:shuffled(a^b),lambda x:(np.frombuffer(unshuffle(x),dtype)^a).tobytes()),
           ("ordered-residual-shuffle-zstd",delta,undelta)]
    out=[]
    for label,prepare,restore in modes:
        enc=zstd.ZstdCompressor(level=3);dec=zstd.ZstdDecompressor()
        t=time.perf_counter();encoded=enc.compress(prepare());pack=time.perf_counter()-t
        t=time.perf_counter();raw=restore(dec.decompress(encoded,max_output_size=len(current)));unpack=time.perf_counter()-t
        assert raw==current
        out.append(dict(codec=label,bytes=len(encoded),encode_ms=pack*1000,decode_ms=unpack*1000,
                        requires_reference=label.startswith(("xor","ordered"))))
    # Reuse an actual Zstd dictionary trained once on the preceding checkpoint.
    samples=[base[i:i+65536] for i in range(0,len(base),65536) if len(base[i:i+65536])==65536]
    if len(samples)>=16:
        t=time.perf_counter();dictionary=zstd.train_dictionary(32768,samples);setup=time.perf_counter()-t
        enc=zstd.ZstdCompressor(level=3,dict_data=dictionary);dec=zstd.ZstdDecompressor(dict_data=dictionary)
        t=time.perf_counter();encoded=enc.compress(current);pack=time.perf_counter()-t
        t=time.perf_counter();assert dec.decompress(encoded,max_output_size=len(current))==current;unpack=time.perf_counter()-t
        out.append(dict(codec="reused-zstd-dictionary",bytes=len(encoded),dictionary_bytes=len(dictionary.as_bytes()),
                        setup_ms=setup*1000,encode_ms=pack*1000,decode_ms=unpack*1000))
    # Optional upstream executables/libraries, never substitute a similarly named codec.
    if shutil.which("xdelta3"):
        with tempfile.TemporaryDirectory() as tmp:
            p=Path(tmp);(p/"base").write_bytes(base);(p/"next").write_bytes(current)
            t=time.perf_counter();subprocess.run(["xdelta3","-e","-s",str(p/"base"),str(p/"next"),str(p/"delta")],check=True,timeout=120);pack=time.perf_counter()-t
            t=time.perf_counter();subprocess.run(["xdelta3","-d","-s",str(p/"base"),str(p/"delta"),str(p/"restored")],check=True,timeout=120);unpack=time.perf_counter()-t
            assert (p/"restored").read_bytes()==current
            out.append(dict(codec="xdelta3",bytes=(p/"delta").stat().st_size,encode_ms=pack*1000,decode_ms=unpack*1000,requires_reference=True))
    try:import blosc2
    except ImportError:pass
    else:
        t=time.perf_counter();encoded=blosc2.compress2(current,typesize=word,codec=blosc2.Codec.ZSTD,nthreads=1,clevel=3);pack=time.perf_counter()-t
        t=time.perf_counter();assert blosc2.decompress2(encoded)==current;unpack=time.perf_counter()-t
        out.append(dict(codec="blosc2-zstd",bytes=len(encoded),encode_ms=pack*1000,decode_ms=unpack*1000))
    return out

def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--base",type=Path);p.add_argument("--next",type=Path)
    p.add_argument("--word",type=int,choices=(2,4),default=2);p.add_argument("--words",type=int,default=2**20)
    a=p.parse_args()
    if bool(a.base)!=bool(a.next):p.error("both paths required")
    if a.base:
        if a.base.stat().st_size!=a.next.stat().st_size or not 0<a.base.stat().st_size<=64*1024**2 or a.base.stat().st_size%a.word:p.error("equal aligned raw tensor streams <=64 MiB required")
        base,current=a.base.read_bytes(),a.next.read_bytes()
        fixtures=[("user-provided raw streams",base,current)]
    else:
        if not 1<=a.words<=2**22:p.error("word bound")
        rng=np.random.default_rng(42);dtype=np.dtype("<u"+str(a.word));values=rng.normal(0,1,a.words).astype("<f4")
        # BF16 by truncating float32 bit patterns; F32 unchanged.
        bits=(values.view("<u4")>>16).astype(dtype) if a.word==2 else values.view(dtype)
        fixtures=[]
        for change in (0,.01,.10,1):
            new=bits.copy();n=int(change*a.words);idx=rng.choice(a.words,n,replace=False)
            new[idx]+=rng.choice(np.array([1,np.iinfo(dtype).max],dtype=dtype),n)
            fixtures.append((f"synthetic one-ULP-bit-arithmetic change fraction {change}",bits.tobytes(),new.tobytes()))
        random_words=rng.integers(0,np.iinfo(dtype).max,a.words,dtype=dtype,endpoint=True)
        fixtures.append(("independent full-width random bits",bits.tobytes(),random_words.tobytes()))
    print(json.dumps([dict(fixture=label,source_bytes=len(b),word=a.word,results=run(b,c,a.word)) for label,b,c in fixtures],indent=2))
if __name__=="__main__":main()
