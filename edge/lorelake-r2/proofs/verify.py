"""Rebuild and check all local Xet laws. Emit JSON on stdout only on success."""
from pathlib import Path
import hashlib
import json
import os
import subprocess
import sys
import tempfile

root = Path(__file__).resolve().parents[1]
os.chdir(root)
checks = {}

def check(label, *args, **env):
    output = subprocess.run(args, env={**os.environ, **env}, text=True,
                            stdout=subprocess.PIPE)
    if output.returncode:
        print(output.stdout, file=sys.stderr)
        output.check_returncode()
    print(label, "passed", file=sys.stderr)
    checks[label] = output.stdout.strip().splitlines()
    return output.stdout

def sha(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f,"sha256").hexdigest()

check("rustc","rustc","--version")
check("lean","lean","--version")
check("format","cargo","fmt","--check")
check("clippy","cargo","clippy","--locked","--tests","--","-D","warnings")
check("extraction",sys.executable,"proofs/extract.py")
check("smt",sys.executable,"proofs/check.py")
check("publication",sys.executable,"proofs/model.py")
tests = check("properties","cargo","test","--locked","--lib","--","--test-threads=1")
for name in ("arbitrary_splits","lane_roundtrip","malformed_frames_do_not_escape_bounds"):
    if f"test xet::properties::{name} ... ok" not in tests:
        raise SystemExit(f"property did not run: {name}")
for name in ("saturated_lengths_and_cutoffs","raw_then_back_reference_obeys_block_dictionary"):
    if f"test xet::wire_checks::{name} ... ok" not in tests:
        raise SystemExit(f"wire test did not run: {name}")
with tempfile.TemporaryDirectory() as out:
    check("hegel-sdk","cargo","test","--locked","--lib","arbitrary_splits",ANTITHESIS_OUTPUT_DIR=out)
    events=[json.loads(line)["antithesis_assert"] for line in (Path(out)/"sdk.jsonl").read_text().splitlines()]
    if not any(e["hit"] and e["condition"] and e["location"]["function"]=="arbitrary_splits"
               for e in events) or any(e["hit"] and not e["condition"] for e in events):
        raise SystemExit("expected an Antithesis SDK property hit")
    checks["hegel-sdk"]=events
if "test xet::decoder_checks::independent_guards ... ok" not in tests:
    raise SystemExit("missing checksum and size controls")
tree = check("release-dependencies","cargo","tree","--locked","--target","wasm32-unknown-unknown",
             "--edges","normal","--prefix","none")
if any(line.startswith("lz4_flex ") for line in tree.splitlines()):
    raise SystemExit("independent test decoder included in production")
check("build","sh","build.sh")
diff = json.loads(check("liblz4",sys.executable,"tests/xet-wire.py"))
if (diff["accepted"],diff["rejected"]) != (180,1170) or diff["wasm"] != sha("build/iotadb_lorelake_edge.wasm"):
    raise SystemExit("incomplete external frame corpus or wrong Wasm")
os.environ.pop("MINIFLARE_WORKERD_PATH",None)
for runtime, binary in [("stock","node_modules/@cloudflare/workerd-linux-64/bin/workerd"),
                        ("opencompute",os.environ["OPENCOMPUTE_WORKERD"])]:
    check(runtime, binary, "--version")
    check(runtime+"-aba","node","tests/aba.mjs",MINIFLARE_WORKERD_PATH=str(Path(binary).resolve()))
    check(runtime+"-git",sys.executable,"tests/git-smart.py",
          MINIFLARE_WORKERD_PATH=str(Path(binary).resolve()))
    check(runtime+"-pool",sys.executable,"tests/xet-contract.py",TEST_DEDUP="shared",
          HF_HOME=tempfile.mkdtemp(),MINIFLARE_WORKERD_PATH=str(Path(binary).resolve()))
    check(runtime+"-frames",sys.executable,"tests/xet-contract.py",
          MINIFLARE_WORKERD_PATH=str(Path(binary).resolve()))
paths = ["Cargo.toml","Cargo.lock","package-lock.json","build.sh","worker.mjs",
         "build/iotadb_lorelake_edge.wasm","../../src/lore_wire.rs","../../proofs/PINS",
         "tests/xet-wire.py","tests/aba.mjs","tests/git-smart.py","gateway.mjs","tests/native-product.mjs","tests/xet-contract.py","tests/artifact-server.mjs",
         "proofs/extract/Cargo.toml","proofs/extract/Cargo.lock"]
for pattern in ("src/*.rs","proofs/*.py","proofs/*.lean","proofs/*.smt2","proofs/XetHub.*"):
    paths.extend(str(p.relative_to(root)) for p in root.glob(pattern))
print(json.dumps({"checks":checks,"sha256":{p:sha(p) for p in sorted(paths)},
                  "tlc_jar_sha256":sha(os.environ["TLA2TOOLS"])},indent=2))
