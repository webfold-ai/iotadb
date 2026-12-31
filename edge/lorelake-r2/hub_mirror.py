"""Private, single-tenant pull-through for pinned upstream snapshots.

All inputs except the lookup path come from the operator. Use a separate native
repository per upstream revision, writable only by this process. No upstream
credentials are accepted from a Hub client.
"""
from contextlib import ExitStack
import hashlib
import hmac
import json
import os
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import hf_xet
from huggingface_hub import CommitOperationAdd, HfApi, hf_hub_download
from huggingface_hub.errors import HfHubHTTPError


def verify(path, expected):
    """Both content identifiers must refer to the same ordered byte stream."""
    if path.stat().st_size != expected["size"]:
        raise ValueError("length mismatch")
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected["sha256"]:
            raise ValueError("LFS identity mismatch")
    if expected.get("xet") is not None:
        if hf_xet.hash_files([str(path)])[0].hash != expected["xet"]:
            raise ValueError("Xet identity mismatch")


def upstream(spec, name):
    return Path(hf_hub_download(repo_id=spec["source"], repo_type=spec["kind"][:-1],
        filename=name, revision=spec["revision"], endpoint="https://huggingface.co", token=False))


class Mirror:
    def __init__(self, spec, fetch=upstream):
        self.spec, self.fetch = spec, fetch
        self.lock = threading.Lock()
        self.result = None
        self.api = HfApi(endpoint=spec["destination"], token=spec["writer"])
        self.path = "/ensure/{kind}/{id}/{revision}".format(**spec)
        if (spec["kind"] not in ("models", "datasets") or
                not re.fullmatch("[0-9a-f]{40}", spec["revision"]) or
                not 0 < len(spec["files"]) <= 255):
            raise ValueError("invalid publication")
        for name in spec["files"]:
            if not all(re.fullmatch("[a-zA-Z0-9_.-]+", p) and p not in (".", "..")
                       for p in name.split("/")) or name == "lorelake-source.json":
                raise ValueError("invalid path")

    def ensure(self):
        with self.lock, ExitStack() as files:
            if self.result:
                return self.result
            opts = dict(repo_id=self.spec["id"], repo_type="dataset")
            receipt = json.dumps({k:self.spec[k] for k in ("kind","source","revision","files")},
                                 sort_keys=True, separators=(",", ":")).encode()
            marker = "lorelake-source.json"
            try:
                info = self.api.repo_info(**opts)
            except HfHubHTTPError as exc:
                if exc.response.status_code != 404:
                    raise
                info = None
            if info and info.siblings:
                # Refuse to overwrite an unrelated or edited snapshot.
                if {s.rfilename for s in info.siblings} != set(self.spec["files"]) | {marker}:
                    raise ValueError("destination conflict")
                tree = self.api.list_repo_tree(**opts, revision=info.sha, recursive=True)
                actual = {item.path:(item.blob_id,item.size) for item in tree}
                expected = {n:(f["sha256"],f["size"]) for n,f in self.spec["files"].items()}
                expected[marker] = (hashlib.sha256(receipt).hexdigest(),len(receipt))
                if actual != expected:
                    raise ValueError("destination identity mismatch")
                self.result = info.sha
                return info.sha
            operations = []
            for name, expected in self.spec["files"].items():
                path = self.fetch(self.spec, name)
                verify(path, expected)
                operations.append(CommitOperationAdd(path_in_repo=name, path_or_fileobj=files.enter_context(path.open("rb"))))
            operations.append(CommitOperationAdd(path_in_repo=marker, path_or_fileobj=receipt))
            if not info:
                self.api.create_repo(**opts, private=True)
                info = self.api.repo_info(**opts)
                if info.siblings:
                    raise ValueError("concurrent promotion")
            commit = self.api.create_commit(**opts, operations=operations, parent_commit=info.sha[:40],
                                            commit_message="Mirror "+self.spec["revision"])
            self.result = commit.oid
            return self.result


def server(address, mirrors, key):
    if len(key)<32:
        raise ValueError("missing service key")
    routes = {m.path:m for m in mirrors}
    if len(routes)!=len(mirrors):
        raise ValueError("duplicate publication")

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            if not hmac.compare_digest(self.headers.get("Authorization",""), "Bearer "+key):
                return self.send_error(403)
            if self.path not in routes:
                return self.send_error(404)
            try:
                result = routes[self.path].ensure()
            except Exception:
                return self.send_error(502)
            self.send_response(200)
            self.send_header("Cache-Control","private, no-store")
            self.end_headers()
            self.wfile.write(result.encode())
    return ThreadingHTTPServer(address, Handler)


if __name__ == "__main__":
    publications = [Mirror(item) for item in json.loads(os.environ["MIRRORS"])]
    server(("127.0.0.1", int(os.environ.get("PORT","8754"))),
           publications, os.environ["MIRROR_KEY"]).serve_forever()
