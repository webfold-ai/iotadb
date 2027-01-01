#!/usr/bin/env python3
"""Independent CPU research codecs: frozen exponent-pair books and conditioned ordered residuals.

Raw little-endian BF16/F16/F32 words, not a paper-compatible archive or a canonical Hub codec.
All descriptors are trusted/pinned by the caller; bounds and exact whole-file verification remain required.
"""
from collections import Counter
import hashlib
import heapq
import json
import math
import struct
import zlib

FORMATS={"BF16":(16,8,7),"F16":(16,5,10),"F32":(32,8,23)}
MAX_BYTES=64*1024**2
CHUNK=256*1024
MAX_HEADER=4*1024**2
MAX_GROUPS=32

def digest(data):return hashlib.sha256(data).hexdigest()
def words(data,kind):
    width,_,_=FORMATS[kind]
    if len(data)>MAX_BYTES or len(data)%(width//8):raise ValueError("word extent")
    return [x[0] for x in struct.iter_unpack("<H" if width==16 else "<I",data)]
def word_bytes(values,kind):
    width,_,_=FORMATS[kind]
    return b"".join(x.to_bytes(width//8,"little") for x in values)
def exponents(values,kind):
    _,e,m=FORMATS[kind];return [(w>>m)&((1<<e)-1) for w in values]

class Bits:
    def __init__(self):self.out=bytearray();self.acc=0;self.n=0;self.total=0
    def put(self,v,n):
        if n<0 or not 0<=v<1<<n:raise ValueError("bit extent")
        self.acc=(self.acc<<n)|v;self.n+=n;self.total+=n
        while self.n>=8:
            self.n-=8;self.out.append(self.acc>>self.n);self.acc&=(1<<self.n)-1
    def finish(self):
        if self.n:self.out.append(self.acc<<(8-self.n))
        return bytes(self.out),self.total

class Reader:
    def __init__(self,data,n):
        if type(n) is not int or n<0 or len(data)!=(n+7)//8 or (n%8 and data[-1]&((1<<(8-n%8))-1)):
            raise ValueError("bitstream extent/padding")
        self.data=data;self.n=n;self.pos=0
    def take(self,n):
        if n<0 or self.pos+n>self.n:raise ValueError("truncated bits")
        result=0
        while n:
            k=min(n,8-self.pos%8)
            result=(result<<k)|((self.data[self.pos//8]>>(8-self.pos%8-k))&((1<<k)-1))
            self.pos+=k;n-=k
        return result
    def finish(self):
        if self.pos!=self.n:raise ValueError("trailing bits")

def lengths(counts):
    # Deterministic prefix lengths with stable tie-breaks; singleton gets one bit.
    heap=[(n,i,[i]) for i,n in counts.items() if n>0];heapq.heapify(heap)
    result={i:0 for _,i,_ in heap};seq=max(result,default=0)+1
    if not heap:raise ValueError("empty book")
    while len(heap)>1:
        a,_,x=heapq.heappop(heap);b,_,y=heapq.heappop(heap)
        for i in x+y:result[i]+=1
        heapq.heappush(heap,(a+b,seq,x+y));seq+=1
    return {i:max(1,l) for i,l in result.items()}

class Book:
    def __init__(self,ls):
        if not ls or len(ls)>1024 or any(type(i) is not int or type(n) is not int or i<0 or not 1<=n<=32 for i,n in ls.items()):
            raise ValueError("book bound")
        self.enc={};self.dec={};code=0;prev=0
        for n,i in sorted((n,i) for i,n in ls.items()):
            code<<=n-prev
            if code>=1<<n:raise ValueError("oversubscribed codebook")
            self.enc[i]=(code,n);self.dec[n,code]=i;code+=1;prev=n
        self.max=prev
    def put(self,b,i):b.put(*self.enc[i])
    def get(self,b):
        code=0
        for n in range(1,self.max+1):
            code=(code<<1)|b.take(1)
            if (n,code) in self.dec:return self.dec[n,code]
        raise ValueError("invalid prefix")

def js(a,b):
    sa=sum(a.values());sb=sum(b.values())
    result=0.
    for i in a.keys()|b.keys():
        p=a.get(i,0)/sa;q=b.get(i,0)/sb;m=(p+q)/2
        if p:result+=p*math.log2(p/m)/2
        if q:result+=q*math.log2(q/m)/2
    return math.sqrt(max(0,result))

def tokens(es,pairs,alphabet):
    i=0
    while i<len(es):
        pair=es[i]*alphabet+es[i+1] if i+1<len(es) else -1
        if pair in pairs:yield alphabet+pair;i+=2
        else:yield es[i];i+=1

def train_book(chunks,alphabet):
    single=Counter({i:1 for i in range(alphabet)})
    pair=Counter()
    for es in chunks:
        single.update(es);pair.update(a*alphabet+b for a,b in zip(es,es[1:]))
    alone=lengths(single)
    candidates={k for k,_ in sorted(pair.items(),key=lambda kv:(-kv[1],kv[0]))[:254]}
    while candidates:
        counts=Counter({i:1 for i in range(alphabet)})
        counts.update({alphabet+i:1 for i in candidates})
        for es in chunks:counts.update(tokens(es,candidates,alphabet))
        mixed=lengths(counts)
        bad={i for i in candidates if mixed[alphabet+i]>mixed[i//alphabet]+mixed[i%alphabet]}
        if not bad:
            solo_cost=sum(sum(alone[x] for x in es) for es in chunks)+len(alone)*16
            mixed_cost=sum(sum(mixed[x] for x in tokens(es,candidates,alphabet)) for es in chunks)+len(mixed)*16+len(candidates)*16
            return mixed if mixed_cost<solo_cost else alone
        candidates-=bad
    return alone

def neural_setup(source,kind):
    """Train shared books once. Group by JS distance; cap and raw-fallback unmatched data."""
    width,e,_=FORMATS[kind];alphabet=1<<e
    if len(source)>MAX_BYTES or len(source)%(width//8):raise ValueError("source extent")
    groups=[];sampled=0
    for i in range(0,len(source),CHUNK):
        es=exponents(words(source[i:i+CHUNK],kind),kind);h=Counter(es)
        distances=[js(h,g[0]) for g in groups]
        if distances and min(distances)<=.05:
            g=groups[distances.index(min(distances))];g[0].update(h)
            if sampled+len(es)<=8*1024**2:g[1].append(es);g[2]+=len(es);sampled+=len(es)
        elif len(groups)<MAX_GROUPS and sampled+len(es)<=8*1024**2:groups.append([h,[es],len(es)]);sampled+=len(es)
    return {"kind":kind,"books":[{"hist":{str(k):v for k,v in g[0].items()},"lengths":{str(k):v for k,v in train_book(g[1],alphabet).items()}} for g in groups]}

def canonical(obj):return json.dumps(obj,sort_keys=True,separators=(",",":")).encode()
def intmap(x):return {int(k):v for k,v in x.items()}
def encode_neural(raw,setup):
    kind=setup["kind"];width,e,m=FORMATS[kind];alphabet=1<<e
    if len(raw)>MAX_BYTES or len(raw)%(width//8):raise ValueError("source extent")
    if len(setup["books"])>MAX_GROUPS:raise ValueError("group limit")
    tables=[(intmap(x["hist"]),Book(intmap(x["lengths"])),{i-alphabet for i in intmap(x["lengths"]) if i>=alphabet}) for x in setup["books"]]
    frames=[];payload=bytearray()
    for at in range(0,len(raw),CHUNK):
        data=raw[at:at+CHUNK];values=words(data,kind);es=exponents(values,kind);h=Counter(es)
        distances=[js(h,x[0]) for x in tables]
        record={"size":len(data),"stored":len(data),"mode":"raw"};part=data
        if distances and min(distances)<=.05:
            j=distances.index(min(distances));_,book,pairs=tables[j];b=Bits()
            for value in tokens(es,pairs,alphabet):book.put(b,value)
            for value in values:b.put(((value>>(width-1))<<m)|(value&((1<<m)-1)),m+1)
            coded,n=b.finish()
            if len(coded)+32<len(data)*.95:
                part=coded;record={"size":len(data),"stored":len(part),"mode":"neural","book":j,"bits":n}
        frames.append(record);payload.extend(part)
    return envelope({"codec":"shared-exponent-v1","kind":kind,"size":len(raw),"target":digest(raw),"setup":digest(canonical(setup)),"frames":frames},payload)

def ordered(x,w):return (~x)&((1<<w)-1) if x>>(w-1) else x^(1<<(w-1))
def unordered(x,w):return x^(1<<(w-1)) if x>>(w-1) else (~x)&((1<<w)-1)

def encode_ul(raw,reference,kind):
    """Exponent-conditioned length and sign/refinement prefix models; lower bits verbatim."""
    if len(raw)!=len(reference) or len(raw)>MAX_BYTES:raise ValueError("reference extent")
    width,e,m=FORMATS[kind];frames=[];payload=bytearray()
    for at in range(0,len(raw),CHUNK):
        data=raw[at:at+CHUNK];base=reference[at:at+len(data)]
        old=words(base,kind);new=words(data,kind);pairs=[];lc={};rc={}
        for a,b in zip(old,new):
            exp=(a>>m)&((1<<e)-1);d=ordered(b,width)-ordered(a,width);mag=abs(d);n=mag.bit_length()
            k=min(2,max(0,n-1));low=n-1-k if n else 0
            token=((d<0)<<k)|((mag>>low)&((1<<k)-1))
            lc.setdefault(exp,Counter())[n]+=1
            if n:rc.setdefault((exp,n),Counter())[token]+=1
            pairs.append((exp,n,token,mag&((1<<low)-1),low))
        lt={i:lengths(c) for i,c in lc.items()};rt={i:lengths(c) for i,c in rc.items()}
        lb={i:Book(v) for i,v in lt.items()};rb={i:Book(v) for i,v in rt.items()}
        b=Bits()
        for exp,n,token,tail,low in pairs:
            lb[exp].put(b,n)
            if n:rb[exp,n].put(b,token);b.put(tail,low)
        coded,nbits=b.finish()
        meta=canonical({"length":lt,"refine":{f"{x}:{n}":v for (x,n),v in rt.items()}})
        meta=zlib.compress(meta,3)
        part=struct.pack("<I",len(meta))+meta+coded
        record={"mode":"ul","size":len(data),"stored":len(part),"bits":nbits}
        if len(part)>=len(data):part=data;record={"mode":"raw","size":len(data),"stored":len(data)}
        payload.extend(part);frames.append(record)
    return envelope({"codec":"conditioned-residual-v1","kind":kind,"size":len(raw),"target":digest(raw),
                     "reference":digest(reference),"frames":frames},payload)

def envelope(meta,payload):
    header=canonical(meta)
    if len(header)>MAX_HEADER:raise ValueError("header limit")
    return struct.pack("<I",len(header))+header+payload

def inflate_header(data):
    d=zlib.decompressobj();raw=d.decompress(data,MAX_HEADER+1)
    if len(raw)>MAX_HEADER or not d.eof or d.unused_data or d.unconsumed_tail:raise ValueError("table bound")
    return json.loads(raw)

def restore(blob,archive_pin,target_pin,*,setup=None,reference=None,budget=MAX_BYTES):
    if len(blob)>MAX_BYTES+MAX_HEADER+4 or digest(blob)!=archive_pin:raise ValueError("archive pin/bound")
    if len(blob)<4:raise ValueError("header")
    n=struct.unpack_from("<I",blob)[0]
    if n>MAX_HEADER or n>len(blob)-4:raise ValueError("header bound")
    h=json.loads(blob[4:4+n]);kind=h["kind"];width,e,m=FORMATS[kind];alphabet=1<<e
    if h["target"]!=target_pin or type(h["size"]) is not int or not 0<=h["size"]<=min(budget,MAX_BYTES):raise ValueError("target pin/budget")
    if len(h["frames"])>MAX_BYTES//CHUNK+1:raise ValueError("frame count")
    if h["codec"]=="shared-exponent-v1":
        if setup is None or setup["kind"]!=kind or digest(canonical(setup))!=h["setup"] or len(setup["books"])>MAX_GROUPS:raise ValueError("setup pin")
        books=[Book(intmap(x["lengths"])) for x in setup["books"]];allowed=("raw","neural")
    elif h["codec"]=="conditioned-residual-v1":
        if reference is None or len(reference)!=h["size"] or digest(reference)!=h["reference"]:raise ValueError("reference pin")
        allowed=("raw","ul")
    else:raise ValueError("codec")
    if any(type(f["size"]) is not int or type(f["stored"]) is not int or f["mode"] not in allowed or
           not 0<f["stored"]<=f["size"]<=CHUNK or f["size"]%(width//8) for f in h["frames"]):raise ValueError("frame extent")
    if sum(f["size"] for f in h["frames"])!=h["size"] or sum(f["stored"] for f in h["frames"])!=len(blob)-4-n:raise ValueError("extent")
    offset=4+n;out=bytearray()
    for f in h["frames"]:
        part=blob[offset:offset+f["stored"]];offset+=len(part);count=f["size"]//(width//8)
        if f["mode"]=="raw":
            if len(part)!=f["size"]:raise ValueError("raw extent")
            out.extend(part);continue
        if f["mode"]=="neural":
            if not 0<=f["book"]<len(books):raise ValueError("book index")
            b=Reader(part,f["bits"]);es=[];book=books[f["book"]]
            while len(es)<count:
                x=book.get(b)
                if x<alphabet:es.append(x)
                elif x<alphabet+alphabet*alphabet:es.extend(divmod(x-alphabet,alphabet))
                else:raise ValueError("symbol")
            if len(es)!=count:raise ValueError("pair extent")
            values=[]
            for exp in es:
                tail=b.take(m+1);values.append(((tail>>m)<<(width-1))|(exp<<m)|(tail&((1<<m)-1)))
        else:
            if len(part)<4:raise ValueError("table prefix")
            l=struct.unpack_from("<I",part)[0]
            if l>len(part)-4:raise ValueError("table extent")
            meta=inflate_header(part[4:4+l])
            lb={int(i):Book(intmap(v)) for i,v in meta["length"].items()}
            rb={tuple(map(int,i.split(":"))):Book(intmap(v)) for i,v in meta["refine"].items()}
            b=Reader(part[4+l:],f["bits"]);values=[]
            for a in words(reference[len(out):len(out)+f["size"]],kind):
                exp=(a>>m)&(alphabet-1);n=lb[exp].get(b)
                if not 0<=n<=width:raise ValueError("residual width")
                d=0
                if n:
                    k=min(2,n-1);low=n-1-k;token=rb[exp,n].get(b)
                    if token>=1<<(k+1):raise ValueError("refinement width")
                    mag=(1<<(n-1))|((token&((1<<k)-1))<<low)|b.take(low)
                    d=-mag if token>>k else mag
                key=ordered(a,width)+d
                if not 0<=key<1<<width:raise ValueError("residual overflow")
                values.append(unordered(key,width))
        b.finish();out.extend(word_bytes(values,kind))
    if digest(out)!=target_pin:raise ValueError("target digest")
    return bytes(out)

def main():
    import argparse,os,tempfile
    from pathlib import Path
    def read(path,limit):
        with path.open("rb") as file:data=file.read(limit+1)
        if len(data)>limit:raise ValueError("input bound")
        return data
    def write(path,data):
        with tempfile.NamedTemporaryFile(dir=path.parent,delete=False) as f:
            tmp=Path(f.name)
            try:
                f.write(data);f.flush();os.fsync(f.fileno());os.link(tmp,path)
            finally:tmp.unlink(missing_ok=True)
    p=argparse.ArgumentParser(description=__doc__);sub=p.add_subparsers(dest="action",required=True)
    a=sub.add_parser("setup");a.add_argument("kind",choices=FORMATS);a.add_argument("source",type=Path);a.add_argument("out",type=Path)
    a=sub.add_parser("encode-neural");a.add_argument("source",type=Path);a.add_argument("setup",type=Path);a.add_argument("out",type=Path)
    a=sub.add_parser("encode-ul");a.add_argument("kind",choices=FORMATS);a.add_argument("source",type=Path);a.add_argument("reference",type=Path);a.add_argument("out",type=Path)
    a=sub.add_parser("restore");a.add_argument("archive",type=Path);a.add_argument("out",type=Path)
    a.add_argument("--archive-pin",required=True);a.add_argument("--target-pin",required=True)
    group=a.add_mutually_exclusive_group(required=True);group.add_argument("--setup",type=Path);group.add_argument("--reference",type=Path)
    a.add_argument("--max-output",type=int,default=MAX_BYTES)
    a=p.parse_args()
    if a.action=="setup":data=canonical(neural_setup(read(a.source,MAX_BYTES),a.kind))
    elif a.action=="encode-neural":data=encode_neural(read(a.source,MAX_BYTES),json.loads(read(a.setup,MAX_HEADER)))
    elif a.action=="encode-ul":data=encode_ul(read(a.source,MAX_BYTES),read(a.reference,MAX_BYTES),a.kind)
    else:
        data=restore(read(a.archive,MAX_BYTES+MAX_HEADER+4),a.archive_pin,a.target_pin,
                     setup=json.loads(read(a.setup,MAX_HEADER)) if a.setup else None,
                     reference=read(a.reference,MAX_BYTES) if a.reference else None,budget=a.max_output)
    write(a.out,data)
    print(digest(data))
if __name__=="__main__":main()
