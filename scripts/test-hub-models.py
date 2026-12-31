#!/usr/bin/env python3
"""Stock model Hub create/list/commit/LFS/pinned download and repository kind isolation."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

os.environ["HF_HUB_DISABLE_XET"] = "1"
from huggingface_hub import HfApi, CommitOperationAdd, CommitOperationDelete, hf_hub_download, snapshot_download, set_client_factory
import httpx
set_client_factory(lambda: httpx.Client(trust_env=False, follow_redirects=True, timeout=60))
http = httpx.Client(trust_env=False, timeout=60)


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0)); return s.getsockname()[1]


def run(bin_dir, root):
    def mint(label, flag=None, repo="demo/shared"):
        path = root / label
        opts = [flag, repo] if flag else []
        subprocess.run([str(bin_dir/"iotadb-mint-key"),str(root/"keys"),"tenant",label,str(path),*opts],
                       check=True, stdout=subprocess.DEVNULL)
        return path.read_text()
    model = mint("model_writer","--model-write")
    reader = mint("model_reader","--model-read")
    dataset = mint("dataset_writer","--dataset-write")
    operator = mint("operator")
    def start():
        ports = [port() for _ in range(4)]
        origin = f"http://127.0.0.1:{ports[0]}"
        env = dict(os.environ, IOTADB_BIND="127.0.0.1", IOTADB_DATA_DIR=str(root/"data"),
                   IOTADB_LAKE_DIR=str(root/"lake"), IOTADB_KLEIS_DIR=str(root/"keys"), IOTADB_AUTH_TENANT="tenant",
                   IOTADB_BLOB_PORT=str(ports[3]), IOTADB_HUB_BLOB_ORIGIN=f"http://127.0.0.1:{ports[3]}")
        env.pop("IOTADB_ALLOW_UNAUTHENTICATED", None); env.pop("IOTADB_EPHEMERAL",None)
        child=subprocess.Popen([str(bin_dir/"iotadb-server"),*map(str,ports[:3])],env=env,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            if child.poll() is not None: raise RuntimeError("server exited")
            try:
                with socket.create_connection(("127.0.0.1",ports[3]),timeout=.1): return child,origin
            except OSError: time.sleep(.05)
        child.kill(); child.wait(); raise RuntimeError("server not ready")
    def auth(token): return {"Authorization":"Bearer "+token}
    child, origin = start()
    repo = "demo/shared"
    try:
        api=HfApi(endpoint=origin,token=model)
        da=HfApi(endpoint=origin,token=dataset)
        api.create_repo(repo,repo_type="model",private=True)
        da.create_repo(repo,repo_type="dataset",private=True)
        assert http.get(origin+"/api/models/"+repo,headers=auth(dataset)).status_code==403
        assert http.get(origin+"/api/datasets/"+repo,headers=auth(model)).status_code==403
        assert http.get(origin+"/api/models",headers=auth(model)).status_code==403
        assert http.get(origin+"/s3/hf-models/"+repo+"/main",headers=auth(model)).status_code==403
        assert http.post(origin+"/api/repos/create",headers=auth(reader),json={"type":"model","organization":"demo","name":"shared"}).status_code==403
        cfg=b'{"model_type":"bert","hidden_size":8,"num_attention_heads":2,"num_hidden_layers":1}'
        payload=root/"weights.bin"; payload.write_bytes(hashlib.shake_256(b"synthetic model").digest(5*1024*1024))
        sha=hashlib.sha256(payload.read_bytes()).hexdigest()
        parent=api.model_info(repo).sha
        start_time=time.monotonic()
        first=api.create_commit(repo,repo_type="model",operations=[
            CommitOperationAdd("config.json",cfg),CommitOperationAdd("weights.bin",payload)],
            commit_message="fixture model",parent_commit=parent[:40]).oid
        upload_ms=(time.monotonic()-start_time)*1000
        # Same digest and repository spelling must not cross kind boundary.
        batch={"operation":"download","transfers":["basic"],"objects":[{"oid":sha,"size":payload.stat().st_size}]}
        assert http.post(origin+"/datasets/"+repo+".git/info/lfs/objects/batch",headers=auth(dataset),json=batch).json()["objects"][0]["error"]["code"]==404
        assert http.post(origin+"/"+repo+".git/info/lfs/objects/batch",headers=auth(dataset),json=batch).status_code==403
        assert "download" in http.post(origin+"/"+repo+".git/info/lfs/objects/batch",headers=auth(reader),json=batch).json()["objects"][0]["actions"]
        assert http.post(origin+"/api/models/"+repo+"/commit/main",headers=auth(reader),content=b"").status_code==403
        assert not da.dataset_info(repo).siblings
        listed=list(HfApi(endpoint=origin,token=operator).list_models(author="demo",limit=10))
        assert [m.id for m in listed]==[repo]
        ro=HfApi(endpoint=origin,token=reader)
        assert ro.model_info(repo,revision=first).sha==first
        assert ro.list_repo_refs(repo,repo_type="model").branches[0].target_commit==first
        start_time=time.monotonic()
        snap=Path(snapshot_download(repo,repo_type="model",revision=first,endpoint=origin,token=reader,cache_dir=root/"cache"))
        assert (snap/"config.json").read_bytes()==cfg
        assert hashlib.sha256((snap/"weights.bin").read_bytes()).hexdigest()==sha
        download_ms=(time.monotonic()-start_time)*1000
        second=api.create_commit(repo,repo_type="model",operations=[CommitOperationDelete("config.json")],
                                 commit_message="delete",parent_commit=first[:40]).oid
        assert second!=first
        assert {f.rfilename for f in ro.model_info(repo).siblings}=={"weights.bin"}
        assert ro.model_info(repo,revision=first).sha==first
        try:
            api.create_commit(repo,repo_type="model",operations=[CommitOperationAdd("stale.json",b"x")],
                              parent_commit=first[:40],commit_message="stale")
        except Exception as exc:
            assert getattr(exc,"response",None) is not None and exc.response.status_code==409
        else: raise AssertionError("stale parent accepted")
        print(json.dumps({"bytes":payload.stat().st_size,"upload_ms":round(upload_ms,2),"download_ms":round(download_ms,2),"revision":first}),flush=True)
    finally: child.kill(); child.wait()
    child,origin=start()
    try:
        assert HfApi(endpoint=origin,token=reader).model_info(repo).sha==second
        f=hf_hub_download(repo,"config.json",repo_type="model",revision=first,endpoint=origin,token=reader,cache_dir=root/"restart")
        assert Path(f).read_bytes()==cfg
        assert HfApi(endpoint=origin,token=dataset).dataset_info(repo).siblings==[]
    finally: child.kill(); child.wait()
    print("PASS stock private model create/list/commit/delete/LFS/pinned snapshot, kind and scope isolation, stale parent, restart")

if __name__=="__main__":
    with tempfile.TemporaryDirectory() as temp: run(Path(sys.argv[1]).resolve(),Path(temp))
