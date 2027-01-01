#!/usr/bin/env python3
"""Live stock-Hub auth, cross-repo, raw S3 bypass, revocation controls."""
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

from huggingface_hub import HfApi, CommitOperationAdd


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        return sock.getsockname()[1]


def main():
    bin_dir = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        def mint(label, tenant, mode, repo):
            file = root/label
            output = subprocess.check_output([str(bin_dir/"iotadb-mint-key"),str(root/"keys"),
                tenant,label,str(file),mode,repo], text=True)
            key_id = re.search(r"minted key id (\S+)",output).group(1)
            return file.read_text().strip(), key_id
        reader,rid=mint("reader","tenant","--dataset-read","demo/one")
        writer,_=mint("writer","tenant","--dataset-write","demo/one")
        other,_=mint("other","tenant","--dataset-write","demo/two")
        foreign,_=mint("foreign","other-tenant","--dataset-write","demo/one")
        def start():
            ports=[port() for _ in range(3)]
            env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(root/"data"),
                IOTADB_LAKE_DIR=str(root/"lake"),IOTADB_KLEIS_DIR=str(root/"keys"),IOTADB_AUTH_TENANT="tenant")
            env.pop("IOTADB_ALLOW_UNAUTHENTICATED",None);env.pop("IOTADB_EPHEMERAL",None)
            origin=f"http://127.0.0.1:{ports[0]}"
            child=subprocess.Popen([str(bin_dir/"iotadb-server"),*map(str,ports)],env=env,
                stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            for _ in range(200):
                if child.poll() is not None:raise RuntimeError("server exited")
                try:
                    with socket.create_connection(("127.0.0.1",ports[0]),timeout=.1):return child,origin,ports[1]
                except OSError:time.sleep(.05)
            child.kill();child.wait();raise RuntimeError("server not ready")
        def status(path,token,method="GET",data=None):
            headers={"Authorization":"Bearer "+token,"Content-Type":"application/json"} if token else {}
            req=urllib.request.Request(origin+path,data=data,headers=headers,method=method)
            try:
                with urllib.request.urlopen(req,timeout=10) as r:return r.status
            except urllib.error.HTTPError as e:return e.code
        child,origin,resp=start()
        try:
            api=HfApi(endpoint=origin,token=writer)
            api.create_repo("demo/one",repo_type="dataset",private=True)
            p=api.dataset_info("demo/one").sha
            head=api.create_commit("demo/one",repo_type="dataset",commit_message="scope",
              parent_commit=p[:40],operations=[CommitOperationAdd(path_in_repo="data/file",path_or_fileobj=b"verified")]).oid
            HfApi(endpoint=origin,token=other).create_repo("demo/two",repo_type="dataset",private=True)
            assert status("/api/datasets/demo/one",reader)==200
            assert status(f"/datasets/demo/one/resolve/{head}/data/file",reader)==200
            assert status("/s3/hf/demo/one/main",reader)==200
            for key in (reader,writer):
                assert status("/api/datasets/demo/two",key)==403
                assert status("/s3/hf/demo/two/main",key)==403
                assert status("/s3/hf/demo/one/main",key,"PUT",b"bad")==403
                assert status("/s3/hf/demo/one/main",key,"DELETE")==403
                assert status("/s3",key)==403
                assert status("/rel/write",key,"POST",b"{}")==403
                assert status("/api/datasets/demo/one/../two",key)==403
                assert status("/api/datasets/demo/%6fne",key)==403
            assert status("/api/datasets/demo/one/commit/main",reader,"POST",b"{}")==403
            create=json.dumps({"organization":"demo","name":"two","type":"dataset","private":True}).encode()
            assert status("/api/repos/create",writer,"POST",create)==403
            assert status("/api/datasets/demo/one",foreign)==401
            assert status("/api/datasets/demo/one",None)==401
            with socket.create_connection(("127.0.0.1",resp),timeout=2) as s:
                secret=reader.encode()
                s.sendall(b"*2\r\n$4\r\nAUTH\r\n$"+str(len(secret)).encode()+b"\r\n"+secret+b"\r\n")
                assert s.recv(1024).startswith(b"-")
        finally:
            child.kill();child.wait()
        subprocess.run([str(bin_dir/"iotadb-revoke-key"),str(root/"keys"),"tenant",rid],
                       check=True,stdout=subprocess.DEVNULL)
        child,origin,_=start()
        try:
            assert status("/api/datasets/demo/one",reader)==401
            assert status("/api/datasets/demo/one",writer)==200
            assert status("/api/datasets/demo/two",other)==200
        finally:
            child.kill();child.wait()
    print("PASS stock scoped write/read, cross-repository and cross-tenant denial, raw S3 mutation and RESP bypass denial, revoke/restart")


if __name__=="__main__":main()
