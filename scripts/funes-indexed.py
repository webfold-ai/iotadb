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
DEFAULT_SEGMENT_BYTES = 64 * 1024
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


def segment_parts(rows, target):
    part = {}
    size = 0
    for session, row in sorted(rows.items()):
        if len(row) > LIMIT:
            raise ValueError("row limit")
        if part and size + len(row) > target:
            yield part
            part, size = {}, 0
        part[session] = row
        size += len(row)
    if part:
        yield part


def segment_data(path, rows):
    data = bytearray()
    entries = {}
    for session, row in sorted(rows.items()):
        key = export.sha(session.encode())
        if key in entries:
            raise ValueError("session digest collision")
        entries[key] = [path, len(data), len(row), export.sha(row)]
        data.extend(row)
    return bytes(data), entries


def segment_number(bucket, path):
    match = re.fullmatch(re.escape(prefix(bucket)) + r"([0-9]{5})\.jsonl", path)
    if not match:
        raise ValueError("invalid segment path")
    return int(match.group(1))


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
        if layout.get("version") not in (1, 2) or type(layout.get("buckets")) is not int or not 1 <= layout["buckets"] <= 256:
            raise ValueError("invalid indexed layout")
        self.segment_bytes = layout.get("segment_bytes", 0)
        if (type(self.segment_bytes) is not int or
                (layout["version"] == 1 and self.segment_bytes != 0) or
                (layout["version"] == 2 and not 4096 <= self.segment_bytes <= LIMIT)):
            raise ValueError("invalid segment layout")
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

    def segment_entries(self, bucket):
        """Validate the complete index structure without loading payload objects."""
        segments = {p: [] for p in self.files if p.startswith(prefix(bucket)) and p.endswith(".jsonl")}
        for path in segments:
            segment_number(bucket, path)
        for key, entry in self.index(bucket).items():
            if not HEX.fullmatch(key) or not isinstance(entry, list) or len(entry) != 4:
                raise ValueError("invalid segment index")
            path, offset, length, digest = entry
            if (path not in segments or type(offset) is not int or type(length) is not int
                    or offset < 0 or length <= 0 or not HEX.fullmatch(digest)):
                raise ValueError("invalid segment entry")
            segments[path].append((offset, length, key))
        for path, entries in segments.items():
            end = 0
            for offset, length, _ in sorted(entries):
                if offset != end:
                    raise ValueError("segment index has gap or overlap")
                end += length
            if not end or end != self.files[path]["size"]:
                raise ValueError("segment index does not cover data")
        if sum(self.files[p]["size"] for p in segments) > MAX_BUCKET_BYTES:
            raise ValueError("bucket exceeds memory bound; use more buckets")
        return segments

    def segment_rows(self, bucket, path, entries):
        raw = checked_file(self.store, self.files[path])
        rows = {}
        for offset, length, key in entries:
            row = raw[offset:offset + length]
            session = json.loads(row)["session_id"]
            if (not row.endswith(b"\n") or session in rows or bucket_for(session, self.buckets) != bucket
                    or export.sha(session.encode()) != key
                    or export.sha(row) != self.index(bucket)[key][3]):
                raise ValueError("segment row or index mismatch")
            rows[session] = row
        return rows

    def bucket_rows(self, bucket):
        rows = {}
        if self.segment_bytes:
            for path, entries in self.segment_entries(bucket).items():
                part = self.segment_rows(bucket, path, entries)
                if rows.keys() & part.keys():
                    raise ValueError("duplicate segment session")
                rows.update(part)
            return rows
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


def publish_segments(bucket, rows, deleted, snap, remaining, stage, target):
    """Copy-on-write immutable JSONL segments. No tombstones in the Hub view."""
    prior_index = dict(snap.index(bucket)) if snap else {}
    segments = snap.segment_entries(bucket) if snap else {}
    next_id = max((segment_number(bucket, p) for p in segments), default=-1) + 1
    affected = {}
    new_rows = {}
    for session in deleted | rows.keys():
        key = export.sha(session.encode())
        old = prior_index.get(key)
        if old:
            affected.setdefault(old[0], set()).add(session)
        elif session in rows:
            new_rows[session] = rows[session]
    # An append can reuse one small tail, but never scans a full bucket.
    if new_rows:
        size = sum(map(len, new_rows.values()))
        tails = [p for p in segments if p not in affected and
                 snap.files[p]["size"] + size <= target]
        if tails:
            tail = min(tails, key=lambda p: (snap.files[p]["size"], p))
            affected[tail] = set()
        else:
            tail = None
    else:
        tail = None

    def allocate():
        nonlocal next_id
        if next_id > 99999:
            raise ValueError("segment ID limit; repack bucket")
        path = f"{prefix(bucket)}{next_id:05d}.jsonl"
        next_id += 1
        return path

    def emit(part, path):
        data, entries = segment_data(path, part)
        if entries.keys() & prior_index.keys():
            raise ValueError("duplicate indexed session")
        stage(path, data)
        prior_index.update(entries)

    for path, sessions in sorted(affected.items()):
        part = snap.segment_rows(bucket, path, segments[path])
        for _, _, key in segments[path]:
            prior_index.pop(key)
        remaining.pop(path)
        for session in sessions:
            if session not in part:
                raise ValueError("index session mismatch")
            part.pop(session)
            if session in rows:
                part[session] = rows[session]
        if path == tail:
            part.update(new_rows)
            new_rows = {}
        for i, piece in enumerate(segment_parts(part, target)):
            emit(piece, path if i == 0 else allocate())
    for part in segment_parts(new_rows, target):
        emit(part, allocate())
    # All current files are indexed and contain only current rows.
    if sum(entry[2] for entry in prior_index.values()) > MAX_BUCKET_BYTES:
        raise ValueError("bucket exceeds memory bound; use more buckets")
    remaining.pop(index_path(bucket), None)
    if prior_index:
        stage(index_path(bucket), encode(prior_index))


def repack_segments(bucket, rows, remaining, stage, target):
    index = {}
    for n, part in enumerate(segment_parts(rows, target)):
        path = f"{prefix(bucket)}{n:05d}.jsonl"
        data, entries = segment_data(path, part)
        stage(path, data)
        index.update(entries)
    if index:
        stage(index_path(bucket), encode(index))

_UNFENCED = object()

def publish(store, directory, buckets=None, parent=None, deletes=(), expected_head=_UNFENCED, source=None, checkpoint=None, pinned=None, segment_bytes=None):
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
    if segment_bytes is None:
        segment_bytes = snap.segment_bytes if snap else 0
    if type(segment_bytes) is not int or (segment_bytes != 0 and not 4096 <= segment_bytes <= LIMIT):
        raise ValueError("segment target must be 0 or 4096..4000000")
    migrate = snap is not None and segment_bytes != snap.segment_bytes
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
        if migrate:
            touched.update(range(buckets))
        if snap is None or migrate:
            if snap is None and not touched and checkpoint is None:
                raise ValueError("empty initial snapshot")
            layout_source = snap.source if snap else source
            stage(LAYOUT, encode({"version": 2 if segment_bytes else 1, "buckets": buckets,
                                  **({"segment_bytes": segment_bytes} if segment_bytes else {}),
                                  **({"source": layout_source} if layout_source else {})}))
        for bucket in sorted(touched):
            deleted = deletion_buckets.get(bucket, set())
            changes = {}
            path = spool / str(bucket)
            if path.exists():
                with path.open("rb") as handle:
                    for row in handle:
                        session = json.loads(row)["session_id"]
                        if session in deleted:
                            raise ValueError("session in both upserts and deletions")
                        changes[session] = row
            if segment_bytes and snap and not migrate:
                publish_segments(bucket, changes, deleted, snap, remaining, stage, segment_bytes)
                continue
            rows = snap.bucket_rows(bucket) if snap else {}
            for session in deleted:
                rows.pop(session, None)
            rows.update(changes)
            if sum(map(len, rows.values())) > MAX_BUCKET_BYTES:
                raise ValueError("bucket exceeds memory bound; use more buckets")
            for path in list(remaining):
                if path == index_path(bucket) or path.startswith(prefix(bucket)):
                    del remaining[path]
            if segment_bytes:
                repack_segments(bucket, rows, remaining, stage, segment_bytes)
            else:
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
    write.add_argument("--segment-bytes", type=int, help="0 = legacy; explicitly repack existing layout")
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
        print(json.dumps(publish(store, args.directory, args.buckets, args.parent, args.delete_session, segment_bytes=args.segment_bytes)))


if __name__ == "__main__":
    main()
