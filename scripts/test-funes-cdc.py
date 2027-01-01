#!/usr/bin/env python3
"""Real native lake, disposable Funes CLI contract fixture, restart and failure tests."""
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile

def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod

cdc = load("cdc", "funes-cdc.py")
test = load("fixture", "test-funes-export.py")

with tempfile.TemporaryDirectory() as temp:
    root = Path(temp)
    source = root / "source"; source.mkdir()
    fake = root / "funes"
    fake.write_text("""#!/usr/bin/env python3
import os, pathlib, shutil, sys
assert sys.argv[1] == 'export' and sys.argv[3:] == ['--memory','example/redacted']
src = pathlib.Path(os.environ['CDC_FIXTURE'])
dst = pathlib.Path(sys.argv[2])
for p in src.glob('*.json'): shutil.copyfile(p, dst / p.name)
if (src / 'fail').exists(): sys.exit(3)
if (src / 'skip').exists(): print(f'exported {len(list(dst.glob("*.json")))} session(s) to {dst}, skipped 1 (unsupported role)')
else: print(f'exported {len(list(dst.glob("*.json")))} session(s) to {dst}')
""")
    fake.chmod(0o755)
    os.environ["CDC_FIXTURE"] = str(source)
    def write(i, text):
        (source / f"{i}.json").write_text(json.dumps({"schema_version": "ATIF-v1.7", "session_id": str(i),
             "agent": {"name": "fixture"}, "steps": [{"message": text}]}))
    for i in range(128): write(i, "initial")
    binary = str(Path(sys.argv[1]).resolve())
    child, origin = test.start(binary, root, True)
    cache = {}
    def run():
        return cdc.cycle(cdc.export.Store(origin, None, "demo/cdc"), "example/redacted", 16, str(fake), cache=cache)
    try:
        first = run(); print(json.dumps(first))
        idle = run(); assert idle["puts"] == 0 and idle["gets"] == 1 and idle["revision"] == first["revision"]; print(json.dumps(idle))
        write(7, "edited"); (source/"9.json").unlink(); write(128, "new")
        delta = run(); assert delta["upserts"] == 2 and delta["deletes"] == 1; print(json.dumps(delta))
        snap = cdc.indexed.Snapshot(cdc.export.Store(origin,None,"demo/cdc"),delta["revision"])
        assert json.loads(snap.point("7"))["steps"][0]["message"] == "edited"
        try: snap.point("9"); raise AssertionError("deleted row")
        except KeyError: pass
        for marker in ("fail","skip"):
            (source/marker).touch()
            try: run(); raise AssertionError("bad source accepted")
            except (ValueError, cdc.subprocess.CalledProcessError): pass
            (source/marker).unlink()
        assert run()["revision"] == delta["revision"]
    finally: child.kill(); child.wait()
    cache.clear()
    child, origin = test.start(binary, root, True)
    try:
        assert run()["puts"] == 0
        old = cdc.indexed.Snapshot(cdc.export.Store(origin,None,"demo/cdc"),first["revision"])
        assert json.loads(old.point("9"))["session_id"] == "9"
    finally: child.kill(); child.wait()
    print("PASS automatic add/update/delete, zero-write replay, fail/skip closed, SIGKILL and pinned history")
