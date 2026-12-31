#!/usr/bin/env python3
"""Live durable and RAM-only controls for indexed Funes deltas and range reads."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import time
import urllib.error
import urllib.request


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(path))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


t = load("test", "test-funes-export.py")
x = load("indexed", "funes-indexed.py")


def row(session, message="x"*160):
    return {"agent":{"name":"synthetic"}, "schema_version":"ATIF-v1.7",
            "session_id":session, "steps":[{"message":message}]}


def run(binary, root, durable):
    source, delta, empty = (root/p for p in ("source","delta","empty"))
    for p in source, delta, empty:
        p.mkdir()
    for i in range(512):
        (source/f"{i}.json").write_text(json.dumps(row(str(i))))
    child, origin = t.start(binary,root,durable)
    try:
        def store():
            return x.export.Store(origin,None,"demo/indexed")
        initial = x.publish(store(),source,16)
        snap = x.Snapshot(store(),initial["revision"])
        assert json.loads(snap.point("256")) == row("256")
        first = snap.store.gets
        started=time.perf_counter()
        for _ in range(8):
            assert json.loads(snap.point("256")) == row("256")
        warm = {"gets":snap.store.gets-first,"elapsed_ms":round((time.perf_counter()-started)*1000,2)}
        assert warm["gets"] == 8
        shard, off, size, digest = snap.index(x.bucket_for("256",16))[x.export.sha(b"256")]
        f = snap.files[shard]
        assert f["size"] > size
        req = urllib.request.Request(snap.store.base+"/objects/"+f["sha256"],
            headers={"Range":f"bytes={off}-{off+size-1}","x-iotadb-range-sha256":"0"*64})
        try:
            urllib.request.urlopen(req).close()
        except urllib.error.HTTPError as exc:
            assert exc.code == 412 and not exc.read()
        else:
            raise AssertionError("wrong range digest accepted")
        # Change one session and delete another in the same bucket.
        delete = next(str(i) for i in range(512) if i!=256 and x.bucket_for(str(i),16)==x.bucket_for("256",16))
        (delta/"changed.json").write_text(json.dumps(row("256","changed")))
        newer=x.publish(store(),delta,parent=initial["revision"],deletes=[delete])
        assert newer["touched_buckets"]==1 and newer["puts"]==4
        assert json.loads(x.Snapshot(store(),newer["revision"]).point("256")) == row("256","changed")
        try:
            x.Snapshot(store(),newer["revision"]).point(delete)
        except KeyError:
            pass
        else:
            raise AssertionError("deleted session still in current index")
        assert json.loads(snap.point(delete))==row(delete)
        replay=x.publish(store(),empty,parent=newer["revision"])
        assert replay["puts"]==0 and replay["revision"]==newer["revision"]
        try:
            x.publish(store(),delta,parent=initial["revision"])
        except ValueError as exc:
            assert "stale" in str(exc)
        else:
            raise AssertionError("stale parent accepted")
        print(json.dumps({"durable":durable,"initial":initial,"delta":newer,"empty_delta":replay,
            "cold_point_gets":first,"warm_eight":warm,"row_bytes":size,"shard_bytes":f["size"]}),flush=True)
    finally:
        child.kill();child.wait()
    child, origin = t.start(binary,root,durable)
    try:
        if durable:
            assert json.loads(x.Snapshot(store(),newer["revision"]).point("256")) == row("256","changed")
            assert json.loads(x.Snapshot(store(),initial["revision"]).point(delete))==row(delete)
        else:
            try:
                x.Snapshot(store(),newer["revision"])
            except urllib.error.HTTPError as exc:
                assert exc.code == 404
            else:
                raise AssertionError("RAM-only snapshot survived")
    finally:
        child.kill();child.wait()


if __name__ == "__main__":
    for durable in (True,False):
        with tempfile.TemporaryDirectory() as tmp:
            run(str(Path(sys.argv[1]).resolve()),Path(tmp),durable)
    print("PASS indexed read/delta/deletion, stale parent, corruption, pinned history, SIGKILL recovery and RAM-only negative control")
