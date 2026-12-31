#!/usr/bin/env python3
"""Optional stock huggingface_hub roundtrip against synthetic native dataset."""
import importlib.util, tempfile, pathlib, json, sys, os
from huggingface_hub import HfApi, hf_hub_download, snapshot_download
spec=importlib.util.spec_from_file_location("tester",pathlib.Path(__file__).with_name("test-funes-export.py"))
t=importlib.util.module_from_spec(spec);spec.loader.exec_module(t)
with tempfile.TemporaryDirectory() as tmp:
 root=pathlib.Path(tmp);src=root/"input";src.mkdir()
 (src/"s.json").write_text(json.dumps({"schema_version":"ATIF-v1.7","session_id":"synthetic","agent":{"name":"synthetic"},"steps":[{"message":"synthetic"}]}))
 child,origin=t.start(str(pathlib.Path(sys.argv[1]).resolve()),root,True)
 try:
  receipt=t.exporter.publish(t.exporter.Store(origin,None,"demo/memory"),src,True)
  api=HfApi(endpoint=origin,token=False)
  info=api.dataset_info("demo/memory",revision="main");assert info.sha==receipt["revision"]
  p=hf_hub_download("demo/memory","data/train-00000.jsonl",repo_type="dataset",revision=info.sha,endpoint=origin,token=False,cache_dir=root/"cache")
  assert json.loads(pathlib.Path(p).read_text())["session_id"]=="synthetic"
  snap=snapshot_download("demo/memory",repo_type="dataset",revision=info.sha,endpoint=origin,token=False,cache_dir=root/"snapshot")
  assert json.loads((pathlib.Path(snap)/"data/train-00000.jsonl").read_text())["session_id"]=="synthetic"
  print("PASS HfApi.dataset_info + hf_hub_download + snapshot_download, exact revision",info.sha)
 finally:
  child.kill();child.wait()
