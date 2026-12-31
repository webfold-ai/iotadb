#!/usr/bin/env python3
"""Real Funes index -> incremental CDC -> real durable iotaDB -> stock Funes oracle.

Requires Funes' embedding model (the stock CLI may download it on first use).
Uses generated synthetic turns, never real agent history.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import importlib.util

spec = importlib.util.spec_from_file_location("tests", Path(__file__).with_name("test-funes-lance-cdc.py"))
tests = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tests)
cdc, server, indexed, export = tests.cdc, tests.server, tests.indexed, tests.export


def make_turn(session, seq, role, blocks, parent=None):
    return dict(format=1, session_id=session, turn_uuid=f"{session}-t{seq}", seq=seq,
                ts=f"2026-01-01T00:00:{seq:02d}Z", role=role, harness="pi", cwd="/fixture",
                parent_uuid=parent, blocks=blocks)


def text(value):
    return dict(block_type="text", text=value)


def run(binary, funes, root):
    home = root / "funes"
    home.mkdir()
    memory = home / "memory"
    env = dict(os.environ, HOME=str(home), FUNES_HOME=str(home),
               FUNES_NO_TELEMETRY="1", DO_NOT_TRACK="1")

    def index(session, turns):
        file = root / f"{session}.funes.jsonl"
        file.write_text("".join(json.dumps(turn) + "\n" for turn in turns))
        started = time.monotonic()
        result = subprocess.run([funes, "index", str(file), "--yes"], env=env,
                                capture_output=True, text=True, timeout=600, check=True)
        print(json.dumps({"case": "stock_funes_index", "session": session,
                          "elapsed_ms": round((time.monotonic() - started) * 1000, 2),
                          "summary": result.stdout.strip().splitlines()[-1:]}), flush=True)

    first = [make_turn("first", 0, "user", [text("Check the example build.")]),
             make_turn("first", 1, "assistant", [text("I will run the fixture test."),
                            dict(block_type="tool_use", text='{"command":"echo test"}',
                                 tool_name="bash", tool_use_id="test1")], "first-t0"),
             make_turn("first", 2, "tool", [dict(block_type="tool_result", text="test",
                       tool_name="bash", tool_use_id="test1")], "first-t1"),
             make_turn("first", 3, "assistant", [text("The fixture ran successfully.")], "first-t2")]
    index("first", first)
    process, origin = server.start(binary, root, True)
    cache = {}

    def store():
        return export.Store(origin, None, "demo/actual-funes")

    def publish(label):
        result = cdc.cycle(store(), memory, funes, 16, cache)
        print(json.dumps({"case": label, **result}), flush=True)
        expected = tests.oracle(funes, home, root / ("oracle-" + label))
        snap = indexed.Snapshot(store(), result["revision"])
        actual = {}
        for bucket in range(snap.buckets):
            actual.update(snap.bucket_rows(bucket))
        assert actual == expected
        for session, row in expected.items():
            assert snap.point(session) == row
        return result

    try:
        before = publish("real_bootstrap")
        assert before["upserts"] == 1
        index("second", [make_turn("second", 0, "user", [text("Another fixture session.")]),
                         make_turn("second", 1, "assistant", [text("This is a synthetic answer.")], "second-t0")])
        second = publish("real_new_session")
        assert second["upserts"] == 1 and second["source_candidates"] == 1, second
        index("first", first + [make_turn("first", 4, "user", [text("Please continue.")], "first-t3"),
                                make_turn("first", 5, "assistant", [text("The follow-up is complete.")], "first-t4")])
        third = publish("real_existing_session")
        assert third["upserts"] == 1
        # Real source index replay should cause no data updates even if it
        # updates source index metadata.
        index("first", first + [make_turn("first", 4, "user", [text("Please continue.")], "first-t3"),
                                make_turn("first", 5, "assistant", [text("The follow-up is complete.")], "first-t4")])
        fourth = publish("real_index_replay")
        assert fourth["upserts"] == fourth["deletes"] == 0
    finally:
        process.kill()
        process.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="actual-funes-index-") as tmp:
        run(str(Path(sys.argv[1]).resolve()), str(Path(sys.argv[2]).resolve()), Path(tmp))
