#!/usr/bin/env python3
"""Native counterpart of bench-r2-indexed.mjs; fresh durable lake, exact synthetic bytes."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import time
import urllib.request

spec=importlib.util.spec_from_file_location("test",Path(__file__).with_name("test-funes-export.py"))
t=importlib.util.module_from_spec(spec);spec.loader.exec_module(t)
sha=t.exporter.sha
compact=lambda v:json.dumps(v,separators=(",",":"),ensure_ascii=False).encode()
n=512
session="256"
source=sorted(map(str,range(n)))
lines=[compact({"agent":{"name":"synthetic"},"schema_version":"ATIF-v1.7","session_id":i,"steps":[{"message":"x"*160}]})+b"\n" for i in source]
data=b"".join(lines)
offset=sum(map(len,lines[:source.index(session)]))
row=lines[source.index(session)]
dataHash=sha(data)
target=sha(row)
index=compact({"offset":offset,"length":len(row),"digest":target,"dataHash":dataHash})
indexHash=sha(index)
manifest=compact({"indexHash":indexHash,"dataHash":dataHash,"size":len(data)})
manifestHash=sha(manifest)
with tempfile.TemporaryDirectory() as tmp:
    child,origin=t.start(str(Path(sys.argv[1]).resolve()),Path(tmp),True)
    try:
        store=t.exporter.Store(origin,None,"bench/indexed")
        for k,v in (("objects/"+dataHash,data),("objects/"+indexHash,index),("revisions/"+manifestHash,manifest)):store.put(k,v,immutable=False)
        print(json.dumps({"setup":{"puts":3,"bytes":len(data)+len(index)+len(manifest)},"data_bytes":len(data),"row_bytes":len(row)}))
        for mode in ("full","indexed-cold","indexed-warm","verified-full-reuse"):
            counters={"gets":0,"bytes":0}
            def get(key,expected,span=None):
                if span:
                    start,length=span
                    request=urllib.request.Request(store.base+"/"+key,headers={"Range":f"bytes={start}-{start+length-1}",
                        "x-iotadb-range-sha256":expected})
                    with store.opener.open(request) as response:
                        assert response.status==206
                        value=response.read()
                else:value,_=store.get(key)
                counters["gets"]+=1;counters["bytes"]+=len(value)
                assert sha(value)==expected
                return value
            pinned=entry=full=None
            start=time.perf_counter()
            for _ in range(8):
                if mode in ("full","verified-full-reuse"):
                    if full is None or mode=="full":full=get("objects/"+dataHash,dataHash)
                    assert sha(full[offset:offset+len(row)])==target
                else:
                    if pinned is None or mode=="indexed-cold":
                        pinned=json.loads(get("revisions/"+manifestHash,manifestHash))
                        entry=json.loads(get("objects/"+pinned["indexHash"],pinned["indexHash"]))
                    result=get("objects/"+entry["dataHash"],entry["digest"],(entry["offset"],entry["length"]))
                    assert result==row
            print(json.dumps({"mode":mode,"n":n,"repeats":8,**counters,
                              "elapsed_ms":round((time.perf_counter()-start)*1000,2),"correct":True}))
    finally:child.kill();child.wait()
