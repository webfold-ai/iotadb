#!/usr/bin/env python3
"""Actual Funes executable + Lance 15 + native durable Lorelake, synthetic memory."""
from datetime import timedelta
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import lance
import pyarrow as pa


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


cdc = load("funes-lance-cdc")
server = load("test-funes-export")
indexed = cdc.indexed
export = cdc.export
resources = load("native-bench-resources")

SCHEMA = pa.schema([
    (name, pa.int64() if name in {"seq", "block_idx", "split_idx"} else
     pa.list_(pa.float32(), 384) if name == "vector" else
     pa.bool_() if name == "is_error" else pa.string())
    for name in ("id text session_id workdir turn_uuid parent_uuid seq ts role block_type tool_name "
                 "source_path block_idx split_idx vector harness repo tool_use_id model is_error cwd").split()
], metadata={b"embedding_model": b"BAAI/bge-small-en-v1.5"})


def table(rows):
    records = []
    for session, seq, message in rows:
        records.append(dict(id=f"{session}-{seq}", text=message, session_id=session, workdir="/fixture",
                            turn_uuid=f"{session}-turn-{seq}", parent_uuid=None, seq=seq,
                            ts=f"2026-01-01T00:00:{seq:02d}Z", role="user" if seq % 2 == 0 else "assistant",
                            block_type="text", tool_name=None, source_path="/fixture/session.jsonl",
                            block_idx=0, split_idx=0, vector=None, harness="codex", repo=None,
                            tool_use_id=None, model="fixture-model", is_error=False, cwd="/fixture"))
    return pa.Table.from_pylist(records, schema=SCHEMA)


def oracle(funes, home, directory):
    directory.mkdir()
    env = dict(os.environ, HOME=str(home), FUNES_HOME=str(home), HF_HUB_OFFLINE="1",
               FUNES_NO_TELEMETRY="1", DO_NOT_TRACK="1")
    started = time.monotonic()
    result = subprocess.run([funes, "export", str(directory), "--memory", "local"],
                            env=env, check=True, capture_output=True, text=True)
    print("oracle:", result.stdout.strip(), file=sys.stderr)
    print(json.dumps({"case": "full_funes_export_control", "label": directory.name,
                      "elapsed_ms": round((time.monotonic() - started) * 1000, 2),
                      "sessions": len(list(directory.glob("*.json")))}), flush=True)
    return dict(export.rows(directory))


def run(binary, funes, root, count, segment_bytes=None):
    home = root / "funes"
    memory = home / "memory"
    memory.mkdir(parents=True)
    path = str(memory / "chunks.lance")
    rows = [(f"s{i:05d}", seq, f"fixture {i} message {seq} " + "x" * 512)
            for i in range(count) for seq in range(2)]
    # Split one session across two physical fragments.
    rows.append(("s00007", 2, "later message in a separate fragment"))
    lance.write_dataset(table(rows), path, max_rows_per_file=64, max_rows_per_group=64)
    process, origin = server.start(binary, root, True)
    cache = {}
    dataset = "demo/funes-lance"

    def store():
        return export.Store(origin, None, dataset)

    def publish(label, cached=True):
        def execute():
            return cdc.cycle(store(), memory, funes, 16, cache if cached else None,
                             segment_bytes=segment_bytes)
        result = resources.measure(process.pid, execute) if os.getenv("FUNES_BENCH_METRICS") else execute()
        print(json.dumps({"case": label, **result}), flush=True)
        return result

    def check(result, label):
        expected = oracle(funes, home, root / ("oracle-" + label))
        snap = indexed.Snapshot(store(), result["revision"])
        actual = {}
        for bucket in range(snap.buckets):
            actual.update(snap.bucket_rows(bucket))
        assert actual == expected, (label, sorted(set(actual) ^ set(expected)),
                                    [s for s in expected if s in actual and expected[s] != actual[s]][:4])
        assert snap.point("s00007") == expected["s00007"]
        meta, _ = server.get(origin, "/api/datasets/" + dataset)
        assert json.loads(meta)["sha"] == result["revision"]
        data_file = next(p for p in snap.files if p.startswith("data/"))
        body, _ = server.get(origin, "/datasets/" + dataset + "/resolve/" + result["revision"] + "/" + data_file)
        assert export.sha(body) == snap.files[data_file]["sha256"]
        return snap

    try:
        initial = publish("bootstrap")
        assert initial["upserts"] == count
        check(initial, "bootstrap")
        noop = publish("warm_noop")
        assert noop["revision"] == initial["revision"] and noop["puts"] == 0 and noop["gets"] == 1
        assert noop["source_payload_rows"] == noop["source_id_rows"] == 0
        lance.write_dataset(table([("new", 0, "new session"), ("new", 1, "new answer")]), path, mode="append")
        append = publish("append_new")
        assert append["upserts"] == 1 and append["source_payload_rows"] == 2
        check(append, "append")
        lance.write_dataset(table([("s00007", 3, "new cross-fragment answer")]), path, mode="append")
        cross = publish("append_existing")
        assert cross["upserts"] == 1 and cross["source_payload_rows"] == 4
        check(cross, "cross")
        ds = lance.dataset(path)
        ds.update({"text": "'edited existing answer'"}, where="session_id = 's00007' AND seq = 1")
        ds = lance.dataset(path)
        ds.delete("session_id = 's00009'")
        updated = publish("edit_and_delete")
        assert updated["upserts"] == 1 and updated["deletes"] == 1
        updated_snap = check(updated, "edited")
        if os.getenv("FUNES_STOCK_HUB"):
            from huggingface_hub import HfApi, snapshot_download, set_client_factory
            import httpx
            set_client_factory(lambda: httpx.Client(trust_env=False, timeout=60))
            api = HfApi(endpoint=origin, token=False)
            info = api.dataset_info(dataset, revision="main")
            assert info.sha == updated["revision"]
            download = Path(snapshot_download(dataset, repo_type="dataset", revision=info.sha,
                            endpoint=origin, token=False, cache_dir=root / "hf-cache",
                            allow_patterns="data/*.jsonl"))
            hf_rows = {}
            for file in (download / "data").glob("*.jsonl"):
                for row in file.read_bytes().splitlines(keepends=True):
                    session = json.loads(row)["session_id"]
                    assert session not in hf_rows
                    hf_rows[session] = row
            expected = {s:r for b in range(updated_snap.buckets) for s,r in updated_snap.bucket_rows(b).items()}
            assert hf_rows == expected
            print(json.dumps({"case": "stock_hub_snapshot", "sessions": len(hf_rows),
                              "files": len(list((download / "data").glob("*.jsonl")))}), flush=True)
        assert indexed.Snapshot(store(), initial["revision"]).point("s00009")
        # Manual publication cannot silently discard/stale the authoritative cursor.
        empty = root / "empty"; empty.mkdir()
        blocked = store()
        try:
            indexed.publish(blocked, empty, 16, parent=updated["revision"])
        except ValueError as exc:
            assert "cursor" in str(exc) and blocked.puts == 0
        else:
            raise AssertionError("manual writer bypassed checkpoint")
        # Stop native iotaDB without graceful shutdown; recover cursor from durable storage.
        process.kill(); process.wait()
        process, origin = server.start(binary, root, True)
        after = publish("cold_restart_noop", False)
        assert after["revision"] == updated["revision"] and after["puts"] == 0
        check(after, "restart")
        # A changed source after restart must continue from the same cursor.
        # Funes failing after the source changes cannot advance the checkpoint.
        lance.write_dataset(table([("after-restart", 0, "durable checkpoint")]), path, mode="append")
        bad = root / "bad-funes"
        bad.write_text("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'funes 1.16.0'; else exit 1; fi\n")
        bad.chmod(0o700)
        failed = store()
        try:
            cdc.cycle(failed, memory, str(bad), 16)
        except subprocess.CalledProcessError:
            assert failed.puts == 0 and store().get("main")[0].decode() == updated["revision"]
        else:
            raise AssertionError("failed export advanced checkpoint")
        # Funes vacuums old versions. The durable prior memberships must suffice.
        ds = lance.dataset(path)
        ds.cleanup_old_versions(older_than=timedelta(0), delete_unverified=True)
        assert len(ds.versions()) == 1
        last = publish("cold_restart_append", False)
        assert last["upserts"] == 1 and last["source_payload_rows"] == 1
        check(last, "last")
        # Compaction changes physical fragments, not logical content.
        lance.dataset(path).optimize.compact_files()
        compacted = publish("compaction", False)
        assert compacted["upserts"] == compacted["deletes"] == 0
        check(compacted, "compacted")
        if os.getenv("FUNES_TEST_MIGRATION"):
            old = indexed.Snapshot(store(), compacted["revision"])
            target = 4096 if old.segment_bytes != 4096 else 65536
            migrated = cdc.cycle(store(), memory, funes, 16, cache, segment_bytes=target)
            assert migrated["source_payload_rows"] == migrated["upserts"] == 0
            migrated_snap = check(migrated, "migrated")
            assert migrated_snap.segment_bytes == target and cdc.checked_cursor(migrated_snap) == cdc.checked_cursor(old)
            assert old.point("s00007") == migrated_snap.point("s00007")
            print(json.dumps({"case":"migration", "target":target, **migrated}), flush=True)
        # A stale parent cannot commit even a cursor-only revision.
        stale = store()
        try:
            indexed.publish(stale, empty, 16, parent=initial["revision"],
                            checkpoint=cdc.checked_cursor(indexed.Snapshot(store(), initial["revision"])))
        except ValueError as exc:
            assert "stale" in str(exc) and stale.puts == 0
        else:
            raise AssertionError("stale parent publication accepted")
    finally:
        if process.poll() is None:
            process.kill(); process.wait()
    # Same source and full publication on the RAM-only server must NOT survive.
    process, origin = server.start(binary, root, False)
    try:
        volatile = publish("ephemeral_control", False)
        assert store().get("main")[0].decode() == volatile["revision"]
    finally:
        process.kill(); process.wait()
    process, origin = server.start(binary, root, False)
    try:
        assert store().get("main", missing=True)[0] is None
    finally:
        process.kill(); process.wait()
    print(json.dumps({"case": "ephemeral_restart_control", "head_survived": False}), flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="funes-lance-e2e-") as tmp:
        run(str(Path(sys.argv[1]).resolve()), str(Path(sys.argv[2]).resolve()),
            Path(tmp), int(sys.argv[3]) if len(sys.argv) > 3 else 512,
            int(sys.argv[4]) if len(sys.argv) > 4 else None)
