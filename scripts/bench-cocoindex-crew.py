"""Optional CocoIndex 1.4.1 comparator for tree::changes::projection::tests::crew_targets.

Run with python scripts/bench-cocoindex-crew.py in an isolated environment
with cocoindex==1.4.1 installed. No service credentials or real agent data.
Times include local output and metadata writes, excluding interpreter startup.
"""
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

if __name__ == "__main__" and len(sys.argv) == 1:
    for _ in range(3):
        with TemporaryDirectory() as work:
            env = dict(os.environ, COCOINDEX_DB=str(Path(work) / "state.db"))
            for mode in ("first", "restart"):
                subprocess.run(
                    [sys.executable, str(Path(__file__).resolve()), mode],
                    cwd=work, env=env, check=True,
                )
    sys.exit()

os.environ["COCOINDEX_DISABLE_USAGE_TRACKING"] = "true"
import cocoindex as coco
from cocoindex.connectors import localfs


@coco.fn(memo=True)
async def project(i: int, own: str, shared: str):
    localfs.declare_file(
        Path("targets") / str(i), own + "|" + shared, create_parent_dirs=True
    )
    with open("calls", "a") as out:
        out.write(f"{i}\n")


@coco.fn
async def main():
    jobs = [
        coco.mount(coco.component_subpath("recall", str(i)), project, i, own, shared)
        for i, (own, shared) in rows.items()
    ]
    for job in jobs:
        await job


def run(label, expected):
    Path("calls").write_text("")
    start = time.perf_counter()
    app.update_blocking()
    ms = (time.perf_counter() - start) * 1000
    got = sorted(map(int, Path("calls").read_text().splitlines()))
    print(label, len(got), round(ms, 2), flush=True)
    assert got == list(expected), (label, got)
    actual = {int(p.name): p.read_text() for p in Path("targets").iterdir()}
    assert actual == {i: "|".join(x) for i, x in rows.items()}


if __name__ == "__main__":
    app = coco.App(coco.AppConfig(name="crewprobe"), main)
    rows = {i: (f"a{i}", f"g{i//10}") for i in range(100)}
    first = sys.argv[1] == "first"
    if first:
        run("initial", range(100))
        run("repeat", [])
    rows[7] = ("b7", "g0")
    if first:
        run("single", [7])
    for i in range(40, 50):
        rows[i] = (f"a{i}", "g4b")
    if first:
        run("group", range(40, 50))
    rows[7] = ("retracted", "g0")
    if first:
        run("retract", [7])
    del rows[45]
    run("unsubscribe" if first else "restart", [])
