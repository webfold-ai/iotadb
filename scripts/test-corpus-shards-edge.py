#!/usr/bin/env python3
"""Same verified Corpusforge publication against the existing artifact Worker."""
import hashlib,importlib.util,json,os,pathlib,secrets,socket,subprocess,sys,tempfile,time
os.environ["HF_HUB_DISABLE_XET"]="1"
os.environ["HF_HUB_DISABLE_PROGRESS_BARS"]="1"
from huggingface_hub import set_client_factory,hf_hub_download
import httpx
set_client_factory(lambda:httpx.Client(trust_env=False,follow_redirects=True,timeout=90))
s=importlib.util.spec_from_file_location("publish",pathlib.Path(__file__).with_name("publish-corpus-shards.py"));p=importlib.util.module_from_spec(s);s.loader.exec_module(p)
edge,verifier,initial,changed=map(lambda s:pathlib.Path(s).resolve(),sys.argv[1:5]);label=sys.argv[5]
wirefold=pathlib.Path(sys.argv[6]).resolve() if len(sys.argv)>6 else None
reader,writer,key=(secrets.token_hex(32) for _ in range(3));repo="demo/large"
with tempfile.TemporaryDirectory() as tmp:
    root=pathlib.Path(tmp)
    def start():
        with socket.socket() as s:s.bind(("127.0.0.1",0));port=s.getsockname()[1]
        env=dict(os.environ,PORT=str(port),STATE=str(root/"state"),READER=reader,WRITER=writer,LFS_KEY=key,REGISTRY="datasets")
        proc=subprocess.Popen(["node","tests/artifact-server.mjs"],cwd=edge,env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
        hub=f"http://127.0.0.1:{port}";assert proc.stdout.readline().strip()==hub
        return proc,hub
    proc,hub=start()
    try:
        indices=[];previous={}
        def run(source):
            reviewed=p.sha((source/"manifest.json").read_bytes());reuse=previous.get(reviewed)
            index=(pathlib.Path(reuse[0]) if reuse else root/f"inventory-{len(indices)}") if wirefold else None
            t=time.perf_counter();r=p.publish(hub,writer,repo,"fixture",source,verifier,reviewed,index,wirefold,(reviewed,reuse[1]) if reuse else None)
            if wirefold:
                assert r["inventory_reused"]==bool(reuse)
                previous[reviewed]=(str(index),r["inventory_sha256"]);indices.append(previous[reviewed])
            r["ms"]=(time.perf_counter()-t)*1000;r["backend"]=label;print(json.dumps(r),flush=True);return r
        first=run(initial);assert first["changed"];assert not run(initial)["changed"]
        delta=run(changed);assert delta["changed"] and delta["payload_bytes"]<first["payload_bytes"];assert not run(changed)["changed"]
        if wirefold:
            assert not subprocess.check_output([str(wirefold),"diff",*indices[0],*indices[1]],text=True)
            assert subprocess.check_output([str(wirefold),"diff",*indices[0],*indices[2]],text=True)
        proc.stdin.close();proc.wait(timeout=15);proc,hub=start();assert not run(changed)["changed"]
        got=pathlib.Path(hf_hub_download(repo,"manifest.json",repo_type="dataset",revision=first["revision"],endpoint=hub,token=reader,cache_dir=root/"cache"));assert got.read_bytes()==(initial/"manifest.json").read_bytes()
    finally:proc.stdin.close();proc.wait(timeout=15)
