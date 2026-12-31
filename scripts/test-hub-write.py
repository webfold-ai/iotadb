#!/usr/bin/env python3
"""Native live test of stock HF writes, atomicity, incremental imports and restart."""
import concurrent.futures
import importlib.util
import json
import pathlib
import sys
import tempfile
import urllib.request
import urllib.error
from huggingface_hub import HfApi, CommitOperationAdd, CommitOperationDelete, hf_hub_download, snapshot_download
import pyarrow as pa
import pyarrow.parquet as pq


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, pathlib.Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


t = load("tester", "test-funes-export.py")
p = load("parquet_import", "parquet-import.py")

with tempfile.TemporaryDirectory() as tmp:
    root = pathlib.Path(tmp)
    binary = str(pathlib.Path(sys.argv[1]).resolve())
    child, origin = t.start(binary, root, True)
    try:
        api = HfApi(endpoint=origin, token=False)
        repo = "demo/write"
        api.create_repo(repo, repo_type="dataset", private=True)
        api.create_repo(repo, repo_type="dataset", private=True, exist_ok=True)
        empty = api.dataset_info(repo).sha
        from hub_contract import exercise
        exercise(origin, repo)
        first = api.create_commit(repo, repo_type="dataset", commit_message="first",
            parent_commit=empty[:40], operations=[
                CommitOperationAdd(path_in_repo="data/a.jsonl", path_or_fileobj=b'{"id":1}\n'),
                CommitOperationAdd(path_in_repo="data/b.jsonl", path_or_fileobj=b'{"id":2}\n')]).oid
        assert len(first) == 64
        def race(i):
            try:
                api.create_commit(repo, repo_type="dataset", commit_message="race",
                    parent_commit=first[:40], operations=[
                        CommitOperationAdd(path_in_repo=f"data/race-{i}.jsonl", path_or_fileobj=b'{}\n')])
                return True
            except Exception as e:
                if getattr(getattr(e, "response", None), "status_code", None) != 409:
                    raise
                return False
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            assert sum(pool.map(race, range(4))) == 1
        head = api.dataset_info(repo).sha
        # The first operation is valid, the second unsupported: neither becomes visible.
        bad = b'{"key":"header","value":{"summary":"invalid"}}\n{"key":"file","value":{"path":"bad.txt","encoding":"base64","content":"eA=="}}\n{"key":"lfsFile","value":{"path":"broken"}}\n'
        try:
            urllib.request.urlopen(urllib.request.Request(origin+"/api/datasets/demo/write/commit/main", data=bad))
            raise AssertionError("unsupported commit accepted")
        except urllib.error.HTTPError as exc:
            assert exc.code == 400
        assert api.dataset_info(repo).sha == head
        final = api.create_commit(repo, repo_type="dataset", commit_message="delete",
            parent_commit=head[:40], operations=[CommitOperationDelete(path_in_repo="data/b.jsonl")]).oid
        old = hf_hub_download(repo, "data/b.jsonl", repo_type="dataset", revision=first,
                              endpoint=origin, token=False, cache_dir=root/"old")
        assert pathlib.Path(old).read_bytes() == b'{"id":2}\n'
        source = root/"funes";source.mkdir()
        for i in range(1000):
            (source/f"{i:04}.json").write_text(json.dumps({"schema_version":"ATIF-v1.7","session_id":str(i),
                "agent":{"name":"synthetic"},"steps":[{"message":"x"*160}]}))
        def publish():
            return t.exporter.publish(t.exporter.Store(origin,None,"demo/funes"),source,True,16)
        initial = publish()
        repeat = publish()
        assert repeat["puts"] == 0 and repeat["revision"] == initial["revision"]
        row = json.loads((source/"0000.json").read_text());row["steps"][0]["message"] = "changed"
        (source/"0000.json").write_text(json.dumps(row))
        delta = publish()
        assert delta["puts"] == 3 and delta["revision"] != initial["revision"], delta
        print(json.dumps({"incremental_initial":initial,"incremental_replay":repeat,"incremental_delta":delta}))
        # A real typed Parquet fixture larger than the object limit.
        table = pa.table({"id": list(range(10000)), "blob": [bytes(((i*31+j*17)%251 for j in range(512))) for i in range(10000)]})
        parquet = root/"input.parquet"
        pq.write_table(table, parquet, compression="none", use_dictionary=False)
        assert parquet.stat().st_size > 4_000_000
        pr = p.export.publish_files(p.export.Store(origin,None,"demo/parquet"),p.parquet_shards([parquet]),True,incremental=True)
        snap = snapshot_download("demo/parquet", repo_type="dataset", revision=pr["revision"],
                                 endpoint=origin,token=False,cache_dir=root/"pq")
        result = pa.concat_tables([pq.read_table(x) for x in sorted(pathlib.Path(snap).rglob("*.parquet"))])
        assert result.equals(table)
        print(json.dumps({"parquet_rows":len(result),"source_bytes":parquet.stat().st_size,"receipt":pr}))
    finally:
        child.kill();child.wait()
    child, origin = t.start(binary, root, True)
    try:
        api = HfApi(endpoint=origin,token=False)
        assert api.dataset_info(repo).sha == final
        assert api.dataset_info("demo/funes").sha == delta["revision"]
        assert api.dataset_info("demo/parquet").sha == pr["revision"]
        assert "data/b.jsonl" not in [f.rfilename for f in api.dataset_info(repo).siblings]
        print("PASS stock HF create/commit/delete, competing CAS, failed commit, old revision, incremental, Parquet schema/rows, SIGKILL recovery")
    finally:
        child.kill();child.wait()
