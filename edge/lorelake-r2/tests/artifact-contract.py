"""Black-box publication and restart checks. Requires httpx and the built Worker."""
import base64
import hashlib
import json
import os
import secrets
import socket
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

import httpx

reader, writer, key = (secrets.token_hex(32) for _ in range(3))
repo = "/api/datasets/demo/large"
batch = "/datasets/demo/large.git/info/lfs/objects/batch"
file = "/datasets/demo/large/resolve/main/artifact.bin"
auth = {"authorization": "Bearer " + writer}

@contextmanager
def backend(state):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    proc = subprocess.Popen(["node", "tests/artifact-server.mjs"], text=True,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        env=dict(os.environ, READER=reader, WRITER=writer, LFS_KEY=key, PORT=str(port), STATE=state))
    try:
        url = proc.stdout.readline().strip()
        assert url == f"http://127.0.0.1:{port}"
        with httpx.Client(base_url=url, trust_env=False, timeout=45,
                          headers={"Authorization":"Bearer "+reader}) as http:
            yield http
    finally:
        proc.stdin.close()
        assert proc.wait(timeout=10) == 0

def commit(http, parent, *ops):
    records = [{"key":"header","value":{"summary":"fixture","parentCommit":parent}}, *ops]
    return http.post(repo+"/commit/main",headers=auth,content="\n".join(map(json.dumps,records)))

def inline(name,data):
    return {"key":"file","value":{"path":name,"encoding":"base64",
                                   "content":base64.b64encode(data).decode()}}

with tempfile.TemporaryDirectory() as tmp:
    live = str(Path(tmp)/"live")
    with backend(live) as http:
        create = {"type":"dataset","organization":"demo","name":"large","private":True}
        assert http.post("/api/repos/create",json=create).status_code == 403
        assert http.post("/api/repos/create",json=create,headers=auth).status_code == 200
        if os.environ.get("HUB_CONTRACT"):
            import runpy
            runpy.run_path(os.environ["HUB_CONTRACT"])["exercise"](str(http.base_url), "demo/large", writer)
        assert http.get("/api/datasets/other/large").status_code == 404
        assert http.get(repo,headers={"authorization":"Bearer invalid"}).status_code == 401
        initial = http.get(repo).json()["sha"]
        # Two committed writes from one parent must not silently overwrite one another.
        with ThreadPoolExecutor(2) as pool:
            writes = list(pool.map(lambda i: commit(http,initial,inline(f"{i}.txt",b"")),range(2)))
        assert sorted(r.status_code for r in writes)==[200,409],writes
        pin = http.get(repo).json()["sha"]
        assert [r.json()["commitOid"] for r in writes if r.is_success]==[pin]
        assert http.get(repo+"/revision/"+initial).json()["siblings"]==[]
        data=hashlib.shake_256(b"two chunks").digest((4<<20)+23)
        oid=hashlib.sha256(data).hexdigest()
        obj={"oid":oid,"size":len(data)}
        request={"objects":[obj],"operation":"upload"}
        assert http.post(batch,json=request).status_code==403
        url=http.post(batch,json=request,headers=auth).json()["objects"][0]["actions"]["upload"]["href"]
        assert http.get(url).status_code==403
        assert http.put(url,content=data[:-1]).status_code==422
        assert http.put(url,content=data[::-1]).status_code==422
        add={"key":"lfsFile","value":dict(obj,path="artifact.bin",algo="sha256")}
        assert commit(http,pin,add).status_code==400
        assert http.get(repo).json()["sha"]==pin
        assert http.put(url,content=data).status_code==200
        assert "actions" not in http.post(batch,json=request,headers=auth).json()["objects"][0]
        assert http.get(file).status_code==404
        assert commit(http,pin,add,inline("../escape",b"x")).status_code==400
        assert http.get(file).status_code==404
        published=commit(http,pin,add).json()["commitOid"]
        assert commit(http,pin,inline("lost",b"x")).status_code==409
        assert http.get(repo).json()["sha"]==published
    with backend(str(Path(tmp)/"blank")) as http:
        assert http.get(repo).status_code==404
    with backend(live) as http:
        assert http.get(repo).json()["sha"]==published
        ticket=http.head(file).headers["location"]
        assert http.put(ticket,content=b"").status_code==403
        assert http.get(ticket,headers={"Range":"bytes=99999999-"}).status_code==416
        for offset in [-5,-1,0,1,7]:
            start=(4<<20)+offset
            r=http.get(ticket,headers={"Range":f"bytes={start}-{start+9}"})
            assert r.status_code==206 and r.content==data[start:start+10]
        assert http.get(ticket).content==data
print("PASS authorization, competing writers, malformed edits, truncation, order, retries, restart, empty control and range boundaries")
