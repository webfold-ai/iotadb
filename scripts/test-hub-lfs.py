#!/usr/bin/env python3
"""Stock HF LFS large-file transfer, capability isolation and restart, native server."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse
os.environ["HF_HUB_DISABLE_XET"] = "1"
from huggingface_hub import HfApi, CommitOperationAdd, hf_hub_download, set_client_factory
import httpx
set_client_factory(lambda: httpx.Client(trust_env=False, follow_redirects=True, timeout=60))

http = httpx.Client(trust_env=False, timeout=60)
resource_spec = importlib.util.spec_from_file_location("resources", Path(__file__).with_name("native-bench-resources.py"))
resources = importlib.util.module_from_spec(resource_spec)
resource_spec.loader.exec_module(resources)


def measured(pid, fn):
    return resources.measure(pid, fn) if os.getenv("IOTADB_BENCH_METRICS") else fn()

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0)); return s.getsockname()[1]

def sha(path):
    with path.open("rb") as f: return hashlib.file_digest(f,"sha256").hexdigest()

with tempfile.TemporaryDirectory() as temp:
    root = Path(temp); bin_dir = Path(sys.argv[1]).resolve()
    def mint(label, mode, repo):
        dst = root/label
        subprocess.run([str(bin_dir/"iotadb-mint-key"),str(root/"keys"),"tenant",label,str(dst),mode,repo],
                       check=True,stdout=subprocess.DEVNULL)
        return dst.read_text().strip()
    writer=mint("writer","--dataset-write","demo/large")
    reader=mint("reader","--dataset-read","demo/large")
    other=mint("other","--dataset-write","demo/other")
    def start():
        ports=[port() for _ in range(4)]
        origin=f"http://127.0.0.1:{ports[0]}"; blob=f"http://127.0.0.1:{ports[3]}"
        env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(root/"data"),
                 IOTADB_LAKE_DIR=str(root/"lake"),IOTADB_KLEIS_DIR=str(root/"keys"),IOTADB_AUTH_TENANT="tenant",
                 IOTADB_BLOB_PORT=str(ports[3]),IOTADB_HUB_BLOB_ORIGIN=blob)
        env.pop("IOTADB_ALLOW_UNAUTHENTICATED",None);env.pop("IOTADB_EPHEMERAL",None)
        child=subprocess.Popen([str(bin_dir/"iotadb-server"),*map(str,ports[:3])],env=env)
        for _ in range(200):
            if child.poll() is not None: raise RuntimeError("server exited")
            try:
                with socket.create_connection(("127.0.0.1",ports[3]),timeout=.1): return child,origin,blob
            except OSError: time.sleep(.05)
        child.kill();child.wait();raise RuntimeError("server not ready")
    source=root/"model.bin"
    # Distinct 1 MiB blocks, configurable total; no big Python allocation.
    mib = int(sys.argv[2]) if len(sys.argv) > 2 else 33
    assert 8 <= mib <= 1024
    with source.open("wb") as f:
        for i in range(mib): f.write(hashlib.shake_256(str(i).encode()).digest(1024*1024))
        f.write(b"tail")
    size=source.stat().st_size;oid=sha(source)
    child,origin,blob=start()
    def headers(token):return {"Authorization":"Bearer "+token}
    def batch(repo, token, digest=oid, length=size, operation="upload"):
        return http.post(f"{origin}/datasets/{repo}.git/info/lfs/objects/batch",headers=headers(token),
                          json={"operation":operation,"transfers":["basic"],"objects":[{"oid":digest,"size":length}]})
    def rss():
        return int(next(v.split()[1] for v in Path(f"/proc/{child.pid}/status").read_text().splitlines() if v.startswith("VmHWM:")))
    try:
        api=HfApi(endpoint=origin,token=writer)
        api.create_repo("demo/large",repo_type="dataset",private=True)
        HfApi(endpoint=origin,token=other).create_repo("demo/other",repo_type="dataset",private=True)
        parent=api.dataset_info("demo/large").sha
        assert batch("demo/large",reader).status_code==403
        assert batch("demo/large",other).status_code==403
        assert batch("demo/other",writer).status_code==403
        # Pre-commit must not publish a dangling LFS reference.
        payload='\n'.join(map(json.dumps,[{"key":"header","value":{"summary":"bad"}},
             {"key":"lfsFile","value":{"path":"dangling","algo":"sha256","oid":oid,"size":size}}]))+'\n'
        assert http.post(origin+"/api/datasets/demo/large/commit/main",headers=headers(writer),content=payload).status_code==400
        ticket=batch("demo/large",writer,"0"*64,4).json()["objects"][0]["actions"]["upload"]["href"]
        assert http.put(ticket,content=b"bad!").status_code>=400
        assert http.put(ticket,content=b"bad").status_code==403
        assert http.get(ticket).status_code==403
        assert http.put(ticket[:-1]+("0" if ticket[-1]!="0" else "1"),content=b"bad!").status_code==403
        before=rss(); start_time=time.monotonic()
        upload=measured(child.pid, lambda: {"revision": api.create_commit("demo/large",repo_type="dataset",commit_message="large",
                    parent_commit=parent[:40],operations=[CommitOperationAdd(path_in_repo="model.bin",path_or_fileobj=source)]).oid})
        first=upload["revision"]
        upload_ms=(time.monotonic()-start_time)*1000
        assert "actions" not in batch("demo/large",writer).json()["objects"][0]
        assert "download" in batch("demo/large",reader,operation="download").json()["objects"][0]["actions"]
        assert batch("demo/other",reader,operation="download").status_code==403
        assert batch("demo/other",other,operation="download").json()["objects"][0]["error"]["code"]==404
        assert "actions" in batch("demo/other",other).json()["objects"][0]
        # A different repository cannot commit the staged digest.
        assert http.post(origin+"/api/datasets/demo/other/commit/main",headers=headers(other),content=payload).status_code==400
        path=f"/datasets/demo/large/resolve/{first}/model.bin"
        head=http.head(origin+path,headers=headers(reader));assert head.status_code==302,head.text
        assert int(head.headers["x-linked-size"])==size
        url=head.headers["location"]
        assert http.put(url,content=b"bad").status_code==403
        ran=http.get(url,headers={"Range":"bytes=1048575-1048577"})
        with source.open("rb") as f:f.seek(1048575); assert ran.status_code==206 and ran.content==f.read(3)
        start_time=time.monotonic()
        def download_verified():
            dest=Path(hf_hub_download("demo/large","model.bin",repo_type="dataset",revision=first,
                         endpoint=origin,token=reader,cache_dir=root/"cache"))
            assert sha(dest)==oid and dest.stat().st_size==size
            return {}
        download=measured(child.pid, download_verified)
        print(json.dumps({"bytes":size,"upload_ms":round(upload_ms,1),"download_ms":round((time.monotonic()-start_time)*1000,1),
                          "baseline_peak_rss_kib":before,"peak_rss_kib":rss(),"revision":first,
                          **({"upload_resources":upload["resources"],"download_resources":download["resources"]} if "resources" in upload else {})}))
    finally:child.kill();child.wait()
    child,origin,blob=start()
    try:
        assert HfApi(endpoint=origin,token=reader).dataset_info("demo/large").sha==first
        dest=Path(hf_hub_download("demo/large","model.bin",repo_type="dataset",revision=first,
                    endpoint=origin,token=reader,cache_dir=root/"restart-cache"))
        assert sha(dest)==oid
        assert http.get(blob+urllib.parse.urlsplit(url).path).status_code==403
        print("PASS stock HF LFS streaming, exact range, scope isolation, invalid capability/digest, replay, SIGKILL recovery")
    finally:child.kill();child.wait()
