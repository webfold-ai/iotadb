#!/usr/bin/env python3
"""Version-aware local Funes Lance CDC into durable indexed iotaDB snapshots.

Uses Lance's pinned manifests and fragment metadata, not the Funes listing
or all-session export, for change detection. The durable cursor is in the same
CAS-published Lorelake manifest as the data; no authoritative local database.
The real Funes exporter runs over an ephemeral projected Lance memory containing
only complete affected sessions. No vectors are read from the source.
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

import lance
import pyarrow as pa
import pyarrow.compute as pc

spec = importlib.util.spec_from_file_location("indexed", Path(__file__).with_name("funes-indexed.py"))
indexed = importlib.util.module_from_spec(spec)
spec.loader.exec_module(indexed)
export = indexed.export

CURSOR = indexed.LANCE_CURSOR
MAX_CANDIDATES = 1_000_000
MAX_SESSIONS = 1_000_000


def source_id(memory):
    home = Path(os.environ.get("FUNES_HOME", Path.home() / ".funes")).resolve()
    if memory.resolve() == home / "memory":
        return export.sha(("local:" + str(home)).encode())
    return export.sha(("local-lance:" + str(memory.resolve())).encode())


def checked_cursor(snap):
    if not snap or CURSOR not in snap.files:
        return None
    cur = json.loads(indexed.checked_file(snap.store, snap.files[CURSOR]))
    if (cur.get("version") != 1 or type(cur.get("source_version")) is not int
            or cur["source_version"] < 1 or not indexed.HEX.fullmatch(cur.get("schema", ""))
            or not isinstance(cur.get("converter"), str) or not isinstance(cur.get("fragments"), dict)):
        raise ValueError("invalid Lance cursor")
    total = 0
    for key, record in cur["fragments"].items():
        if (not re.fullmatch(r"0|[1-9][0-9]*", key) or not isinstance(record, dict)
                or not indexed.HEX.fullmatch(record.get("digest", ""))
                or not isinstance(record.get("sessions"), list)
                or not all(isinstance(s, str) and s for s in record["sessions"])
                or sorted(set(record["sessions"])) != record["sessions"]):
            raise ValueError("invalid Lance fragment checkpoint")
        total += len(record["sessions"])
        if total > MAX_SESSIONS:
            raise ValueError("Lance checkpoint membership limit")
    return cur


def fragment_digest(fragment):
    # Lance's own persisted fragment metadata includes files, overlays,
    # deletion files, physical rows and row-id/version metadata.
    return export.sha(indexed.encode(fragment.metadata.to_json()))


def fields(ds):
    schema = ds.schema
    if not {"session_id", "vector", "text", "id"}.issubset(schema.names):
        raise ValueError("not a Funes chunks schema")
    if not pa.types.is_string(schema.field("session_id").type):
        raise ValueError("unsupported session_id schema")
    if not pa.types.is_fixed_size_list(schema.field("vector").type):
        raise ValueError("unsupported Funes vector schema")
    return schema


def session_ids(fragment, stats):
    found = set()
    for batch in fragment.scanner(columns=["session_id"], batch_size=8192).to_batches():
        stats["source_id_rows"] += batch.num_rows
        stats["source_id_arrow_bytes"] += batch.nbytes
        for session in batch.column(0).to_pylist():
            if not isinstance(session, str) or not session:
                raise ValueError("invalid session identifier")
            found.add(session)
            if len(found) > MAX_SESSIONS:
                raise ValueError("fragment membership limit")
    return sorted(found)


def converter_version(command):
    result = subprocess.run([command, "--version"], capture_output=True, text=True, check=True,
                            timeout=15, env={**os.environ, "DO_NOT_TRACK": "1", "FUNES_NO_TELEMETRY": "1"})
    version = result.stdout.strip()
    if not re.fullmatch(r"funes [A-Za-z0-9.+-]+", version):
        raise ValueError("unexpected Funes version")
    return version


def derive(ds, prior, converter, allow_rebuild, stats):
    schema = fields(ds)
    # Funes updates the language-count metadata on each index run; this is
    # not part of the exported chunk schema or ATIF semantics. Retain every
    # other metadata key conservatively (including the embedding model).
    stable_metadata = {key: value for key, value in (schema.metadata or {}).items()
                       if key != b"languages"}
    schema_digest = export.sha(schema.with_metadata(stable_metadata).serialize().to_pybytes())
    fragments = {str(f.fragment_id): f for f in ds.get_fragments()}
    digests = {key: fragment_digest(f) for key, f in fragments.items()}
    previous = prior["fragments"] if prior else {}
    rebuild = prior is None or prior["schema"] != schema_digest or prior["converter"] != converter
    if prior:
        identical = ({key: item["digest"] for key, item in previous.items()} == digests
                     and prior["schema"] == schema_digest)
        if ds.version < prior["source_version"] or (ds.version == prior["source_version"] and not identical):
            if not allow_rebuild:
                raise ValueError("Lance version rewound/replaced; explicit --allow-rebuild required")
            rebuild = True
    changed = set(fragments) if rebuild else {
        key for key, digest in digests.items() if key not in previous or previous[key]["digest"] != digest}
    removed = set(previous) - set(fragments)
    affected = set()
    current = {}
    for key in changed | removed:
        if key in previous:
            affected.update(previous[key]["sessions"])
    for key, fragment in fragments.items():
        if key in changed:
            sessions = session_ids(fragment, stats)
            affected.update(sessions)
            current[key] = {"digest": digests[key], "sessions": sessions}
        else:
            current[key] = previous[key]
    total = sum(len(v["sessions"]) for v in current.values())
    if total > MAX_SESSIONS or len(affected) > MAX_CANDIDATES:
        raise ValueError("Lance checkpoint membership limit")
    source_cursor = {"version": 1, "source_version": ds.version, "schema": schema_digest,
                     "converter": converter, "fragments": current}
    if len(indexed.encode(source_cursor)) > indexed.LIMIT:
        raise ValueError("Lance cursor exceeds 4 MB; increase source partitioning")
    stats.update(source_fragments=len(fragments), source_changed_fragments=len(changed),
                 source_removed_fragments=len(removed), source_candidates=len(affected))
    return source_cursor, affected, fragments


def export_affected(ds, cursor, affected, fragments, command, directory, stats):
    """Project complete sessions into a throwaway Lance memory for stock Funes.

    The cursor's memberships select *all* fragments containing each candidate,
    even when a session spans unchanged fragments. Deleted rows are excluded
    by Lance's own pinned scan. No raw embedding vectors are loaded.
    """
    present = set()
    selected = {}
    for key, meta in cursor["fragments"].items():
        sessions = affected.intersection(meta["sessions"])
        if sessions:
            selected[key] = sessions
            present.update(sessions)
    stats["source_payload_fragments"] = len(selected)
    if not present:
        return present
    schema = ds.schema
    columns = [name for name in schema.names if name != "vector"]

    def batches():
        for key, sessions in selected.items():
            all_members = len(sessions) == len(cursor["fragments"][key]["sessions"])
            predicate = None if all_members else pc.field("session_id").isin(sorted(sessions))
            scanner = ds.scanner(fragments=[fragments[key]], columns=columns, filter=predicate,
                                 batch_size=1024)
            for batch in scanner.to_batches():
                stats["source_payload_rows"] += batch.num_rows
                stats["source_payload_arrow_bytes"] += batch.nbytes
                arrays = [pa.nulls(batch.num_rows, type=field.type) if field.name == "vector"
                          else batch.column(batch.schema.get_field_index(field.name)) for field in schema]
                yield pa.RecordBatch.from_arrays(arrays, schema=schema)

    with tempfile.TemporaryDirectory(prefix="funes-lance-projection-") as tmp:
        home = Path(tmp)
        memory = home / "memory"
        memory.mkdir()
        reader = pa.RecordBatchReader.from_batches(schema, batches())
        projection = lance.write_dataset(reader, str(memory / "chunks.lance"), schema=schema,
                                         max_rows_per_file=4096)
        io = projection.io_stats_snapshot()
        stats["projection_write_iops"] = io.write_iops
        stats["projection_write_bytes"] = io.written_bytes
        # Explicit local memory, no user configuration or model downloads.
        env = {**os.environ, "HOME": str(home), "FUNES_HOME": str(home),
               "HF_HUB_OFFLINE": "1", "DO_NOT_TRACK": "1", "FUNES_NO_TELEMETRY": "1"}
        result = subprocess.run([command, "export", str(directory), "--memory", "local"], env=env,
                                capture_output=True, text=True, check=True, timeout=1800)
        match = re.search(r"(?m)^exported (\d+) session\(s\) to ", result.stdout)
        if not match or int(match.group(1)) != len(present) or re.search(r", skipped [1-9]\d* \(", result.stdout):
            raise ValueError("Funes export incomplete/skipped; no cursor advance")
    rows = {session for session, _ in export.rows(directory)}
    if rows != present:
        raise ValueError("Funes projected export IDs do not match source")
    return present


def cycle(store, memory, command, buckets=16, cache=None, allow_rebuild=False, segment_bytes=None):
    started = time.monotonic()
    memory = Path(memory).resolve()
    identity = source_id(memory)
    head, _ = store.get("main", 64, missing=True)
    parent = head.decode("ascii") if head else None
    warm = cache is not None and cache.get("head") == parent and cache.get("source") == identity
    snap = None
    if warm:
        prior = cache["cursor"]
        current_segment = cache.get("segment_bytes", 0)
    else:
        snap = indexed.Snapshot(store, parent) if parent else None
        if snap and (snap.source != identity or snap.buckets != buckets):
            raise ValueError("destination source or layout mismatch")
        prior = checked_cursor(snap)
        current_segment = snap.segment_bytes if snap else indexed.DEFAULT_SEGMENT_BYTES
    target_segment = current_segment if segment_bytes is None else segment_bytes
    migrate = parent is not None and target_segment != current_segment
    ds = lance.dataset(str(memory / "chunks.lance"))
    converter = converter_version(command)
    stats = {key: 0 for key in ("source_id_rows", "source_id_arrow_bytes", "source_payload_rows",
             "source_payload_arrow_bytes", "source_payload_fragments", "projection_write_iops",
             "projection_write_bytes")}
    cursor, affected, fragments = derive(ds, prior, converter, allow_rebuild, stats)
    if prior == cursor and not migrate:
        receipt = {"revision": parent, "puts": store.puts, "gets": store.gets,
                   "upload_attempt_bytes": store.uploaded_bytes, "touched_buckets": 0}
        changed = deletes = 0
    else:
        if parent and snap is None:
            snap = indexed.Snapshot(store, parent)
            if snap.source != identity or snap.buckets != buckets:
                raise ValueError("destination source or layout mismatch")
            if checked_cursor(snap) != prior:
                raise ValueError("cached checkpoint no longer matches pinned snapshot")
        with tempfile.TemporaryDirectory(prefix="funes-lance-publication-") as tmp:
            root = Path(tmp)
            output = root / "export"; output.mkdir()
            delta = root / "delta"; delta.mkdir()
            present = export_affected(ds, cursor, affected, fragments, command, output, stats)
            removed = set(affected) - present
            # Adopt an earlier snapshot-CDC dataset only after comparing all
            # persisted session IDs; source identity is already checked above.
            if snap and prior is None:
                keys = {export.sha(s.encode()) for s in present}
                for bucket in range(snap.buckets):
                    missing = set(snap.index(bucket)) - keys
                    if missing:
                        for session in snap.bucket_rows(bucket):
                            if export.sha(session.encode()) in missing:
                                removed.add(session)
            changed = 0
            if present:
                for session, row in export.rows(output):
                    key = export.sha(session.encode())
                    old = snap.index(indexed.bucket_for(session, buckets)).get(key) if snap else None
                    if old is None or old[3] != export.sha(row):
                        (delta / (key + ".json")).write_bytes(row)
                        changed += 1
            # Never report a deletion that was merely an unexported/skipped
            # session; the actual absence follows from complete fragment membership.
            deletes = sorted(s for s in removed if snap and export.sha(s.encode()) in
                             snap.index(indexed.bucket_for(s, buckets)))
            receipt = indexed.publish(store, delta, buckets=buckets, parent=parent, deletes=deletes,
                                      expected_head=parent, source=identity, checkpoint=cursor, pinned=snap,
                                      segment_bytes=target_segment)
            deletes = len(deletes)
    if cache is not None:
        cache.update(head=receipt["revision"], source=identity, cursor=cursor, segment_bytes=target_segment)
    io = ds.io_stats_snapshot()
    return {**receipt, **stats, "source_version": ds.version, "upserts": changed, "deletes": deletes,
            "source_read_iops": io.read_iops, "source_read_bytes": io.read_bytes,
            "destination_download_bytes": store.downloaded_bytes,
            "elapsed_ms": round((time.monotonic() - started) * 1000, 2)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--memory-dir", type=Path,
                        default=Path(os.environ.get("FUNES_HOME", Path.home() / ".funes")) / "memory")
    parser.add_argument("--funes", default="funes")
    parser.add_argument("--approved-local-unredacted", required=True, action="store_true")
    parser.add_argument("--buckets", type=int, default=16)
    parser.add_argument("--interval", type=float, default=0)
    parser.add_argument("--segment-bytes", type=int, help="default 65536 for new datasets; explicitly repack existing layout")
    parser.add_argument("--allow-rebuild", action="store_true")
    args = parser.parse_args()
    if not 1 <= args.buckets <= 256 or args.interval < 0:
        parser.error("invalid interval or buckets")
    cache = {}
    while True:
        store = export.Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
        print(json.dumps(cycle(store, args.memory_dir, args.funes, args.buckets, cache, args.allow_rebuild, args.segment_bytes)), flush=True)
        if not args.interval:
            break
        time.sleep(args.interval)


if __name__ == "__main__":
    main()
