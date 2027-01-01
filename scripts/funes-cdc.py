#!/usr/bin/env python3
"""Automatically reconcile complete Funes ATIF snapshots with indexed Lorelake.

The upstream Funes CLI has no durable change-feed cursor. This is snapshot CDC:
re-export locally, compare canonical record hashes, and transmit only changes.
No raw-memory upload unless explicitly acknowledged; the destination is dedicated
to this single configured source. A failed or incomplete export is never applied.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

spec = importlib.util.spec_from_file_location("indexed", Path(__file__).with_name("funes-indexed.py"))
indexed = importlib.util.module_from_spec(spec)
spec.loader.exec_module(indexed)
export = indexed.export

def cycle(store, source, buckets, command, allow_empty=False, cache=None):
    # Capture destination head before the source snapshot. CAS refuses to apply
    # a stale export if another writer updates the destination meanwhile.
    if source and not re.fullmatch(r"(?:hf://datasets/)?[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", source):
        raise ValueError("published memory must be an explicit HF namespace/repository")
    source_id = export.sha(("published:" + source if source else "local:" + str(Path(os.environ.get("FUNES_HOME", Path.home() / ".funes")).resolve())).encode())
    head, _ = store.get("main", 64, missing=True)
    parent = head.decode("ascii") if head else None
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        snapshot = root / "snapshot"
        snapshot.mkdir()
        args = [command, "export", str(snapshot)]
        if source:
            args += ["--memory", source]
        result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                timeout=1800, check=True)
        # A successful CLI exit is not enough: the exporter counts writes and
        # also explicitly counts intentionally skipped sessions. Never infer
        # deletions from a partial export or an unrecognized CLI contract.
        paths = list(snapshot.glob("*.json"))
        match = re.search(r"(?m)^exported (\d+) session\(s\) to ", result.stdout)
        if match is None:
            raise ValueError("unrecognized Funes export completion summary")
        count = int(match.group(1))
        if re.search(r", skipped [1-9]\d* \(", result.stdout):
            raise ValueError("Funes skipped sessions; refusing ambiguous deletion")
        if count != len(paths):
            raise ValueError("Funes export count mismatch")
        if not paths and not allow_empty:
            raise ValueError("empty Funes snapshot refused (use --allow-empty to apply deletions)")
        delta = root / "delta"
        delta.mkdir()
        seen = {}
        prior = {}
        cached = cache is not None and cache.get("revision") == parent and cache.get("source") == source_id and cache.get("buckets") == buckets
        snap = indexed.Snapshot(store, parent) if parent and not cached else None
        if cached:
            prior = {key: (indexed.bucket_for(session, buckets), digest)
                     for key, (session, digest) in cache["rows"].items()}
        if snap:
            if snap.source != source_id:
                raise ValueError("destination is not bound to this Funes source; use a dedicated dataset")
            if buckets != snap.buckets:
                raise ValueError("destination bucket layout differs")
            for b in range(snap.buckets):
                for key, entry in snap.index(b).items():
                    if key in prior or not indexed.HEX.fullmatch(key) or len(entry) != 4:
                        raise ValueError("invalid destination index")
                    prior[key] = (b, entry[3])
        changed = 0
        if paths:
            for session, row in export.rows(snapshot):
                key = export.sha(session.encode())
                if key in seen:
                    raise ValueError("session digest collision")
                digest = export.sha(row)
                seen[key] = (session, digest)
                if key not in prior or prior[key][1] != digest:
                    (delta / (key + ".json")).write_bytes(row)
                    changed += 1
        missing = set(prior) - set(seen)
        deletes = []
        if cached:
            deletes = [cache["rows"][key][0] for key in missing]
        elif snap:
            for bucket in sorted({prior[key][0] for key in missing}):
                for session in snap.bucket_rows(bucket):
                    key = export.sha(session.encode())
                    if key in missing:
                        deletes.append(session)
            if len(deletes) != len(missing):
                raise ValueError("destination index/data mismatch on deletion")
        if parent and not changed and not deletes:
            if cache is not None:
                cache.update(revision=parent, source=source_id, buckets=buckets, rows=seen)
            # No publication, not even an unchanged manifest or alias write.
            return {"revision": parent, "source_sessions": len(seen), "upserts": 0,
                    "deletes": 0, "puts": store.puts, "gets": store.gets,
                    "upload_attempt_bytes": store.uploaded_bytes}
        receipt = indexed.publish(store, delta, buckets=buckets, parent=parent,
                                  deletes=deletes, expected_head=parent, source=source_id)
        if cache is not None:
            cache.update(revision=receipt["revision"], source=source_id, buckets=buckets, rows=seen)
        return {**receipt, "source_sessions": len(seen), "upserts": changed, "deletes": len(deletes)}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--funes", default="funes")
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--memory", help="explicit published/redacted Funes memory")
    source.add_argument("--approved-local-unredacted", action="store_true")
    parser.add_argument("--approved-export", required=True, action="store_true")
    parser.add_argument("--buckets", type=int, default=16)
    parser.add_argument("--allow-empty", action="store_true")
    parser.add_argument("--interval", type=float, default=0, help="poll seconds; zero runs once")
    args = parser.parse_args()
    if args.interval < 0 or not 1 <= args.buckets <= 256:
        parser.error("invalid polling interval or bucket count")
    cache = {}
    while True:
        store = export.Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
        print(json.dumps(cycle(store, args.memory, args.buckets, args.funes, args.allow_empty, cache)), flush=True)
        if not args.interval:
            break
        time.sleep(args.interval)

if __name__ == "__main__":
    main()
