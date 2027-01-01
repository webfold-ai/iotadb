"""Re-extract the production Rust guards, compare bytes, check Lean and audit axioms."""
from pathlib import Path
import hashlib
import os
import tarfile
import re
import subprocess
import tempfile

here = Path(__file__).resolve().parent
repo = here.parents[2]
tools = Path(os.environ.get("IOTADB_AENEAS_HOME",repo/".box/aeneas")).resolve()
pins = dict(line.split("=",1) for line in (repo/"proofs/PINS").read_text().splitlines()
            if line and not line.startswith("#") and "=" in line)
def run(*args, cwd=here):
    return subprocess.check_output(args,cwd=cwd,text=True)

archive = tools.with_suffix(".tar.gz")
with archive.open("rb") as f:
    if hashlib.file_digest(f,"sha256").hexdigest() != pins["AENEAS_ARCHIVE_SHA256"]:
        raise SystemExit("unrecognized Aeneas archive")
with tarfile.open(archive,"r|gz") as tar:
    remaining = {"charon","charon-driver","aeneas"}
    for member in tar:
        if member.name in remaining:
            expected = hashlib.sha256(tar.extractfile(member).read()).digest()
            with (tools/member.name).open("rb") as f:
                if hashlib.file_digest(f,"sha256").digest() != expected:
                    raise SystemExit(f"executable differs from release: {member.name}")
            remaining.remove(member.name)
    if remaining:
        raise SystemExit(f"missing release executables: {remaining}")
if pins["CHARON_COMMIT"] not in run(tools/"charon","version"):
    raise SystemExit("wrong Charon revision")
if run(tools/"charon","toolchain-version").strip() != pins["RUST_TOOLCHAIN"]:
    raise SystemExit("wrong extraction toolchain")
if "version "+pins["LEAN_TOOLCHAIN"].split(":v")[1]+"," not in run("lean","--version"):
    raise SystemExit("wrong Lean version")
with tempfile.TemporaryDirectory() as tmp:
    llbc = Path(tmp)/"XetBounds.llbc"
    run(tools/"charon","cargo","--preset","aeneas","--dest-file",llbc,cwd=here/"extract")
    run(tools/"aeneas","-backend","lean","-dest",tmp,"-no-progress-bar",llbc)
    source = (Path(tmp)/"XetBounds.lean").read_bytes()
    if source != (here/"XetBounds.lean").read_bytes():
        raise SystemExit("Xet guard extraction drift")
    # Check the exact generated file, including the pinned Aeneas import.
    defs = source.decode()
    backend = tools/"backends/lean"
    env = dict(os.environ, LEAN_PATH=run("lake","env","printenv","LEAN_PATH",cwd=backend).strip())
    base = defs + "\n" + (here/"Laws.lean").read_text()
    checksums = (here/"Checksums.lean").read_text()
    wire = (here/"Wire.lean").read_text()
    script = "\n".join([base,checksums,wire,(here/"Complete.lean").read_text()])
    vector = (here/"ChecksumVector.lean").read_text()
    if re.search(r"\b(sorry|admit|axiom|native_decide|bv_decide|implemented_by|ofReduceBool)\b",script+"\n"+vector):
        raise SystemExit("forbidden proof shortcut")
    target = Path(tmp)/"Check.lean"
    target.write_text(script)
    result = subprocess.run(["lean",target],text=True,env=env,stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
    print(result.stdout,end="")
    result.check_returncode()
    names = {"frameExact","chunkBound","deferExact","fullChunk","completeExact","laneExact","laneInverse","laneInjective","blockFits","terminalExact","matchExact","regroupExact","literalExact","replayExact",
             "lengthSound","tokenSound","descriptorSound","wordExact","compressedSound",
             "blocksSound","parseSound","frameSound","digestExact","blockExact",
             "envelopeSound","envelopeComplete","verifiedSound","lengthComplete","tokenComplete",
             "compressedComplete","descriptorComplete","blocksComplete","parseComplete","parseIff"}
    for name in names:
        prefix = f"'xet_bounds.{name}' "
        line, = [s[len(prefix):] for s in result.stdout.splitlines() if s.startswith(prefix)]
        if line == "does not depend on any axioms":
            continue
        match = re.fullmatch(r"depends on axioms: \[(.+)\]",line)
        if not match or set(match[1].split(", ")) - {"propext","Classical.choice","Quot.sound"}:
            raise SystemExit(f"unexpected axioms for {name}: {line}")

    # Negative controls must fail a proof, not parsing or tool startup.
    for original, mutant, label in [
        ("let i10 ← base + distance", "let i10 ← base + base", "unchecked backward distance"),
        ("ok (high = 0#usize)", "ok true", "ignored upper size word"),
        ("let h2 ← lift (core.num.U32.wrapping_mul i3 3266489917#u32)",
         "let h2 ← lift (core.num.U32.wrapping_mul i3 3266489916#u32)", "wrong checksum multiplier"),
        ("let i ← pos - distance", "let i ← pos - pos", "wrong match source"),
        ("ok (encoded = decoded)", "ok true", "raw length mismatch"),
        ("if pos >= 8192#usize", "if pos >= 8191#usize", "short nonfinal chunk"),
    ]:
        if defs.count(original) != 1:
            raise SystemExit(f"mutation target changed: {label}")
        # Compile the relevant proof prefix for each independent mutation.
        suite = base
        if label == "unchecked backward distance":
            suite += "\n" + wire.split("#print axioms tokenSound")[0] + "\nend xet_bounds\n"
        elif label == "wrong checksum multiplier":
            # A symbolic mismatch may exhaust definitional equality recursion.
            # Check the same concrete vector with both extracted definitions.
            suite = defs + "\n" + vector
            target.write_text(suite)
            subprocess.run(["lean",target],text=True,env=env,check=True)
        target.write_text(suite.replace(defs,defs.replace(original,mutant)))
        failed = subprocess.run(["lean",target],text=True,env=env,stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
        errors = ("omega could not prove","scalar_tac failed","unsolved goals")
        if label == "wrong checksum multiplier":
            errors = ("decide` proved that the proposition",)
        if not failed.returncode or not any(x in failed.stdout for x in errors):
            raise SystemExit(f"missing expected proof failure: {label}\n{failed.stdout}")
        print("Lean rejected",label)
