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
        self.puts = self.gets = self.reused = self.uploaded_bytes = 0

    def put(self, key, data, immutable=True):
        headers = dict(self.headers)
        if immutable:
            headers["If-None-Match"] = "*"
        self.puts += 1
        self.uploaded_bytes += len(data)
        req = urllib.request.Request(self.base + "/" + key, data, headers, method="PUT")
        try:
            with self.opener.open(req, timeout=60) as response:
                if response.status != 200:
                    raise ValueError("unexpected PUT status")
        except urllib.error.HTTPError as exc:
            if not immutable or exc.code != 412:
                raise
            exc.close()
            self.gets += 1
            with self.opener.open(urllib.request.Request(self.base + "/" + key,
                                                        headers=self.headers), timeout=60) as response:
                if response.read(len(data) + 1) != data:
                    raise ValueError("immutable key contains different bytes")
            self.reused += 1


def shards(directory):
    """Create deterministic bounded JSONL shards; reject oversized rows instead of losing them."""
    paths = sorted(directory.glob("*.json"))
    if not paths:
        raise ValueError("no Funes trajectory JSON files")
    sessions = set()
    shard = bytearray()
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
        if len(shard) + len(row) > LIMIT:
            yield bytes(shard)
            shard.clear()
        shard.extend(row)
    if shard:
        yield bytes(shard)


def publish(store, directory, main):
    files = []
    for n, data in enumerate(shards(directory)):
        if n >= MAX_FILES:
            raise ValueError("too many shards")
        key = sha(data)
        store.put("objects/" + key, data)
        files.append({"path": f"data/train-{n:05d}.jsonl", "sha256": key, "size": len(data)})
    manifest = json.dumps({"version": 1, "files": files}, sort_keys=True,
                          separators=(",", ":")).encode()
    if len(manifest) > LIMIT:
        raise ValueError("manifest exceeds limit")
    revision = sha(manifest)
    store.put("revisions/" + revision, manifest)
    if main:
        store.put("main", revision.encode(), immutable=False)
    return {"revision": revision, "shards": len(files), "main_updated": main,
            "puts": store.puts, "gets": store.gets, "reused": store.reused,
            "upload_attempt_bytes": store.uploaded_bytes}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--publish-main", action="store_true",
                        help="explicitly replace the main alias (last writer wins)")
    parser.add_argument("--approved-export", action="store_true", required=True,
                        help="confirm the input is authorized and reviewed for secrets")
    args = parser.parse_args()
    try:
        store = Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
        print(json.dumps(publish(store, args.directory, args.publish_main), sort_keys=True))
    except (ValueError, OSError, urllib.error.URLError) as exc:
        # Error responses can contain sensitive user data; do not print them.
        print(f"export failed: {type(exc).__name__}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
