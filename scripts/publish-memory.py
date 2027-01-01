#!/usr/bin/env python3
"""Publish an explicitly reviewed Telos memory log or Nexus corpus snapshot to a private Hub dataset.

Uses stock huggingface_hub, either native iotaDB or an explicit Hugging Face endpoint.
Never discovers or exports other memories; never uploads without the reviewed source digest.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import urllib.parse
import urllib.request

from huggingface_hub import HfApi, CommitOperationAdd, hf_hub_download
from huggingface_hub.errors import HfHubHTTPError

LIMIT = 128 * 1024 * 1024
LINE_LIMIT = 4_000_000
NEXUS_LIMIT = 4_000_000
HEX = re.compile(r"[a-f0-9]{64}")
ID = re.compile(r"[A-Za-z0-9_.-]{1,96}")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def origin(value):
    url = urllib.parse.urlsplit(value)
    if not url.hostname or url.username or url.password or url.query or url.fragment or url.path not in ("", "/"):
        raise ValueError("expected HTTPS origin")
    if url.scheme != "https" and not (url.scheme == "http" and url.hostname in ("127.0.0.1","localhost","::1")):
        raise ValueError("HTTPS or loopback only")
    return value.rstrip("/")


def valid_id(value):
    return ID.fullmatch(value) and value not in (".", "..")


def canonical(obj):
    return (json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False) + "\n").encode()


def sha_file(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def telos_snapshot(source, expected, out):
    # Exact reviewed byte stream, including historical supersessions/retractions.
    if source.is_symlink() or not source.is_file():
        raise ValueError("regular reviewed memory file required")
    hasher = hashlib.sha256()
    count = size = 0
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    with os.fdopen(os.open(source, flags), "rb") as input_file, out.open("wb") as output:
        while line := input_file.readline(LINE_LIMIT + 1):
            size += len(line)
            if len(line) > LINE_LIMIT or size > LIMIT or not line.endswith(b"\n"):
                raise ValueError("memory file exceeds limits or has incomplete tail")
            row = json.loads(line)
            if (not isinstance(row, dict) or not isinstance(row.get("memory_id"), str)
                    or not row["memory_id"] or not isinstance(row.get("body"), str)
                    or row.get("status") not in ("active", "superseded", "retracted")
                    or hashlib.sha256(row["body"].encode()).hexdigest() != row.get("body_hash")):
                raise ValueError("invalid Telos memory record")
            hasher.update(line)
            output.write(line)
            count += 1
    if count == 0 or hasher.hexdigest() != expected:
        raise ValueError("empty or unreviewed memory snapshot")
    return count


def atif_snapshot(source, expected, out):
    if source.is_symlink() or not source.is_file():
        raise ValueError("regular reviewed ATIF file required")
    hasher = hashlib.sha256()
    count = size = 0
    meta = False
    allowed = {"session", "trajectory", "step"}
    with os.fdopen(os.open(source, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)), "rb") as f, out.open("wb") as output:
        while line := f.readline(LINE_LIMIT + 1):
            size += len(line)
            if len(line) > LINE_LIMIT or size > LIMIT or not line.endswith(b"\n"):
                raise ValueError("ATIF limits or incomplete tail")
            row = json.loads(line)
            if not isinstance(row, dict):
                raise ValueError("invalid ATIF record")
            if not meta:
                if (row.get("type") != "meta" or row.get("meta",{}).get("schema_version") != "ATIF-v2.0"
                        or row["meta"].get("document_type") != "trajectories"):
                    raise ValueError("expected consolidated ATIF v2.0")
                meta = True
            elif row.get("type") == "trajectory":
                count += 1
            elif row.get("type") not in allowed or row.get("type") == "meta":
                raise ValueError("unknown ATIF record")
            hasher.update(line)
            output.write(line)
    if not count or hasher.hexdigest() != expected:
        raise ValueError("empty or unreviewed ATIF snapshot")
    return count


def nexus_snapshot(endpoint, dataset, revision, expected, token, out):
    if not valid_id(dataset) or not HEX.fullmatch(revision):
        raise ValueError("exact Nexus dataset/revision required")
    req = urllib.request.Request(origin(endpoint) + f"/datasets/{dataset}/export/{revision}",
                                 headers={"Authorization": "Bearer " + token})
    with urllib.request.build_opener(NoRedirect()).open(req, timeout=60) as result:
        if result.headers.get("x-nexus-revision") != revision:
            raise ValueError("Nexus revision mismatch")
        body = result.read(NEXUS_LIMIT + 1)
    if len(body) > NEXUS_LIMIT or hashlib.sha256(body).hexdigest() != expected:
        raise ValueError("unreviewed Nexus snapshot")
    manifest = json.loads(body)
    if (manifest.get("schema") != "nexus.corpus.manifest" or manifest.get("schema_version") != 1
            or manifest.get("dataset_id") != dataset or not isinstance(manifest.get("samples"), list)):
        raise ValueError("invalid Nexus manifest")
    seen = set()
    with out.open("wb") as output:
        for row in manifest["samples"]:
            if (not isinstance(row, dict) or not isinstance(row.get("id"), str) or not row["id"]
                    or row["id"] in seen or not isinstance(row.get("fields"), dict)):
                raise ValueError("invalid Nexus sample")
            seen.add(row["id"])
            output.write(canonical({"id":row["id"], "fields":row["fields"]}))
    if not seen:
        raise ValueError("empty Nexus snapshot")
    return len(seen)


def publish(hub, token, repo, source_kind, source_id, reviewed_sha, data, rows, revision=None, binding=None):
    if (not isinstance(repo,str) or len(repo.split("/")) != 2
            or not all(valid_id(p) for p in repo.split("/")) or not valid_id(source_id)
            or not HEX.fullmatch(reviewed_sha) or not token):
        raise ValueError("invalid destination or source identity")
    hub = origin(hub)
    api = HfApi(endpoint=hub, token=token)
    # The source was verified and copied before any destination request.
    metadata = {"schema":"iotadb.memory-export.v1", "kind":source_kind,"source_id":source_id,
                "reviewed_sha256":reviewed_sha, "data_sha256":sha_file(data), "rows":rows,
                "source_revision":revision, "source_binding":binding}
    try:
        info = api.dataset_info(repo)
    except HfHubHTTPError as exc:
        if exc.response is None or exc.response.status_code != 404:
            raise
        api.create_repo(repo, repo_type="dataset", private=True, exist_ok=True)
        info = api.dataset_info(repo)
    if info.private is not True or not info.sha:
        raise ValueError("destination must be an existing private dataset")
    paths = {f.rfilename for f in info.siblings or []}
    # Stock HF may initialize with .gitattributes. Never overwrite unrelated data.
    if paths - {".gitattributes","source.json","data/memory.jsonl"}:
        raise ValueError("destination is not dedicated to this memory source")
    if "source.json" in paths:
        with tempfile.TemporaryDirectory() as cache:
            old_path = Path(hf_hub_download(repo,"source.json",repo_type="dataset",revision=info.sha,
                                          endpoint=hub,token=token,cache_dir=cache))
            if old_path.stat().st_size > 16_384:
                raise ValueError("invalid destination source metadata")
            old = json.loads(old_path.read_bytes())
            if any(old.get(k)!=metadata[k] for k in ("schema","kind","source_id","source_binding")):
                raise ValueError("destination bound to another source")
            if old == metadata:
                # Do not report success solely from a mutable or stale metadata file.
                current = Path(hf_hub_download(repo,"data/memory.jsonl",repo_type="dataset",revision=info.sha,
                                               endpoint=hub,token=token,cache_dir=cache))
                if sha_file(current) != metadata["data_sha256"]:
                    raise ValueError("destination replay integrity mismatch")
                return {"repository":repo,"revision":info.sha,"rows":rows,"changed":False}
    elif "data/memory.jsonl" in paths:
        raise ValueError("unbound destination memory")
    receipt=api.create_commit(repo,repo_type="dataset",parent_commit=info.sha[:40],
                              operations=[CommitOperationAdd("data/memory.jsonl",data),
                                          CommitOperationAdd("source.json",canonical(metadata))],
                              commit_message="Publish reviewed memory snapshot")
    return {"repository":repo,"revision":receipt.oid,"rows":rows,"changed":True,
            "data_sha256":metadata["data_sha256"]}


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--hub-origin",required=True)
    p.add_argument("--dataset",required=True)
    p.add_argument("--source-id",required=True,help="stable non-secret source identity")
    p.add_argument("--reviewed-sha256",required=True)
    p.add_argument("--approved-export",required=True,action="store_true")
    sub=p.add_subparsers(dest="kind",required=True)
    telos=sub.add_parser("telos")
    telos.add_argument("--memory-file",required=True,type=Path)
    telos.add_argument("--include-history",required=True,action="store_true",
                       help="includes superseded/retracted records; review exact bytes")
    atif=sub.add_parser("telos-atif")
    atif.add_argument("--atif-file",required=True,type=Path)
    nexus=sub.add_parser("nexus")
    nexus.add_argument("--nexus-origin",required=True)
    nexus.add_argument("--nexus-dataset",required=True)
    nexus.add_argument("--nexus-revision",required=True)
    args=p.parse_args()
    if not HEX.fullmatch(args.reviewed_sha256):
        p.error("reviewed SHA-256 required")
    with tempfile.TemporaryDirectory(prefix="reviewed-memory-") as tmp:
        path=Path(tmp)/"memory.jsonl"
        if args.kind=="telos":
            count=telos_snapshot(args.memory_file,args.reviewed_sha256,path)
            revision=None
            binding=None
        elif args.kind=="telos-atif":
            count=atif_snapshot(args.atif_file,args.reviewed_sha256,path)
            revision=None
            binding=None
        else:
            revision=args.nexus_revision
            binding=hashlib.sha256((origin(args.nexus_origin)+"/datasets/"+args.nexus_dataset).encode()).hexdigest()
            count=nexus_snapshot(args.nexus_origin,args.nexus_dataset,revision,args.reviewed_sha256,
                                 os.environ["NEXUS_TOKEN"],path)
        print(json.dumps(publish(args.hub_origin,os.environ["HUB_TOKEN"],args.dataset,args.kind,
                                 args.source_id,args.reviewed_sha256,path,count,revision,binding)))

if __name__=="__main__":
    main()
