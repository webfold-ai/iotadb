#!/usr/bin/env python3
"""Native durable Hub + actual Corpusforge-generated shard dirs."""
import importlib.util,json,pathlib,tempfile,time,sys
from huggingface_hub import hf_hub_download
def load(n):
    s=importlib.util.spec_from_file_location(n,pathlib.Path(__file__).with_name(n+".py"))
    m=importlib.util.module_from_spec(s);s.loader.exec_module(m);return m
fixture=load("test-publish-memory");p=load("publish-corpus-shards")
binary,verifier,initial,changed=map(lambda s:pathlib.Path(s).resolve(),sys.argv[1:])
with tempfile.TemporaryDirectory() as tmp:
    root=pathlib.Path(tmp);repo="demo/corpus-shards";token=fixture.mint(str(binary),root,"corpus",repo)
    child,hub=fixture.start(str(binary),root)
    try:
        def run(source):
            t=time.perf_counter();r=p.publish(hub,token,repo,"fixture",source,verifier,p.sha((source/"manifest.json").read_bytes()))
            r["ms"]=(time.perf_counter()-t)*1000;print(json.dumps(r),flush=True);return r
        first=run(initial);assert first["changed"]
        second=run(initial);assert not second["changed"]
        delta=run(changed);assert delta["changed"] and delta["payload_bytes"]<first["payload_bytes"]
        no_op=run(changed);assert not no_op["changed"]
        child.kill();child.wait();child,hub=fixture.start(str(binary),root);assert not run(changed)["changed"]
        # Immutable original snapshot still supplies the prior manifest.
        f=pathlib.Path(hf_hub_download(repo,"manifest.json",repo_type="dataset",revision=first["revision"],endpoint=hub,token=token,cache_dir=root/"cache"))
        assert f.read_bytes()==(initial/"manifest.json").read_bytes()
        try:p.publish(hub,token,repo,"other",changed,verifier,p.sha((changed/"manifest.json").read_bytes()))
        except ValueError as exc:assert "binding" in str(exc)
        else:raise AssertionError("foreign binding accepted")
    finally:child.kill();child.wait()
