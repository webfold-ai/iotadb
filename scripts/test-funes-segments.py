#!/usr/bin/env python3
"""Seeded state transitions on native Lorelake, including large rows and repacking."""
import importlib.util
import json
from pathlib import Path
import random
import sys
import tempfile

spec = importlib.util.spec_from_file_location("test", Path(__file__).with_name("test-funes-indexed.py"))
t = importlib.util.module_from_spec(spec)
spec.loader.exec_module(t)
x = t.x


def run(binary, root):
    source = root / "source"
    source.mkdir()
    rng = random.Random(20261231)
    expected = {str(i): t.row(str(i), "x" * 1000) for i in range(80)}
    for session, obj in expected.items():
        (source / (session + ".json")).write_text(json.dumps(obj))
    process, origin = t.t.start(binary, root, True)
    try:
        def store():
            return x.export.Store(origin, None, "demo/segments")

        first = x.publish(store(), source, 4, segment_bytes=4096)
        revision = first["revision"]
        witness = x.Snapshot(store(), revision)
        assert witness.point("0")
        for step in range(40):
            delta = root / f"delta-{step}"
            delta.mkdir()
            keys = list(expected)
            deleted = rng.sample(keys, min(len(keys), rng.randrange(3)))
            for key in deleted:
                expected.pop(key)
            updates = rng.sample(list(expected), min(len(expected), rng.randrange(1, 5)))
            updates += [f"new-{step}"]
            for key in updates:
                obj = t.row(key, "z" * rng.choice([10, 900, 3000, 9000]))
                expected[key] = obj
                (delta / (key + ".json")).write_text(json.dumps(obj))
            parent = x.Snapshot(store(), revision)
            changed_buckets = {x.bucket_for(k, 4) for k in updates + deleted}
            result = x.publish(store(), delta, parent=revision, deletes=deleted)
            revision = result["revision"]
            snap = x.Snapshot(store(), revision)
            actual = {}
            for bucket in range(4):
                actual.update({s: json.loads(row) for s, row in snap.bucket_rows(bucket).items()})
                if bucket not in changed_buckets:
                    assert {p:f for p,f in snap.files.items() if p.startswith(x.prefix(bucket))} == {
                        p:f for p,f in parent.files.items() if p.startswith(x.prefix(bucket))}
            assert actual == expected
            assert json.loads(snap.point(updates[0])) == expected[updates[0]]
            replay = x.publish(store(), delta, parent=revision)
            assert replay["puts"] == 0 and replay["revision"] == revision
        empty = root / "empty"; empty.mkdir()
        cleared = x.publish(store(), empty, parent=revision, deletes=list(expected))
        snap = x.Snapshot(store(), cleared["revision"])
        assert all(not snap.bucket_rows(b) for b in range(4))
        assert not any(p.startswith("data/") for p in snap.files)
        assert json.loads(witness.point("0")) == t.row("0","x"*1000)
        print("PASS 40 seeded transitions, large rows, replay, unchanged segments, deletion to empty, pinned history")
    finally:
        process.kill(); process.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        run(str(Path(sys.argv[1]).resolve()), Path(tmp))
