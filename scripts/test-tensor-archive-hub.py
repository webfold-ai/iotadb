#!/usr/bin/env python3
"""Benchmark opaque ZipNN derivative vs ordinary safetensors on a scoped local Hub.
Use a fresh isolated repo for each run; no external uploads.
"""
import argparse,hashlib,importlib.util,json,os,pathlib,secrets,socket,subprocess,tempfile,time
os.environ["HF_HUB_DISABLE_XET"]="1"
os.environ["HF_HUB_DISABLE_PROGRESS_BARS"]="1"
from huggingface_hub import HfApi,CommitOperationAdd,hf_hub_download,set_client_factory
import httpx
set_client_factory(lambda:httpx.Client(trust_env=False,follow_redirects=True,timeout=90))
import torch
from safetensors.torch import save_file
spec=importlib.util.spec_from_file_location("archive",pathlib.Path(__file__).with_name("tensor-archive.py"))
archive=importlib.util.module_from_spec(spec);spec.loader.exec_module(archive)

def port():
    with socket.socket() as sock:sock.bind(("127.0.0.1",0));return sock.getsockname()[1]

def run(a,root):
    repo="demo/large";p=port();hub=f"http://127.0.0.1:{p}"
    if a.native:
        token_path=root/"writer"
        subprocess.run([str(a.native.with_name("iotadb-mint-key")),str(root/"keys"),"tenant","writer",str(token_path),"--model-write",repo],check=True,stdout=subprocess.DEVNULL)
        token=token_path.read_text().strip()
        blob=port();env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(root/"data"),IOTADB_LAKE_DIR=str(root/"lake"),IOTADB_KLEIS_DIR=str(root/"keys"),IOTADB_AUTH_TENANT="tenant",IOTADB_BLOB_PORT=str(blob),IOTADB_HUB_BLOB_ORIGIN=f"http://127.0.0.1:{blob}")
        proc=subprocess.Popen([str(a.native),str(p),str(port()),str(port())],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    else:
        token=secrets.token_hex(32)
        env=dict(os.environ,PORT=str(p),STATE=str(root/"state"),READER=secrets.token_hex(32),WRITER=token,LFS_KEY=secrets.token_hex(32),REGISTRY="models")
        # Writer can commit; reads require the independent reader token.
        proc=subprocess.Popen(["node","tests/artifact-server.mjs"],cwd=a.edge,env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
        assert proc.stdout.readline().strip()==hub
    try:
        for _ in range(200):
            try:
                with socket.create_connection(("127.0.0.1",p),timeout=.1):break
            except OSError:time.sleep(.05)
        else:raise RuntimeError("Hub not ready")
        torch.manual_seed(42);torch.set_num_threads(1)
        source=root/"model.safetensors";save_file({"weight":torch.randn(4*1024*1024).to(torch.bfloat16)},source)
        packed=root/"packed";digest=archive.pack(source,packed)
        api=HfApi(endpoint=hub,token=token);api.create_repo(repo,repo_type="model",private=True)
        reader=token if a.native else env["READER"]
        for mode,files in [("plain",[source]),("zipnn",[packed/"payload.znn",packed/"manifest.json"])]:
            parent=api.model_info(repo).sha
            t=time.perf_counter();r=api.create_commit(repo,repo_type="model",operations=[CommitOperationAdd(f.name,f) for f in files],parent_commit=parent[:40],commit_message=mode)
            upload=(time.perf_counter()-t)*1000;t=time.perf_counter()
            cache=root/(mode+"download");cache.mkdir()
            for f in files:
                got=pathlib.Path(hf_hub_download(repo,f.name,revision=r.oid,repo_type="model",endpoint=hub,token=reader,cache_dir=root/(mode+"cache")))
                assert hashlib.sha256(got.read_bytes()).digest()==hashlib.sha256(f.read_bytes()).digest()
                (cache/f.name).write_bytes(got.read_bytes())
            download=(time.perf_counter()-t)*1000
            if mode=="zipnn":
                archive.restore(cache,root/"restored.safetensors",digest)
                assert (root/"restored.safetensors").read_bytes()==source.read_bytes()
            print(json.dumps(dict(backend=a.label,mode=mode,bytes=sum(f.stat().st_size for f in files),upload_ms=upload,download_ms=download,revision=r.oid,verified=True)),flush=True)
    finally:
        if a.native:proc.kill()
        else:proc.stdin.close()
        proc.wait(timeout=15)

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__);g=p.add_mutually_exclusive_group(required=True)
    g.add_argument("--native",type=pathlib.Path);g.add_argument("--edge",type=pathlib.Path)
    p.add_argument("--label",required=True);a=p.parse_args()
    if a.native:a.native=a.native.resolve()
    if a.edge:a.edge=a.edge.resolve()
    with tempfile.TemporaryDirectory() as tmp:run(a,pathlib.Path(tmp))
