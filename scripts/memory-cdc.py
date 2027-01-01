#!/usr/bin/env python3
"""Opt-in, parent-fenced memory CDC over the stock Hub API; no external discovery."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
import time
import urllib.request
import urllib.error

from huggingface_hub import HfApi, CommitOperationAdd, CommitOperationDelete, hf_hub_download
from huggingface_hub.errors import HfHubHTTPError

def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module

p = load("publish-memory")
indexed = load("funes-indexed")
CURSOR = "_iotadb/memory-cursor.json"
MAX_FILES = 4000
MAX_CURSOR = 1_000_000
MAX_CYCLE_BYTES = 3_000_000
MAX_COMMIT_BYTES = 5_800_000
SEGMENT_BYTES = 64 * 1024

def digest(data):
    return hashlib.sha256(data).hexdigest()

def load_state(api, token, endpoint, repo, binding):
    try:
        info = api.dataset_info(repo)
    except HfHubHTTPError as exc:
        if exc.response is None or exc.response.status_code != 404:
            raise
        api.create_repo(repo, repo_type="dataset", private=True, exist_ok=True)
        info = api.dataset_info(repo)
    if info.private is not True or not info.sha:
        raise ValueError("private dedicated destination required")
    paths = {f.rfilename for f in info.siblings or []}
    if CURSOR not in paths:
        if paths - {".gitattributes"}:
            raise ValueError("destination already contains unrelated content")
        return info.sha, None
    with tempfile.TemporaryDirectory() as tmp:
        cursor = Path(hf_hub_download(repo, CURSOR, repo_type="dataset", revision=info.sha,
                                     endpoint=endpoint, token=token, cache_dir=tmp))
        if cursor.stat().st_size > MAX_CURSOR:
            raise ValueError("cursor limit")
        state = json.loads(cursor.read_bytes())
    if state.get("schema") != "iotadb.memory-cdc.v1" or state.get("binding") != binding:
        raise ValueError("destination source binding mismatch")
    segments = state.get("segments")
    if not isinstance(segments, list) or len(segments) > MAX_FILES:
        raise ValueError("invalid segments")
    for segment in segments:
        if (not isinstance(segment, dict) or not p.HEX.fullmatch(segment.get("sha256",""))
                or segment.get("path") != "data/" + segment["sha256"] + ".jsonl"
                or type(segment.get("bytes")) is not int or not 0 < segment["bytes"] <= p.LINE_LIMIT
                or type(segment.get("rows")) is not int or segment["rows"] <= 0):
            raise ValueError("invalid segment metadata")
    if {s["path"] for s in segments} | {CURSOR} != paths - {".gitattributes"}:
        raise ValueError("cursor and destination tree disagree")
    if state.get("rows") != sum(s["rows"] for s in segments):
        raise ValueError("cursor row count mismatch")
    if binding["kind"] == "telos":
        if (state.get("offset") != sum(s["bytes"] for s in segments)
                or not p.HEX.fullmatch(state.get("prefix_sha256",""))):
            raise ValueError("invalid append cursor")
    elif not p.HEX.fullmatch(state.get("source_revision","")):
        raise ValueError("invalid Nexus source revision")
    return info.sha, state

def segment(data, rows, files):
    sha = digest(data)
    path = "data/" + sha + ".jsonl"
    files[path] = data
    return {"path":path, "sha256":sha, "bytes":len(data), "rows":rows}

def telos(source, previous):
    # Read/hash the committed prefix to detect truncation, replacement or a
    # same-size rewrite. Only new complete lines are validated/transferred.
    old_offset = previous["offset"] if previous else 0
    if type(old_offset) is not int or old_offset < 0:
        raise ValueError("invalid offset")
    hasher = hashlib.sha256()
    files, segments = {}, list(previous["segments"]) if previous else []
    new_bytes = new_rows = 0
    part, rows = bytearray(), 0
    if source.is_symlink():
        raise ValueError("symlink source forbidden")
    with os.fdopen(os.open(source, os.O_RDONLY | getattr(os,"O_NOFOLLOW",0) | os.O_NONBLOCK),"rb") as f:
        st = os.fstat(f.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_size < old_offset:
            raise ValueError("source truncated or not a regular file")
        remaining = old_offset
        while remaining:
            data = f.read(min(remaining, 1024*1024))
            if not data:
                raise ValueError("source truncated")
            hasher.update(data)
            remaining -= len(data)
        if previous and hasher.hexdigest() != previous["prefix_sha256"]:
            raise ValueError("committed source prefix changed")
        # Freeze the visible byte extent; append during scan is handled next tick.
        remaining = min(st.st_size - old_offset, MAX_CYCLE_BYTES)
        while remaining:
            line = f.readline(min(remaining, p.LINE_LIMIT + 1))
            if not line:
                raise ValueError("source truncated")
            if not line.endswith(b"\n"):
                if len(line) > p.LINE_LIMIT:
                    raise ValueError("line limit")
                # If we hit the batch cap, leave remainder for next tick.
                if len(line) == remaining:
                    if new_bytes == 0 and st.st_size - old_offset > MAX_CYCLE_BYTES:
                        raise ValueError("single record exceeds CDC batch limit")
                    break
                raise ValueError("unexpected truncated record")
            if len(line) > p.LINE_LIMIT:
                raise ValueError("line limit")
            row = json.loads(line)
            if (not isinstance(row,dict) or not isinstance(row.get("memory_id"),str) or not row["memory_id"]
                    or not isinstance(row.get("body"),str) or row.get("status") not in ("active","superseded","retracted")
                    or digest(row["body"].encode()) != row.get("body_hash")):
                raise ValueError("invalid Telos record")
            if part and len(part) + len(line) > SEGMENT_BYTES:
                segments.append(segment(bytes(part), rows, files))
                part.clear(); rows = 0
            part.extend(line); rows += 1
            remaining -= len(line); new_bytes += len(line); new_rows += 1
            hasher.update(line)
        if part:
            segments.append(segment(bytes(part), rows, files))
        # An append beyond the initial extent belongs to the next cycle.
        # The destination records the exact bytes read; a later rewrite of
        # that prefix fails closed on the next scan.
        expected = hasher.hexdigest()
        if os.fstat(f.fileno()).st_size < old_offset + new_bytes:
            raise ValueError("source truncated after read")
    return {"offset":old_offset+new_bytes,"prefix_sha256":expected,"segments":segments,
            "rows":(previous["rows"] if previous else 0)+new_rows}, files, {"source_bytes_read":old_offset+new_bytes,"new_rows":new_rows}

def source_get(endpoint, path, token, limit):
    request = urllib.request.Request(p.origin(endpoint)+path, headers={"Authorization":"Bearer "+token})
    with urllib.request.build_opener(p.NoRedirect()).open(request, timeout=60) as response:
        body = response.read(limit+1)
        if len(body) > limit:
            raise ValueError("source response limit")
        return json.loads(body), response.headers, len(body)

def nexus(endpoint, dataset, workspace, token, previous):
    if not p.valid_id(dataset) or not workspace:
        raise ValueError("invalid Nexus binding")
    access, _, reads = source_get(endpoint, f"/datasets/{dataset}/hub-access?write=1", token, 16384)
    head = access.get("head","")
    if (access.get("workspace") != workspace or access.get("dataset") != dataset
            or access.get("access") != "write" or not p.HEX.fullmatch(head)):
        raise ValueError("Nexus grant mismatch")
    if previous and previous.get("source_revision") == head:
        return {k:v for k,v in previous.items() if k not in ("schema","binding")}, {}, {"source_bytes_read":reads,"source_gets":1}
    manifest, headers, size = source_get(endpoint, f"/datasets/{dataset}/export/{head}", token, p.NEXUS_LIMIT)
    if (headers.get("x-nexus-revision") != head or manifest.get("schema") != "nexus.corpus.manifest"
            or manifest.get("schema_version") != 1 or manifest.get("dataset_id") != dataset
            or not isinstance(manifest.get("samples"),list)):
        raise ValueError("Nexus export identity mismatch")
    buckets, seen = {}, set()
    for row in manifest["samples"]:
        if (not isinstance(row,dict) or not isinstance(row.get("id"),str) or not row["id"]
                or row["id"] in seen or not isinstance(row.get("fields"),dict)):
            raise ValueError("invalid Nexus sample")
        seen.add(row["id"])
        data = p.canonical({"id":row["id"],"fields":row["fields"]})
        if len(data)>p.LINE_LIMIT:
            raise ValueError("sample limit")
        buckets.setdefault(indexed.bucket_for(row["id"],16),{})[row["id"]] = data
    segments, files = [], {}
    for _, bucket in sorted(buckets.items()):
        for part in indexed.segment_parts(bucket, SEGMENT_BYTES):
            data = b"".join(row for _,row in sorted(part.items()))
            segments.append(segment(data,len(part),files))
    return {"source_revision":head,"segments":segments,"rows":len(seen)}, files, {"source_bytes_read":reads+size,"source_gets":2}

def cycle(endpoint, token, repo, binding, derive):
    endpoint = p.origin(endpoint)
    if not token or len(repo.split("/")) != 2 or not all(p.valid_id(x) for x in repo.split("/")):
        raise ValueError("invalid destination")
    api = HfApi(endpoint=endpoint,token=token)
    parent, previous = load_state(api,token,endpoint,repo,binding)
    cursor, files, counts = derive(previous)
    state = {"schema":"iotadb.memory-cdc.v1","binding":binding,**cursor}
    old_paths = {s["path"] for s in previous["segments"]} if previous else set()
    new_paths = {s["path"] for s in state["segments"]}
    if len(new_paths)>MAX_FILES or len(state["segments"])>MAX_FILES or len(p.canonical(state))>MAX_CURSOR:
        raise ValueError("segment/cursor limit: rotate into a new dedicated repository")
    if state == previous:
        return {"revision":parent,"changed":False,"segments_written":0,"payload_bytes":0,**counts}
    additions = new_paths-old_paths
    if any(path not in files for path in additions):
        raise ValueError("missing derived segment")
    # Native and Worker APIs allow 256 edits and Worker NDJSON is capped at
    # 6 MB. Reserve framing overhead and account for base64 expansion before
    # attempting a commit, rather than leaving a permanently failing watcher.
    cursor_bytes=p.canonical(state)
    removes=old_paths-new_paths
    estimated=4*((len(cursor_bytes)+2)//3)+sum(4*((len(files[x])+2)//3) for x in additions)
    estimated+=512*(len(additions)+len(removes)+2)
    if len(additions)+len(removes)+1>256 or estimated>MAX_COMMIT_BYTES:
        raise ValueError("CDC delta exceeds one Hub commit; reduce source scope or rotate repository")
    ops = [CommitOperationAdd(path,files[path]) for path in sorted(additions)]
    ops.extend(CommitOperationDelete(path) for path in sorted(removes))
    ops.append(CommitOperationAdd(CURSOR,cursor_bytes))
    receipt = api.create_commit(repo,repo_type="dataset",parent_commit=parent[:40],operations=ops,
                                commit_message="Advance authorized memory CDC")
    return {"revision":receipt.oid,"changed":True,"segments_written":len(additions),
            "segments_removed":len(old_paths-new_paths),"payload_bytes":sum(len(files[x]) for x in additions),
            "cursor_bytes":len(p.canonical(state)),**counts}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hub-origin",required=True)
    parser.add_argument("--dataset",required=True)
    parser.add_argument("--source-id",required=True)
    parser.add_argument("--approve-continuous-export",required=True,action="store_true")
    parser.add_argument("--interval",type=float,default=0,help="poll seconds; zero runs one cycle")
    sub = parser.add_subparsers(dest="kind",required=True)
    t = sub.add_parser("telos")
    t.add_argument("--memory-file",type=Path,required=True)
    t.add_argument("--include-history",required=True,action="store_true")
    n = sub.add_parser("nexus")
    n.add_argument("--nexus-origin",required=True)
    n.add_argument("--nexus-dataset",required=True)
    n.add_argument("--workspace",required=True)
    a = parser.parse_args()
    if not p.valid_id(a.source_id) or not 0 <= a.interval <= 86400 or 0<a.interval<1:
        parser.error("invalid source identity or interval")
    if a.kind == "telos":
        binding = {"kind":"telos","source_id":a.source_id,
                   "identity":digest(str(a.memory_file.absolute()).encode())}
        derive = lambda previous: telos(a.memory_file,previous)
    else:
        binding = {"kind":"nexus","source_id":a.source_id,
                   "identity":digest(p.canonical([p.origin(a.nexus_origin),a.workspace,a.nexus_dataset]))}
        derive = lambda previous: nexus(a.nexus_origin,a.nexus_dataset,a.workspace,os.environ["NEXUS_TOKEN"],previous)
    delay = a.interval
    while True:
        try:
            print(json.dumps(cycle(a.hub_origin,os.environ["HUB_TOKEN"],a.dataset,binding,derive)),flush=True)
            delay = a.interval
        except (HfHubHTTPError, urllib.error.HTTPError) as exc:
            status = exc.code if isinstance(exc,urllib.error.HTTPError) else getattr(exc.response,"status_code",None)
            if not a.interval or status not in (409,429,502,503,504):
                raise
            # Every retry reloads the durable destination cursor and parent.
            # Do not print credentials, URLs or upstream response bodies.
            delay = min(max(delay*2,1),300)
            print(json.dumps({"retry_status":status,"retry_in_seconds":delay}),flush=True)
        if not a.interval:
            break
        time.sleep(delay)

if __name__ == "__main__":
    main()
