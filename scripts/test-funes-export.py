#!/usr/bin/env python3
"""Real server restart test for the Funes exporter and dataset read face (synthetic only)."""
import importlib.util
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

spec = importlib.util.spec_from_file_location("exporter", Path(__file__).with_name("funes-export.py"))
exporter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(exporter)


def ports():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def start(binary, root, durable):
    listeners = [ports() for _ in range(3)]
    env = dict(os.environ, IOTADB_BIND="127.0.0.1", IOTADB_EPHEMERAL="1",
               IOTADB_ALLOW_UNAUTHENTICATED="i-understand-every-face-is-open",
               IOTADB_ENABLE_S3="1")
    for key in ("IOTADB_DATA_DIR", "IOTADB_LAKE_DIR"):
        env.pop(key, None)
    if durable:
        env["IOTADB_LAKE_DIR"] = str(root / "lake")
    process = subprocess.Popen([binary, *map(str, listeners)], env=env,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    origin = f"http://127.0.0.1:{listeners[0]}"
    try:
        for _ in range(200):
            if process.poll() is not None:
                raise RuntimeError("server exited")
            try:
                with urllib.request.urlopen(origin + "/readyz", timeout=1):
                    return process, origin
            except OSError:
                time.sleep(.05)
        raise RuntimeError("server not ready")
    except BaseException:
        process.kill()
        process.wait()
        raise


def get(origin, path, method="GET"):
    with urllib.request.urlopen(urllib.request.Request(origin + path, method=method)) as res:
        return res.read(), res.headers


def run(binary, root, durable):
    source = root / "input"
    source.mkdir()
    for i in range(100):
        (source / f"{i:03}.json").write_text(json.dumps({
            "schema_version": "ATIF-v1.7", "session_id": str(i),
            "agent": {"name": "synthetic", "version": "1"},
            "steps": [{"step_id": 1, "source": "user", "message": "synthetic"}]}))
    a, origin = start(binary, root, durable)
    try:
        t = time.perf_counter()
        receipt = exporter.publish(exporter.Store(origin, None, "demo/memory"), source, True)
        elapsed = time.perf_counter() - t
        again = exporter.publish(exporter.Store(origin, None, "demo/memory"), source, False)
        assert again["revision"] == receipt["revision"] and again["reused"] == 2
        if durable:
            meta, _ = get(origin, "/api/datasets/demo/memory")
            assert json.loads(meta)["sha"] == receipt["revision"]
            path = "/datasets/demo/memory/resolve/main/data/train-00000.jsonl"
            body, headers = get(origin, path)
            assert len(body.splitlines()) == 100
            assert headers["ETag"].strip('"') == exporter.sha(body)
            empty, headers = get(origin, path, "HEAD")
            assert empty == b"" and int(headers["Content-Length"]) == len(body)
            assert headers["X-Repo-Commit"] == receipt["revision"]
        else:
            path = "/s3/hf/demo/memory/main"
            assert get(origin, path)[0].decode() == receipt["revision"]
    finally:
        a.kill()
        a.wait()
    b, origin = start(binary, root, durable)
    try:
        if durable:
            after, _ = get(origin, path.replace("/main/", "/" + receipt["revision"] + "/"))
            assert after == body
        else:
            try:
                get(origin, path)
            except urllib.error.HTTPError as exc:
                assert exc.code == 404
            else:
                raise AssertionError("RAM-only control unexpectedly survived")
    finally:
        b.kill()
        b.wait()
    return {"durable": durable, "sessions": 100, "publish_ms": round(elapsed * 1000, 2),
            **receipt}


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    for durable in (True, False):
        with tempfile.TemporaryDirectory() as temp:
            print(json.dumps(run(binary, Path(temp), durable)), flush=True)
