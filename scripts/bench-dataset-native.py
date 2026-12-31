#!/usr/bin/env python3
"""Same synthetic workload as the managed R2 benchmark; fresh durable lake per case."""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import time

spec=importlib.util.spec_from_file_location("test",Path(__file__).with_name("test-funes-export.py"))
test=importlib.util.module_from_spec(spec);spec.loader.exec_module(test)

def sha(data):return hashlib.sha256(data).hexdigest()
def compact(obj):return json.dumps(obj,separators=(",",":"),ensure_ascii=False).encode()
binary=str(Path(sys.argv[1]).resolve())
rest_control = "--rest-control" in sys.argv
for n in ((16,) if rest_control else (100,512)):
    rows=[compact({"agent":{"name":"synthetic"},"schema_version":"ATIF-v1.7","session_id":str(i),"steps":[{"message":"x"*160}]}) for i in range(n)]
    for mode in ("per-file","sharded"):
        with tempfile.TemporaryDirectory() as tmp:
            child,origin=test.start(binary,Path(tmp),True)
            try:
                store=test.exporter.Store(origin,None,"bench/data")
                payloads=rows if mode=="per-file" else [b"\n".join(rows)+b"\n"]
                objects=[("objects/"+str(i),data) for i,data in enumerate(payloads)]
                if mode=="sharded":
                    manifest=compact({"version":1,"files":[{"path":"data/train-00000.jsonl","sha256":sha(payloads[0]),"size":len(payloads[0])}]})
                    if rest_control:
                        manifest=compact({"version":1,"files":[{"path":"data/train-00000.jsonl","size":len(payloads[0])}]})
                        alias=b"rest-sharded-manifest"
                    else:
                        alias=sha(manifest).encode()
                    objects += [("manifest",manifest),("main",alias)]
                for phase in ("write","read","point"):
                    started=time.perf_counter(); count=0; size=0
                    selection=(objects if phase!="point" or mode=="sharded" else [objects[n//2]])
                    for key,data in selection:
                        if phase=="write":store.put(key,data,immutable=False)
                        else:
                            got,_=store.get(key)
                            assert sha(got)==sha(data)
                        count+=1;size+=len(data)
                    print(json.dumps({"n":n,"mode":mode,"phase":phase,"puts":count if phase=="write" else 0,"gets":count if phase!="write" else 0,"bytes":size,"elapsed_ms":round((time.perf_counter()-started)*1000,2),"correct":True}),flush=True)
            finally:
                child.kill();child.wait()
