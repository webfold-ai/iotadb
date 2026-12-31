#!/usr/bin/env python3
"""Indexed Funes snapshots and parent-fenced explicit session deltas over Lorelake."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import urllib.request

spec = importlib.util.spec_from_file_location("exporter", Path(__file__).with_name("funes-export.py"))
export = importlib.util.module_from_spec(spec)
spec.loader.exec_module(export)
LIMIT = export.LIMIT
MAX_BUCKET_BYTES = 64 * 1024 * 1024
LAYOUT = "_iotadb/funes-layout.json"
LANCE_CURSOR = "_iotadb/funes-lance-cursor.json"
HEX = re.compile(r"[0-9a-f]{64}")


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False,
                      allow_nan=False).encode()


def bucket_for(session, buckets):
    return int(export.sha(session.encode())[:8], 16) % buckets


def index_path(bucket):
    return f"_iotadb/b{bucket:03d}.json"


def prefix(bucket):
    return f"data/b{bucket:03d}-"


def pack(bucket, rows):
    """Rows are sorted by session identity, not input filename or arrival order."""
    index = {}
    shard = bytearray()
    n = 0
    for session, row in sorted(rows.items()):
        if len(row) > LIMIT:
            raise ValueError("row limit")
        if len(shard) + len(row) > LIMIT:
            yield f"{prefix(bucket)}{n:05d}.jsonl", bytes(shard)
            n += 1
            shard.clear()
        path = f"{prefix(bucket)}{n:05d}.jsonl"
        key = export.sha(session.encode())
        if key in index:
            raise ValueError("session digest collision")
        index[key] = [path, len(shard), len(row), export.sha(row)]
        shard.extend(row)
    if shard:
        yield f"{prefix(bucket)}{n:05d}.jsonl", bytes(shard)
        yield index_path(bucket), encode(index)


def manifest(store, revision):
    if not HEX.fullmatch(revision):
        raise ValueError("exact revision required")
    data, _ = store.get("revisions/" + revision)
    if export.sha(data) != revision:
        raise ValueError("manifest digest mismatch")
    obj = json.loads(data)
    files = obj["files"]
    if obj["version"] != 1 or len(files) > export.MAX_FILES:
        raise ValueError("invalid manifest")
    by_path = {}
    for f in files:
        path, sha, size = f["path"], f["sha256"], f["size"]
        if (not isinstance(path, str) or path in by_path or not HEX.fullmatch(sha)
                or type(size) is not int or not 0 <= size <= LIMIT):
            raise ValueError("invalid manifest file")
        by_path[path] = f
    return by_path


def checked_file(store, f):
    data, _ = store.get("objects/" + f["sha256"])
    if len(data) != f["size"] or export.sha(data) != f["sha256"]:
        raise ValueError("object digest mismatch")
    return data


class Snapshot:
    def __init__(self, store, revision):
        self.store = store
        self.revision = revision
        self.files = manifest(store, revision)
        layout = json.loads(checked_file(store, self.files[LAYOUT]))
        if layout.get("version") != 1 or type(layout.get("buckets")) is not int or not 1 <= layout["buckets"] <= 256:
            raise ValueError("invalid indexed layout")
        self.buckets = layout["buckets"]
        self.source = layout.get("source")
        self.indexes = {}

    def index(self, bucket):
        if bucket not in self.indexes:
            f = self.files.get(index_path(bucket))
            self.indexes[bucket] = json.loads(checked_file(self.store, f)) if f else {}
        return self.indexes[bucket]

    def point(self, session):
        bucket = bucket_for(session, self.buckets)
        entry = self.index(bucket).get(export.sha(session.encode()))
        if entry is None:
            raise KeyError("session not indexed")
        path, offset, length, digest = entry
        f = self.files[path]
        if (not path.startswith(prefix(bucket)) or type(offset) is not int
                or type(length) is not int or not 0 <= offset < offset + length <= f["size"]
                or not HEX.fullmatch(digest)):
            raise ValueError("invalid index entry")
        headers = dict(self.store.headers, Range=f"bytes={offset}-{offset + length - 1}")
        headers["x-iotadb-range-sha256"] = digest
        req = urllib.request.Request(self.store.base + "/objects/" + f["sha256"], headers=headers)
        self.store.gets += 1
        with self.store.opener.open(req, timeout=60) as response:
            if response.status != 206 or response.headers.get("Content-Range") != f"bytes {offset}-{offset + length - 1}/{f['size']}":
                raise ValueError("invalid range response")
            row = response.read(length + 1)
        self.store.downloaded_bytes += len(row)
        if len(row) != length or export.sha(row) != digest or json.loads(row)["session_id"] != session:
            raise ValueError("record digest or identity mismatch")
        return row

    def bucket_rows(self, bucket):
        rows = {}
        total = 0
        # Verify each touched shard in full once. Never read unchanged buckets.
        for path, f in self.files.items():
            if not path.startswith(prefix(bucket)) or not path.endswith(".jsonl"):
                continue
            total += f["size"]
            if total > MAX_BUCKET_BYTES:
                raise ValueError("bucket exceeds memory bound; use more buckets")
            for row in checked_file(self.store, f).splitlines(keepends=True):
                session = json.loads(row)["session_id"]
                if session in rows or bucket_for(session, self.buckets) != bucket:
                    raise ValueError("invalid bucket data")
                rows[session] = row
        # Require the parent's index to agree with its data, including deletions.
        regenerated = next((data for path, data in pack(bucket, rows) if path == index_path(bucket)), b"{}")
        old_index = self.index(bucket)
        if json.loads(regenerated) != old_index:
            raise ValueError("parent index mismatch")
        return rows


_UNFENCED = object()

def publish(store, directory, buckets=None, parent=None, deletes=(), expected_head=_UNFENCED, source=None, checkpoint=None, pinned=None):
    raw, etag = store.get("main", 64, missing=True)
    previous = raw.decode("ascii") if raw is not None else None
    if previous is not None and (not HEX.fullmatch(previous) or not etag):
        raise ValueError("invalid current head")
    if expected_head is not _UNFENCED and previous != expected_head:
        raise ValueError("stale source snapshot parent")
    if parent is not None:
        if parent != previous:
            raise ValueError("stale delta parent")
        snap = pinned if pinned is not None else Snapshot(store, parent)
        if snap.revision != parent or snap.store is not store:
            raise ValueError("pinned snapshot does not match publication")
        if source is not None and snap.source != source:
            raise ValueError("destination is bound to a different source")
        if buckets is not None and buckets != snap.buckets:
            raise ValueError("cannot change bucket layout on delta")
        buckets = snap.buckets
        remaining = dict(snap.files)
    else:
        if deletes:
            raise ValueError("deletions require an explicit parent")
        if buckets is None or not 1 <= buckets <= 256:
            raise ValueError("initial snapshot requires 1-256 buckets")
        snap = None
        remaining = {}
    prior = snap.files if snap else (manifest(store, previous) if previous else {})
    if LANCE_CURSOR in prior and checkpoint is None:
        raise ValueError("Lance cursor must be published atomically with its data")
    known = {f["sha256"]: f["size"] for f in prior.values()}
    if not directory.is_dir():
        raise ValueError("input directory missing")
    deletion_buckets = {}
    for session in deletes:
        if not isinstance(session, str) or not session:
            raise ValueError("invalid deletion")
        deletion_buckets.setdefault(bucket_for(session, buckets), set()).add(session)

    def stage(path, data):
        if len(data) > LIMIT:
            raise ValueError("index/shard exceeds limit; use more buckets")
        digest = export.sha(data)
        if known.get(digest) == len(data):
            store.reused += 1
        else:
            store.put("objects/" + digest, data)
        remaining[path] = {"path": path, "sha256": digest, "size": len(data)}

    # Disk spool bounds row memory by one bucket. The index itself remains
    # capped at the ordinary 4 MB object limit. No persistent second store.
    with tempfile.TemporaryDirectory() as tmp:
        spool = Path(tmp)
        touched = set(deletion_buckets)
        sizes = {}
        if any(directory.glob("*.json")):
            for session, row in export.rows(directory):
                bucket = bucket_for(session, buckets)
                touched.add(bucket)
                sizes[bucket] = sizes.get(bucket, 0) + len(row)
                if sizes[bucket] > MAX_BUCKET_BYTES:
                    raise ValueError("bucket exceeds memory bound; use more buckets")
                with (spool / str(bucket)).open("ab") as handle:
                    handle.write(row)
        if snap is None:
            if not touched and checkpoint is None:
                raise ValueError("empty initial snapshot")
            stage(LAYOUT, encode({"version": 1, "buckets": buckets, **({"source": source} if source else {})}))
        for bucket in sorted(touched):
            rows = snap.bucket_rows(bucket) if snap else {}
            deleted = deletion_buckets.get(bucket, set())
            for session in deleted:
                rows.pop(session, None)
            path = spool / str(bucket)
            if path.exists():
                with path.open("rb") as handle:
                    for row in handle:
                        session = json.loads(row)["session_id"]
                        if session in deleted:
                            raise ValueError("session in both upserts and deletions")
                        rows[session] = row
            if sum(map(len, rows.values())) > MAX_BUCKET_BYTES:
                raise ValueError("bucket exceeds memory bound; use more buckets")
            for path in list(remaining):
                if path == index_path(bucket) or path.startswith(prefix(bucket)):
                    del remaining[path]
            for path, data in pack(bucket, rows):
                stage(path, data)
    if checkpoint is not None:
        stage(LANCE_CURSOR, encode(checkpoint))
    if len(remaining) > export.MAX_FILES:
        raise ValueError("manifest file limit")
    data = encode({"version": 1, "files": [remaining[p] for p in sorted(remaining)]})
    if len(data) > LIMIT:
        raise ValueError("manifest limit")
    revision = export.sha(data)
    if revision != previous:
        store.put("revisions/" + revision, data)
        condition = {"If-Match": etag} if etag else {"If-None-Match": "*"}
        store.put("main", revision.encode(), immutable=False, condition=condition)
    return {"revision": revision, "puts": store.puts, "gets": store.gets,
            "upload_attempt_bytes": store.uploaded_bytes, "reused": store.reused,
            "touched_buckets": len(touched), "files": len(remaining)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    commands = parser.add_subparsers(dest="command", required=True)
    write = commands.add_parser("publish")
    write.add_argument("directory", type=Path)
    write.add_argument("--buckets", type=int)
    write.add_argument("--parent")
    write.add_argument("--delete-session", action="append", default=[])
    write.add_argument("--approved-export", action="store_true", required=True)
    read = commands.add_parser("point")
    read.add_argument("revision")
    read.add_argument("session")
    args = parser.parse_args()
    store = export.Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
    if args.command == "point":
        sys.stdout.buffer.write(Snapshot(store, args.revision).point(args.session))
    else:
        print(json.dumps(publish(store, args.directory, args.buckets, args.parent, args.delete_session)))


if __name__ == "__main__":
    main()
