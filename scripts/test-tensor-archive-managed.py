#!/usr/bin/env python3
"""Dedicated authenticated managed QA only; never target production or user data."""
import hashlib,importlib.util,json,os,pathlib,tempfile,time
os.environ["HF_HUB_DISABLE_XET"]="1"
os.environ["HF_HUB_DISABLE_PROGRESS_BARS"]="1"
import httpx,torch
from safetensors.torch import save_file
from huggingface_hub import HfApi,CommitOperationAdd,hf_hub_download
spec=importlib.util.spec_from_file_location("archive",pathlib.Path(__file__).with_name("tensor-archive.py"))
archive=importlib.util.module_from_spec(spec);spec.loader.exec_module(archive)
endpoint=os.environ["QA_ENDPOINT"]
if not endpoint.startswith("https://iotadb-hub-model-qa-") or not endpoint.endswith(".workers.dev"):
    raise ValueError("dedicated QA endpoint required")
token=os.environ["QA_TOKEN"];repo="qa/model"
api=HfApi(endpoint=endpoint,token=token)
with tempfile.TemporaryDirectory() as tmp:
    root=pathlib.Path(tmp);source=root/"checkpoint.safetensors";packed=root/"packed"
    torch.set_num_threads(1);torch.manual_seed(124)
    save_file({"weight":torch.randn(3*1024*1024).to(torch.bfloat16)},source)
    digest=archive.pack(source,packed);raw=source.read_bytes();expected=hashlib.sha256(raw).hexdigest()
    with httpx.Client(timeout=120,follow_redirects=True,headers={"Authorization":"Bearer "+token}) as http:
        t=time.perf_counter();http.put(endpoint+"/qa/plain",content=raw).raise_for_status();upload=(time.perf_counter()-t)*1000
        t=time.perf_counter();r=http.get(endpoint+"/qa/plain");r.raise_for_status();assert hashlib.sha256(r.content).hexdigest()==expected
        print(json.dumps(dict(mode="direct-r2",bytes=len(raw),upload_ms=upload,download_ms=(time.perf_counter()-t)*1000,verified=True)),flush=True)
    for mode,files in [("hub-plain",[source]),("hub-zipnn",[packed/"payload.znn",packed/"manifest.json"])]:
        parent=api.model_info(repo).sha;t=time.perf_counter()
        receipt=api.create_commit(repo,repo_type="model",parent_commit=parent[:40],operations=[CommitOperationAdd("zipnn-qa/"+f.name,f) for f in files],commit_message="Synthetic ZipNN QA")
        upload=(time.perf_counter()-t)*1000;t=time.perf_counter();dest=root/mode;dest.mkdir()
        for f in files:
            got=pathlib.Path(hf_hub_download(repo,"zipnn-qa/"+f.name,repo_type="model",revision=receipt.oid,endpoint=endpoint,token=token,cache_dir=root/(mode+"cache")))
            data=got.read_bytes();assert hashlib.sha256(data).digest()==hashlib.sha256(f.read_bytes()).digest()
            (dest/f.name).write_bytes(data)
        download=(time.perf_counter()-t)*1000
        if mode=="hub-zipnn":
            archive.restore(dest,root/"restored.safetensors",digest)
            assert (root/"restored.safetensors").read_bytes()==raw
        print(json.dumps(dict(mode=mode,bytes=sum(f.stat().st_size for f in files),upload_ms=upload,download_ms=download,revision=receipt.oid,verified=True)),flush=True)
