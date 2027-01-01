#!/usr/bin/env python3
"""Compare dedicated local iotaDB and SeaweedFS object endpoints; no production writes.

Both endpoints must accept unsigned path-style HTTP PUT/GET into a precreated bucket,
or an explicitly supplied Bearer token. Run only disposable, equivalently configured
stores; logical request counts are not disk I/O or cloud billing.
"""
import argparse
import concurrent.futures
import hashlib
import json
import math
import os
import random
import time
import urllib.error
import urllib.request
from urllib.parse import urlsplit
import uuid

class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self,*args,**kwargs):return None

def request(base,method,key,body=None,token=None):
    url=base.rstrip("/")+"/"+key
    headers={"Content-Type":"application/octet-stream"}
    if token:headers["Authorization"]="Bearer "+token
    opener=urllib.request.build_opener(NoRedirect)
    with opener.open(urllib.request.Request(url,data=body,method=method,headers=headers),timeout=60) as r:
        if not 200<=r.status<300:raise ValueError("bad status")
        return r.read()

def sample(rows,seconds):
    lat=sorted(row[0] for row in rows)
    return dict(requests=len(rows),seconds=seconds,ops_per_second=len(rows)/seconds,
                payload_bytes=sum(row[1] for row in rows),
                p50_ms=lat[math.ceil(.50*len(lat))-1],p95_ms=lat[math.ceil(.95*len(lat))-1],
                p99_ms=lat[math.ceil(.99*len(lat))-1])

def workload(base,objects,workers,prefix,token=None):
    def phase(method,items):
        def run(item):
            i,body=item;t=time.perf_counter()
            result=request(base,method,f"{prefix}/{i:08d}",body if method=="PUT" else None,token)
            if method=="GET" and result!=body:raise ValueError("object mismatch")
            if method=="PUT" and result and len(result)>1024*1024:raise ValueError("unexpected PUT body")
            return ((time.perf_counter()-t)*1000,len(body))
        t=time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:rows=list(ex.map(run,items))
        return sample(rows,time.perf_counter()-t)
    items=list(enumerate(objects));order=items.copy();random.Random(123).shuffle(order)
    return dict(put=phase("PUT",items),random_get=phase("GET",order),repeated_get=phase("GET",order))

def endpoint(s):
    u=urlsplit(s)
    if u.scheme!="http" or u.hostname not in ("127.0.0.1","localhost","::1") or u.username or u.password or u.query or u.fragment or not u.path.strip("/"):
        raise argparse.ArgumentTypeError("local HTTP endpoint including dedicated bucket required")
    return s

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--iotadb",type=endpoint,required=True)
    p.add_argument("--seaweedfs",type=endpoint,required=True)
    p.add_argument("--objects",type=int,default=1000)
    p.add_argument("--bytes",type=int,default=4096)
    p.add_argument("--workers",type=int,default=8)
    p.add_argument("--unique",type=float,default=.5)
    p.add_argument("--trials",type=int,default=3)
    p.add_argument("--allow-disposable-writes",action="store_true",required=True)
    a=p.parse_args()
    if not (1<=a.objects<=100000 and 1<=a.bytes<=16*1024**2 and a.objects*a.bytes<=512*1024**2
            and 1<=a.workers<=128 and 0<a.unique<=1 and 1<=a.trials<=20):p.error("workload bound")
    unique=max(1,math.ceil(a.objects*a.unique));pool=[hashlib.shake_256(i.to_bytes(8,"little")).digest(a.bytes) for i in range(unique)]
    objects=[pool[i%unique] for i in range(a.objects)]
    run_id=uuid.uuid4().hex
    targets=[("iotadb",a.iotadb,os.environ.get("IOTADB_BENCH_TOKEN")),("seaweedfs",a.seaweedfs,os.environ.get("SEAWEED_BENCH_TOKEN"))]
    results=[]
    for trial in range(a.trials):
        for label,base,token in (targets if trial%2==0 else targets[::-1]):
            prefix=f"bench-{run_id}-{trial}"
            result=workload(base,objects,a.workers,prefix,token)
            results.append(dict(target=label,trial=trial,**result))
    print(json.dumps(dict(run_id=run_id,objects=a.objects,bytes=a.bytes,unique=unique,workers=a.workers,
                         note="dedicated prefixes intentionally retained for disk/restart checks; repeat GET not cold cache",
                         results=results),indent=2))
if __name__=="__main__":main()
