#!/usr/bin/env python3
"""Real native Hub destination; synthetic reviewed Telos/Nexus source fixtures only."""
import hashlib
import importlib.util
import json
import os
import socket
import subprocess
import time
from pathlib import Path
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading

from huggingface_hub import HfApi, hf_hub_download, set_client_factory
import httpx
set_client_factory(lambda: httpx.Client(trust_env=False, follow_redirects=True, timeout=60))


def load(name):
    spec=importlib.util.spec_from_file_location(name,Path(__file__).with_name(name+".py"))
    mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod);return mod


p=load("publish-memory")
def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0));return s.getsockname()[1]


def start(binary,root):
    ports=[port() for _ in range(3)]
    env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(root/"data"),
             IOTADB_LAKE_DIR=str(root/"lake"),IOTADB_KLEIS_DIR=str(root/"keys"),IOTADB_AUTH_TENANT="tenant")
    env.pop("IOTADB_ALLOW_UNAUTHENTICATED",None);env.pop("IOTADB_EPHEMERAL",None)
    child=subprocess.Popen([binary,*map(str,ports)],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    for _ in range(200):
        if child.poll() is not None: raise RuntimeError("server exited")
        try:
            with socket.create_connection(("127.0.0.1",ports[0]),timeout=.1):
                return child,f"http://127.0.0.1:{ports[0]}"
        except OSError:time.sleep(.05)
    child.kill();child.wait();raise RuntimeError("server not ready")


def mint(binary, root, label, repo):
    out=root/label
    subprocess.run([str(Path(binary).with_name("iotadb-mint-key")),str(root/"keys"),"tenant",label,
                    str(out),"--dataset-write",repo],check=True,stdout=subprocess.DEVNULL)
    return out.read_text()


def run(binary, root):
    token=mint(binary,root,"telos","demo/telos-memory")
    atif_token=mint(binary,root,"atif","demo/telos-atif")
    nexus_token=mint(binary,root,"nexus","demo/nexus-memory")
    child, hub=start(binary,root)
    memory=root/"memory.jsonl"; copied=root/"copied.jsonl"
    def row(body):
        return {"memory_id":"fixture","kind":"fact","scope":"project:fixture","body":body,
                "body_hash":hashlib.sha256(body.encode()).hexdigest(),"status":"active"}
    def publish_memory(body):
        memory.write_bytes(p.canonical(row(body)))
        digest=p.sha_file(memory)
        n=p.telos_snapshot(memory,digest,copied)
        return p.publish(hub,token,"demo/telos-memory","telos","fixture",digest,copied,n)
    try:
        first=publish_memory("reviewed synthetic memory")
        assert first["changed"]
        replay=publish_memory("reviewed synthetic memory")
        assert not replay["changed"] and replay["revision"]==first["revision"]
        second=publish_memory("updated synthetic memory")
        assert second["changed"] and second["revision"]!=first["revision"]
        old=Path(hf_hub_download("demo/telos-memory","data/memory.jsonl",repo_type="dataset",
              revision=first["revision"],endpoint=hub,token=token,cache_dir=root/"cache"))
        assert json.loads(old.read_bytes())["body"]=="reviewed synthetic memory"
        try: p.telos_snapshot(memory,"0"*64,copied)
        except ValueError: pass
        else: raise AssertionError("unreviewed bytes accepted")
        try: p.publish(hub,token,"demo/telos-memory","telos","foreign",p.sha_file(memory),memory,1)
        except ValueError: pass
        else: raise AssertionError("foreign source rebound destination")
        # Actual Telos wire shape (consolidated ATIF v2.0); do not convert to Funes v1.7.
        atif=root/"trace.atif.jsonl"
        atif.write_bytes(b"".join(p.canonical(r) for r in [
            {"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}},
            {"type":"session","session_id":"s","session":{}},
            {"type":"trajectory","session_id":"s","trajectory_id":"t","trajectory":{"step_count":1}},
            {"type":"step","session_id":"s","trajectory_id":"t","step_id":1,"step":{}}]))
        d=p.sha_file(atif); count=p.atif_snapshot(atif,d,copied)
        atif_receipt=p.publish(hub,atif_token,"demo/telos-atif","telos-atif","trace",d,copied,count)
        assert atif_receipt["data_sha256"]==d
        # Fixture server models the new pinned Nexus Member route; this is not a native Nexus test.
        revision="a"*64
        manifest=p.canonical({"schema":"nexus.corpus.manifest","schema_version":1,"dataset_id":"memory",
                              "samples":[{"id":"sample","fields":{"memory":"reviewed","score":1}}]})
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.headers.get("Authorization")!="Bearer test-nexus" or self.path!="/datasets/memory/export/"+revision:
                    self.send_error(403);return
                self.send_response(200);self.send_header("x-nexus-revision",revision)
                self.send_header("Content-Length",str(len(manifest)));self.end_headers();self.wfile.write(manifest)
            def log_message(self,*_): pass
        with ThreadingHTTPServer(("127.0.0.1",0),Handler) as source:
            thread=threading.Thread(target=source.serve_forever);thread.start()
            try:
                endpoint="http://127.0.0.1:"+str(source.server_port)
                digest=hashlib.sha256(manifest).hexdigest()
                n=p.nexus_snapshot(endpoint,"memory",revision,digest,"test-nexus",copied)
                nexus=p.publish(hub,nexus_token,"demo/nexus-memory","nexus","fixture",digest,copied,n,revision,
                                hashlib.sha256((endpoint+"/datasets/memory").encode()).hexdigest())
                assert nexus["changed"] and n==1
                dst=Path(hf_hub_download("demo/nexus-memory","data/memory.jsonl",repo_type="dataset",
                    revision=nexus["revision"],endpoint=hub,token=nexus_token,cache_dir=root/"cache"))
                assert json.loads(dst.read_bytes())["fields"]["memory"]=="reviewed"
            finally: source.shutdown();thread.join()
    finally: child.kill();child.wait()
    child,hub=start(binary,root)
    try:
        api=HfApi(endpoint=hub,token=token)
        assert api.dataset_info("demo/telos-memory").sha==second["revision"]
        assert HfApi(endpoint=hub,token=nexus_token).dataset_info("demo/nexus-memory").sha==nexus["revision"]
        assert HfApi(endpoint=hub,token=atif_token).dataset_info("demo/telos-atif").sha==atif_receipt["revision"]
        assert httpx.get(hub+"/api/datasets/demo/nexus-memory",headers={"Authorization":"Bearer "+token},trust_env=False).status_code==403
    finally: child.kill();child.wait()
    print("PASS reviewed Telos memory/ATIF and Nexus manifest fixture -> stock Hub -> native durable iotaDB; replay, binding, pinned history, restart")

if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp:
        run(str(Path(sys.argv[1]).resolve()),Path(tmp))
