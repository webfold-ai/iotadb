"""CocoIndex bucket memoization. Counts measure rows rewritten in changed buckets. Use an empty working directory."""
import json
import os, sys, tempfile, subprocess, time, resource, shutil
from pathlib import Path
script = Path(__file__).resolve()
if __name__=="__main__" and len(sys.argv)==1:
    for n in map(int, os.environ.get("CREW_SIZES", "1000,10000,100000").split(",")):
        with tempfile.TemporaryDirectory(dir=".") as d:
            env=dict(os.environ,COCOINDEX_DISABLE_USAGE_TRACKING="true",COCOINDEX_DB=str(Path(d).resolve()/"state.db"),CREW_SIZE=str(n))
            for mode in ("first","restart"):
                print(n,mode,flush=True)
                t=time.monotonic()
                rc=subprocess.call([sys.executable,str(script),mode],cwd=d,env=env)
                print("elapsed",time.monotonic()-t,"status",rc,flush=True)
                if rc: sys.exit(rc)
            print("allocated",sum(p.stat().st_blocks*512 for p in Path(d).rglob("*") if p.is_file() and p.name!="calls"),flush=True)
    sys.exit()
os.environ["COCOINDEX_DISABLE_USAGE_TRACKING"]="true"
import cocoindex as coco
from cocoindex.connectors import localfs


@coco.fn(memo=True)
async def bucket(slot: int, entries: list[tuple[int, str, str]]):
    values = {}
    for i, own, shared in entries:
        calls.append(i)
        values[str(i)] = own + "|" + shared
    localfs.declare_file(
        Path("targets") / str(slot), json.dumps(values, separators=(",",":")), create_parent_dirs=True
    )


def slot_of(i):
    h = 2166136261
    for b in str(i).encode():
        h = ((h ^ b) * 16777619) & 0xffffffff
    return h % slots


@coco.fn
async def main():
    groups = [[] for _ in range(slots)]
    for i, (own, shared) in rows.items():
        groups[slot_of(i)].append((i, own, shared))
    for start in range(0, slots, 8):
        jobs = [
            coco.mount(coco.component_subpath("bucket", str(i)), bucket, i, groups[i])
            for i in range(start, min(start+8, slots)) if groups[i]
        ]
        for job in jobs:
            await job


calls = []

def run(label, expected):
    calls.clear()
    start = time.perf_counter()
    app.update_blocking()
    ms = (time.perf_counter() - start) * 1000
    got = sorted(calls)
    print(label, len(got), round(ms, 2), flush=True)
    touched = {slot_of(i) for i in expected}
    if label == "unsubscribe":
        touched.add(slot_of(45))
    assert got == sorted(i for i in rows if slot_of(i) in touched), label
    actual = {}
    for p in Path("targets").iterdir():
        for k, v in json.loads(p.read_text()).items():
            assert int(k) not in actual and slot_of(int(k)) == int(p.name)
            actual[int(k)] = v
    assert actual == {i: "|".join(x) for i, x in rows.items()}


if __name__ == "__main__":
    app = coco.App(coco.AppConfig(name="crewprobe"), main)
    rows = {i: (f"a{i}", f"g{i//10}") for i in range(int(os.environ["CREW_SIZE"]))}
    slots = 1 << (((len(rows) + 511) // 512) - 1).bit_length()
    first = sys.argv[1] == "first"
    if first:
        run("initial", range(int(os.environ["CREW_SIZE"])))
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
    print("peak_kib",resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,flush=True)
