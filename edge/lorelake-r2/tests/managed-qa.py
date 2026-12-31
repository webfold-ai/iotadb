#!/usr/bin/env python3
"""Measure a dedicated synthetic QA deployment; never run against production repos."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import time

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument("--endpoint",required=True)
parser.add_argument("--mode",choices=["plain","lfs","xet"],required=True)
parser.add_argument("--mib",type=int,default=5)
a=parser.parse_args()
if not 1<=a.mib<=8 or not a.endpoint.startswith("https://iotadb-hub-model-qa-"):
    parser.error("dedicated QA deployment and bounded synthetic payload required")
os.environ["HF_HUB_DISABLE_XET"]="1" if a.mode!="xet" else "0"
os.environ["HF_HUB_DISABLE_TELEMETRY"]="1"
os.environ["HF_HUB_DISABLE_PROGRESS_BARS"]="1"
import httpx
from huggingface_hub import HfApi, CommitOperationAdd, hf_hub_download
from huggingface_hub.errors import HfHubHTTPError
token=os.environ["QA_TOKEN"]
headers={"Authorization":"Bearer "+token}
# Different content for the two transports so one is not benchmarked as a
# dedup hit after the other. Same size/entropy distribution.
data=hashlib.shake_256(("synthetic-managed-"+a.mode).encode()).digest(a.mib*1024*1024)
expected=hashlib.sha256(data).hexdigest()
client=httpx.Client(timeout=120,follow_redirects=True)
def ms(start):return round((time.monotonic()-start)*1000,2)
receipt={"mode":a.mode,"bytes":len(data),"sha256":expected}
if a.mode=="plain":
    start=time.monotonic();r=client.put(a.endpoint+"/qa/plain",headers=headers,content=data);r.raise_for_status();receipt["upload_ms"]=ms(start)
    start=time.monotonic();r=client.get(a.endpoint+"/qa/plain",headers=headers);r.raise_for_status();assert hashlib.sha256(r.content).hexdigest()==expected;receipt["download_ms"]=ms(start)
else:
    api=HfApi(endpoint=a.endpoint,token=token)
    repo="qa/model"
    try: info=api.model_info(repo)
    except HfHubHTTPError as e:
        if e.response is None or e.response.status_code!=404:raise
        api.create_repo(repo,repo_type="model",private=True);info=api.model_info(repo)
    with tempfile.TemporaryDirectory() as tmp:
        f=Path(tmp)/"weights.bin";f.write_bytes(data)
        name="weights-"+a.mode+".bin"
        start=time.monotonic()
        commit=api.create_commit(repo,repo_type="model",parent_commit=info.sha[:40],operations=[CommitOperationAdd(name,f)],commit_message="Managed synthetic benchmark")
        receipt["upload_ms"]=ms(start);receipt["revision"]=commit.oid
        probe=client.head(a.endpoint+"/qa/model/resolve/"+commit.oid+"/"+name,headers=headers,follow_redirects=False)
        probe.raise_for_status() if probe.status_code>=400 else None
        receipt["xet_advertised"]=bool(probe.headers.get("x-xet-hash"))
        if a.mode=="xet":assert receipt["xet_advertised"],"Xet not advertised"
        start=time.monotonic()
        local=Path(hf_hub_download(repo,name,repo_type="model",revision=commit.oid,endpoint=a.endpoint,token=token,cache_dir=tmp))
        assert hashlib.sha256(local.read_bytes()).hexdigest()==expected
        receipt["download_ms"]=ms(start)
print(json.dumps(receipt),flush=True)
