#!/usr/bin/env python3
"""Stock Hub uploads, Xet transfers, git-lfs smudge and pinned upstream import."""
import secrets
import hashlib
import shutil
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import threading
if "--mirror" not in sys.argv and "--xet" not in sys.argv: os.environ["HF_HUB_DISABLE_XET"]="1"
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from hub_mirror import Mirror, server, verify
import hf_xet
from huggingface_hub import HfApi, CommitOperationAdd, hf_hub_download, set_client_factory
import httpx
set_client_factory(lambda: httpx.Client(trust_env=False, follow_redirects=True, timeout=60))

http = httpx.Client(trust_env=False, timeout=60)

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0)); return s.getsockname()[1]

def sha(path):
    with path.open("rb") as f: return hashlib.file_digest(f,"sha256").hexdigest()

with tempfile.TemporaryDirectory() as temp:
    root = Path(temp); bin_dir = Path(sys.argv[1]).resolve()
    edge = sys.argv[1]=="edge"
    worker_xet=edge and "--xet" in sys.argv and "--sidecar" not in sys.argv
    lfs_key = secrets.token_hex(32)
    def mint(label, mode, repo):
        if edge: return secrets.token_hex(32)
        dst = root/label
        subprocess.run([str(bin_dir/"iotadb-mint-key"),str(root/"keys"),"tenant",label,str(dst),mode,repo],
                       check=True,stdout=subprocess.DEVNULL)
        return dst.read_text().strip()
    kind=sys.argv[3]
    writer=mint("writer","--"+kind+"-write","demo/large")
    reader=mint("reader","--"+kind+"-read","demo/large")
    def start():
        ports=[port() for _ in range(4)]
        origin=f"http://127.0.0.1:{ports[0]}"; blob=f"http://127.0.0.1:{ports[3]}"
        if edge:
            child=subprocess.Popen(["node","tests/artifact-server.mjs"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True,
                env=dict(os.environ,REGISTRY="datasets" if "--mirror" in sys.argv else kind+"s",WORKER_XET=sys.argv[3]+"s" if worker_xet else "",PORT=str(ports[0]),STATE=str(root/"storage"),READER=reader,WRITER=writer,LFS_KEY=lfs_key))
            actual=child.stdout.readline().strip()
            assert actual==origin,(actual,origin)
            return child,origin,origin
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
        for i in range(mib):
            if "--pattern" in sys.argv:
                f.write((bytes([i%2,0,0,1])*262144))
            else:
                f.write(hashlib.shake_256(str(i).encode()).digest(1024*1024))
        f.write(b"tail")
    size=source.stat().st_size;oid=sha(source)
    child,origin,blob=start()
    client=secrets.token_hex(32)
    mirror = "--mirror" in sys.argv
    if mirror:
        # Exercise official Xet shard/xorb encoding and reconstruction on local CAS.
        cas = "local://"+str(root/"cas")
        xet = hf_xet.upload_files([str(source)],cas,None,None,None,kind)[0]
        assert xet.sha256 == oid
        expected = {"size":size,"sha256":oid,"xet":xet.hash}
        for field in ("xet","sha256"):
            try:
                verify(source,{**expected,field:"0"*64})
            except ValueError:
                pass
            else:
                raise AssertionError("incorrect identity accepted")
        calls=[]
        def fetch(spec, name):
            calls.append(name)
            out=root/"reconstructed"
            hf_xet.download_files([hf_xet.PyXetDownloadInfo(str(out),xet.hash,size)],cas,None,None,None)
            return out
        spec=dict(id="demo/large",kind=kind+"s",source="source/model",revision="1"*40,
                  files={"model.bin":expected},writer=writer,destination=origin)
        httpd=server(("127.0.0.1",0),[Mirror(spec,fetch)],"m"*32)
        threading.Thread(target=httpd.serve_forever,daemon=True).start()
        os.environ["MIRROR"]="http://127.0.0.1:"+str(httpd.server_port)
    if worker_xet:
        os.environ["XET"]=origin
    elif "--xet" in sys.argv:
        import hub_xet
        config=dict(kind=kind+"s",id="demo/large",issuer="x"*32,nativeKind=kind,writer=writer,destination=origin,blob=blob)
        ingest=hub_xet.serve(config,("127.0.0.1",0))
        seen=[]
        class Observed(ingest.RequestHandlerClass):
            def do_GET(self):
                seen.append(self.path.split("/")[1])
                super().do_GET()
        ingest.RequestHandlerClass=Observed
        config["origin"]=os.environ["XET"]="http://127.0.0.1:"+str(ingest.server_port)
        threading.Thread(target=ingest.serve_forever,daemon=True).start()
    gateway=subprocess.Popen(["node","tests/native-product.mjs"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True,
        env=dict(os.environ,SOURCE=sys.argv[4],KIND=kind,ORIGIN=origin,BLOB=blob,READER=reader,WRITER=writer,CLIENT=client))
    try:
        endpoint=gateway.stdout.readline().strip()
        assert endpoint.startswith("http://127.0.0.1:")
        api=HfApi(endpoint=endpoint,token=client)
        opts=dict(repo_id="demo/large",repo_type=kind)
        assert http.post(endpoint+"/api/"+kind+"s/demo/large/commit/main",headers={"Authorization":"Bearer invalid"}).status_code==404
        if mirror:
            assert calls==[]
            pin=api.repo_info(**opts).sha
            dest=Path(hf_hub_download(**opts,filename="model.bin",revision=pin,
                     endpoint=endpoint,token=client,cache_dir=root/"cache"))
            assert sha(dest)==oid and calls==["model.bin"]
            assert Mirror(spec,fetch).ensure()==pin and len(calls)==1
            if edge:
                reference=next(json.loads(line) for line in Path("native-results.jsonl").read_text().splitlines()
                               if json.loads(line)["mode"]=="mirror")
                assert (pin,xet.hash,oid)==(reference["pin"],reference["xet"],reference["sha256"])
            print(json.dumps(dict(kind=kind,xet=xet.hash,sha256=oid,bytes=size,imports=len(calls),pin=pin)))
        else:
            api.create_repo(**opts,private=True)
            parent=api.repo_info(**opts).sha
            t=time.monotonic()
            commit=api.create_commit(**opts,commit_message="test",parent_commit=parent[:40],operations=[
               CommitOperationAdd(path_in_repo="model.bin",path_or_fileobj=source),
               CommitOperationAdd(path_in_repo="config.json",path_or_fileobj=b"{}")])
            uploaded=time.monotonic()
            if edge and "--pattern" not in sys.argv:
                mode="xet" if "--xet" in sys.argv else "lfs"
                records=map(json.loads,Path("native-results.jsonl").read_text().splitlines())
                reference=next(r for r in records if (r["kind"],r["bytes"],r["mode"])==(kind,size,mode))
                assert commit.oid==reference["commit"]
                print("native revision parity",mode)
            assert api.repo_info(**opts).sha==commit.oid
            for key in ("deletedFile","deletedFolder"):
                body=[{"key":"header","value":{"summary":"invalid delete"}},
                      {"key":key,"value":{"path":"missing"}}]
                bad=http.post(endpoint+"/api/"+kind+"s/demo/large/commit/main",
                    headers={"Authorization":"Bearer "+client},content="\n".join(map(json.dumps,body)))
                assert bad.status_code==400 and api.repo_info(**opts).sha==commit.oid
            assert api.list_repo_refs(**opts).branches[0].target_commit==commit.oid
            assert sorted(api.list_repo_files(**opts))==["config.json","model.bin"]
            assert api.repo_info(**opts,revision=parent).siblings==[]
            dest=Path(hf_hub_download(**opts,filename="model.bin",revision=commit.oid,
                         endpoint=endpoint,token=client,cache_dir=root/"cache"))
            assert sha(dest)==oid
            print(json.dumps(dict(kind=kind,bytes=size,upload_ms=round((uploaded-t)*1000,1),
                 read_and_verify_ms=round((time.monotonic()-uploaded)*1000,1),commit=commit.oid)))
            if worker_xet:
                assert http.post(origin+"/v1/shards",content=b"bad").status_code==403
                assert http.get(endpoint+"/api/"+kind+"s/demo/large/xet-write-token/main",
                                headers={"Authorization":"Bearer invalid"}).status_code==404
                path=("/datasets" if kind=="dataset" else "")+"/demo/large/resolve/main/model.bin"
                head=http.head(endpoint+path,headers={"authorization":"Bearer "+client})
                xhash=hf_xet.hash_files([str(source)])[0].hash
                assert head.headers["x-xet-hash"]==xhash
                print("Worker Xet encoding verified",xhash)
            elif "--xet" in sys.argv:
                assert http.get(config["origin"]+"/v2/reconstructions/"+"a"*64).status_code==404
                assert http.post(config["origin"]+"/v1/shards",content=b"bad").status_code==403
                assert http.get(endpoint+"/api/"+kind+"s/demo/large/xet-write-token/main",
                                headers={"Authorization":"Bearer invalid"}).status_code==404
                assert "v2" in seen and len(seen)>=2, seen
                print("Xet v2 reconstruction and transfer observed")
            shutil.rmtree(root/"cache")
            source.unlink()
            repo=root/"git"
            subprocess.run(["git","init","-q","-b","main",repo],check=True)
            subprocess.run(["git","-c","user.name=fixture","-c","user.email=fixture@example.invalid",
                            "commit","-q","--allow-empty","-m","fixture"],cwd=repo,check=True)
            lfs=endpoint+("/datasets" if kind=="dataset" else "")+"/demo/large.git/info/lfs"
            pointer=f"version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n".encode()
            with (root/"smudged").open("wb") as out:
                subprocess.run(["git","-c","lfs.url="+lfs,"lfs","smudge","--","model.bin"],cwd=repo,
                    input=pointer,stdout=out,check=True,timeout=30,env=dict(os.environ,GIT_CONFIG_COUNT="1",
                        GIT_CONFIG_KEY_0="http."+endpoint+"/.extraheader",GIT_CONFIG_VALUE_0="Authorization: Bearer "+client))
            assert sha(root/"smudged")==oid
            (root/"smudged").unlink()
            shutil.rmtree(repo)
            print("git-lfs smudge verified")
            payload='{"key":"header","value":{"summary":"stale","parentCommit":"'+parent+'"}}\n{"key":"deletedFile","value":{"path":"config.json"}}\n'
            assert http.post(endpoint+"/api/"+kind+"s/demo/large/commit/main",content=payload,
                             headers={"Authorization":"Bearer "+client}).status_code==409
            assert api.repo_info(**opts).sha==commit.oid
            print("stale commit refused")
            api.upload_file(**opts,path_or_fileobj=b"hello",path_in_repo="README.md")
            assert "README.md" in api.list_repo_files(**opts)
            api.delete_file(**opts,path_in_repo="README.md")
            assert api.repo_info(**opts).sha==commit.oid
            print("upload_file + delete_file restored original content identity")
            if edge:
                child.stdin.close()
                assert child.wait(timeout=10)==0
                child,origin,blob=start()
                # Bypass Xet staging and all client caches after a full runtime restart.
                auth={"Authorization":"Bearer "+reader}
                url=origin+("/datasets" if kind=="dataset" else "")+"/demo/large/resolve/"+commit.oid+"/model.bin"
                ticket=http.head(url,headers=auth)
                assert ticket.status_code==302 and ticket.headers["x-repo-commit"]==commit.oid
                with http.stream("GET",ticket.headers["location"]) as response:
                    assert response.status_code==200
                    h=hashlib.sha256()
                    for b in response.iter_bytes(): h.update(b)
                    assert h.hexdigest()==oid
                print("cold restart R2 reconstruction verified")
                if worker_xet:
                    grant=http.post(origin+"/read/"+kind+"s/demo/large/"+oid,
                        headers={"authorization":"Bearer "+"x"*32}).raise_for_status().json()
                    assert grant["hash"]==xhash
                    out=root/"cold-xet"
                    hf_xet.download_files([hf_xet.PyXetDownloadInfo(str(out),xhash,size)],origin,
                        (grant["accessToken"],grant["exp"]),None,None)
                    assert sha(out)==oid
                    print("cold restart Xet v2 verified")
    finally:
        if mirror: httpd.shutdown()
        gateway.stdin.close()
        if edge: child.stdin.close()
        else: child.kill()
        child.wait(timeout=10)
        gateway.wait(timeout=10)
