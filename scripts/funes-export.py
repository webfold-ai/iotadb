#!/usr/bin/env python3
"""Publish an explicitly approved Funes ATIF export to a durable Lorelake dataset."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

LIMIT = 4_000_000
MAX_FILES = 10_000


def sha(data):
    return hashlib.sha256(data).hexdigest()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Store:
    def __init__(self, endpoint, token, dataset):
        u = urllib.parse.urlsplit(endpoint)
        if (u.scheme not in ("https", "http") or not u.hostname or u.username
                or u.password or u.query or u.fragment or u.path not in ("", "/")
                or (u.scheme == "http" and u.hostname not in ("127.0.0.1", "::1", "localhost"))):
            raise ValueError("endpoint must be an HTTPS origin or loopback HTTP")
        if not re.fullmatch(r"[A-Za-z0-9_.-]{1,96}/[A-Za-z0-9_.-]{1,96}", dataset) or any(
                p in (".", "..") for p in dataset.split("/")):
            raise ValueError("dataset must be namespace/name")
        self.base = endpoint.rstrip("/") + "/s3/hf/" + dataset
        self.headers = {"Authorization": "Bearer " + token} if token else {}
        self.opener = urllib.request.build_opener(NoRedirect())
        self.puts = self.gets = self.reused = self.uploaded_bytes = self.downloaded_bytes = 0

    def get(self, key, limit=LIMIT, missing=False):
        self.gets += 1
        req = urllib.request.Request(self.base + "/" + key, headers=self.headers)
        try:
            with self.opener.open(req, timeout=60) as response:
                data = response.read(limit + 1)
                self.downloaded_bytes += len(data)
                if len(data) > limit:
                    raise ValueError("object exceeds limit")
                return data, response.headers.get("ETag")
        except urllib.error.HTTPError as exc:
            if missing and exc.code == 404:
                exc.close()
                return None, None
            raise

    def put(self, key, data, immutable=True, condition=None):
        headers = dict(self.headers)
        if condition is not None:
            headers.update(condition)
        elif immutable:
            headers["If-None-Match"] = "*"
        self.puts += 1
        self.uploaded_bytes += len(data)
        req = urllib.request.Request(self.base + "/" + key, data, headers, method="PUT")
        try:
            with self.opener.open(req, timeout=60) as response:
                if response.status != 200:
                    raise ValueError("unexpected PUT status")
        except urllib.error.HTTPError as exc:
            if not immutable or condition is not None or exc.code != 412:
                raise
            exc.close()
            self.gets += 1
            with self.opener.open(urllib.request.Request(self.base + "/" + key,
                                                        headers=self.headers), timeout=60) as response:
                actual = response.read(len(data) + 1)
                self.downloaded_bytes += len(actual)
                if actual != data:
                    raise ValueError("immutable key contains different bytes")
            self.reused += 1


def rows(directory):
    """Validate and normalize ATIF trajectories, never silently discard a row."""
    paths = sorted(directory.glob("*.json"))
    if not paths:
        raise ValueError("no Funes trajectory JSON files")
    sessions = set()
    for path in paths:
        if path.is_symlink() or not path.is_file() or path.stat().st_size > LIMIT:
            raise ValueError("invalid or oversized trajectory file")
        with path.open("rb") as handle:
            body = json.loads(handle.read(LIMIT + 1))
        if (not isinstance(body, dict) or body.get("schema_version") != "ATIF-v1.7"
                or not isinstance(body.get("session_id"), str) or not body["session_id"]
                or not isinstance(body.get("agent"), dict)
                or not isinstance(body.get("steps"), list) or not body["steps"]):
            raise ValueError("not a Funes ATIF v1.7 trajectory")
        if body["session_id"] in sessions:
            raise ValueError("duplicate session ID")
        sessions.add(body["session_id"])
        row = (json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False,
                          allow_nan=False) + "\n").encode()
        if len(row) > LIMIT:
            raise ValueError("trajectory exceeds the 4 MB shard limit")
        yield body["session_id"], row


def shards(directory):
    shard = bytearray()
    for _, row in rows(directory):
        if len(shard) + len(row) > LIMIT:
            yield bytes(shard)
            shard.clear()
        shard.extend(row)
    if shard:
        yield bytes(shard)


def incremental_shards(directory, buckets):
    """Stable bucket assignment; changes only reshape affected buckets.
    Spool to disk to bound resident memory independently of dataset size.
    """
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for session, row in rows(directory):
            bucket = int(sha(session.encode())[:8], 16) % buckets
            with (root / str(bucket)).open("ab") as handle:
                handle.write(row)
        for bucket in range(buckets):
            path = root / str(bucket)
            if not path.exists():
                continue
            shard = bytearray()
            n = 0
            with path.open("rb") as handle:
                for row in handle:
                    if len(shard) + len(row) > LIMIT:
                        yield f"data/b{bucket:03d}-{n:05d}.jsonl", bytes(shard)
                        n += 1
                        shard.clear()
                    shard.extend(row)
            if shard:
                yield f"data/b{bucket:03d}-{n:05d}.jsonl", bytes(shard)


def publish_files(store, items, main, incremental=False):
    previous = None
    etag = None
    known = {}
    if incremental:
        raw, etag = store.get("main", 64, missing=True)
        if raw is not None:
            previous = raw.decode("ascii")
            if not re.fullmatch(r"[0-9a-f]{64}", previous) or not etag:
                raise ValueError("invalid current dataset head")
            manifest, _ = store.get("revisions/" + previous)
            if sha(manifest) != previous:
                raise ValueError("manifest checksum mismatch")
            old = json.loads(manifest)
            if old.get("version") != 1:
                raise ValueError("unsupported manifest")
            known = {f["sha256"]: f["size"] for f in old["files"]}
    files = []
    for path, data in items:
        if len(files) >= MAX_FILES or len(data) > LIMIT:
            raise ValueError("dataset limit")
        key = sha(data)
        if known.get(key) == len(data):
            store.reused += 1
        else:
            store.put("objects/" + key, data)
        files.append({"path": path, "sha256": key, "size": len(data)})
    manifest = json.dumps({"version": 1, "files": files}, sort_keys=True,
                          separators=(",", ":")).encode()
    if len(manifest) > LIMIT:
        raise ValueError("manifest exceeds limit")
    revision = sha(manifest)
    changed = revision != previous
    if changed:
        store.put("revisions/" + revision, manifest)
    if main and changed:
        condition = ({"If-Match": etag} if etag else {"If-None-Match": "*"}) if incremental else None
        store.put("main", revision.encode(), immutable=False, condition=condition)
    return {"revision": revision, "shards": len(files), "main_updated": main and changed,
            "puts": store.puts, "gets": store.gets, "reused": store.reused,
            "upload_attempt_bytes": store.uploaded_bytes}


def publish(store, directory, main, buckets=None):
    if buckets is None:
        items = ((f"data/train-{n:05d}.jsonl", data) for n, data in enumerate(shards(directory)))
    else:
        if not 1 <= buckets <= 256 or not main:
            raise ValueError("incremental publishing requires main and 1-256 buckets")
        items = incremental_shards(directory, buckets)
    return publish_files(store, items, main, incremental=buckets is not None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--publish-main", action="store_true",
                        help="explicitly replace the main alias (last writer wins)")
    parser.add_argument("--incremental-buckets", type=int, help="stable bucket count, retain across publications")
    parser.add_argument("--approved-export", action="store_true", required=True,
                        help="confirm the input is authorized and reviewed for secrets")
    args = parser.parse_args()
    try:
        store = Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
        print(json.dumps(publish(store, args.directory, args.publish_main, args.incremental_buckets), sort_keys=True))
    except (ValueError, OSError, urllib.error.URLError) as exc:
        # Error responses can contain sensitive user data; do not print them.
        print(f"export failed: {type(exc).__name__}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
