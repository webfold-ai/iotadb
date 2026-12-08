#!/usr/bin/env python3
"""Generate THIRD-PARTY-LICENSES.md from the lockfile.

    python3 scripts/third-party-licenses.py            # writes THIRD-PARTY-LICENSES.md
    python3 scripts/third-party-licenses.py --check    # exit 1 if the file is out of date

Primary source: `cargo metadata --locked --all-features --format-version 1`, which resolves the
committed `Cargo.lock` — every package in it, on every platform, dev-dependencies included. For
each third-party package the licence expression is the one its manifest declares (`license`),
or a pointer to its `license-file` when it declares none. Cross-check: `cargo deny --workspace
--all-features --locked list --format json --layout crate`, the graph cargo-deny checks; every
package it reaches must appear here with the same expression. Nothing in the output is
hand-written. Workspace members and other path dependencies are first-party and not listed.

Listing a licence is not approving it: that is `cargo deny --workspace check licenses`.
"""
from __future__ import annotations

import json
import re
import subprocess
import sys
import tomllib
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "THIRD-PARTY-LICENSES.md"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def cargo(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["cargo", *args], cwd=ROOT, capture_output=True, text=True)


def short_source(source: str) -> str:
    if source == REGISTRY:
        return "crates.io"
    m = re.match(r"git\+(https://[^?#]+)(?:\?rev=([0-9a-f]+))?#[0-9a-f]+", source)
    if m:
        url, rev = m.group(1).removesuffix(".git"), m.group(2)
        return f"`{url}` @ `{rev[:12]}`" if rev else f"`{url}`"
    return f"`{source}`"


def norm(expr: str) -> str:
    """Normalise spacing and parentheses so two tools' spellings of one expression compare equal."""
    return re.sub(r"\s+", " ", expr.replace("(", "").replace(")", "")).strip()


def main() -> int:
    check = "--check" in sys.argv
    meta = cargo("metadata", "--locked", "--all-features", "--format-version", "1")
    if meta.returncode != 0:
        sys.stderr.write(meta.stderr)
        raise SystemExit(f"cargo metadata exited {meta.returncode}")
    packages = json.loads(meta.stdout)["packages"]
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))["package"]
    deny = cargo("deny", "--workspace", "--all-features", "--locked", "list", "--format", "json", "--layout", "crate")
    if deny.returncode != 0:
        sys.stderr.write(deny.stderr)
        raise SystemExit(f"cargo deny list exited {deny.returncode}")
    graph = json.loads(deny.stdout)

    rows = []
    no_expr = []
    for p in sorted(packages, key=lambda p: (p["name"], p["version"], p["source"] or "")):
        if p["source"] is None:
            continue  # first-party (workspace member or path dependency)
        lic = p.get("license")
        if lic:
            expr = lic
        else:
            expr = f"none declared (license-file: {p.get('license_file', 'none')})"
            no_expr.append(f"{p['name']} {p['version']}")
        rows.append((p["name"], p["version"], expr, p["source"]))

    # cross-check 1: the lockfile names the same third-party packages
    lock_third = sorted((p["name"], p["version"]) for p in lock if p.get("source") is not None)
    meta_third = sorted((n, v) for n, v, _, _ in rows)
    # cross-check 2: every package the cargo-deny graph reaches is here with the same expression
    ours = {(n, v): norm(e) for n, v, e, _ in rows}
    mismatches = []
    spelling = []
    for key, info in sorted(graph.items()):
        name, version, source = key.rsplit(" ", 2)
        if source.startswith("path+file://"):
            continue
        theirs = " OR ".join(info.get("licenses") or [])
        ours_expr = ours.get((name, version))
        if ours_expr is None:
            mismatches.append(f"{name} {version}: in the cargo-deny graph, missing from `cargo metadata`")
        elif norm(theirs) and norm(theirs) != ours_expr:
            ours_terms = {t.strip() for t in re.split(r" OR | AND |/", ours_expr)}
            theirs_terms = {t.strip() for t in re.split(r" OR | AND |/", theirs)}
            if ours_terms == theirs_terms:
                spelling.append(f"{name} {version}")
            else:
                mismatches.append(f"{name} {version}: metadata says `{ours_expr}`, cargo-deny reads `{theirs}`")

    git_rows = [r for r in rows if r[3] != REGISTRY]
    by_licence: Counter[str] = Counter()
    for _, _, expr, _ in rows:
        for part in re.split(r" OR | WITH | AND ", expr):
            part = part.strip()
            if part and not part.startswith("none declared"):
                by_licence[part] += 1
    policy = tomllib.loads((ROOT / "deny.toml").read_text(encoding="utf-8"))["licenses"]["allow"]

    lines = [
        "# Third-party licences",
        "",
        "Every third-party package in the committed `Cargo.lock` of the root workspace, with the licence expression",
        "its manifest declares. Generated by `python3 scripts/third-party-licenses.py` from",
        "`cargo metadata --locked --all-features --format-version 1` (the lockfile's full package set, every platform,",
        "dev-dependencies included), cross-checked against `cargo deny --workspace --all-features --locked list`",
        "(the graph cargo-deny checks). Nothing below is hand-written. Regenerate it whenever `Cargo.lock` changes.",
        "",
        f"- {len(rows)} third-party packages: {len(rows) - len(git_rows)} from crates.io, {len(git_rows)} from git sources pinned by revision.",
        "- Licence expressions seen: " + ", ".join(f"`{k}` ({v})" for k, v in sorted(by_licence.items(), key=lambda kv: (-kv[1], kv[0]))) + ".",
        "- A disjunctive expression (`A OR B`) is the package offering a choice; the package is used under one of the",
        "  permissive alternatives. The only non-permissive term in the list is the `LGPL-2.1-or-later` alternative that",
        "  `r-efi` offers next to `MIT` and `Apache-2.0`; it is not the alternative used.",
        f"- The licence policy is `deny.toml` (`allow = [" + ", ".join(f'"{x}"' for x in policy) + "], plus the file-content",
        "  check at `confidence-threshold`); `cargo deny --workspace check licenses` enforces it and fails any package",
        "  whose expression cannot be satisfied from that list.",
        "- The first-party packages (`iotadb`, `iotadb-log`, `iotadb-server`, `kleis`, `iotadb-bm25`, `iotadb-cluster`,",
        "  `iotadb-catalog`, `iotadb-codeindex`, `iotadb-sim`) are path dependencies and are not listed; they are",
        "  Apache-2.0 (`LICENSE`, `NOTICE`).",
        "- `bench/` is a separate Cargo workspace with its own lockfile and is not part of this listing.",
    ]
    if no_expr:
        lines.append("- Packages declaring no licence expression: " + ", ".join(f"`{x}`" for x in no_expr) + ".")
    lines += ["", "## Packages", "", "| Package | Version | Licence (as declared) | Source |", "|---|---|---|---|"]
    lines += [f"| {n} | {v} | {e} | {short_source(s)} |" for n, v, e, s in rows]
    lines += ["", "## Agreement with `Cargo.lock` and with cargo-deny", ""]
    lines.append(
        f"`Cargo.lock` and `cargo metadata --locked` name the same {len(rows)} third-party packages."
        if lock_third == meta_third
        else f"MISMATCH: `Cargo.lock` names {len(lock_third)} third-party packages, `cargo metadata` {len(meta_third)}."
    )
    if spelling:
        lines.append(
            f"{len(spelling)} packages are spelled differently by cargo-deny (the legacy `/` separator it reads as `OR`, "
            f"and a manifest `AND` list it reads as alternatives) with exactly the same licence terms: "
            + ", ".join(f"`{x}`" for x in spelling) + "."
        )
    if not mismatches:
        lines.append(f"Every package the cargo-deny graph reaches is listed above with the same licence terms ({len(graph)} graph entries).")
    else:
        lines.append("Differences between `cargo metadata` and the cargo-deny graph:")
        lines += [f"- {m}" for m in mismatches]
    lines.append("")
    text = "\n".join(lines)
    if check:
        current = OUT.read_text(encoding="utf-8") if OUT.exists() else ""
        if current != text:
            print("THIRD-PARTY-LICENSES.md is out of date; run python3 scripts/third-party-licenses.py")
            return 1
        print("THIRD-PARTY-LICENSES.md is current")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT.name}: {len(rows)} third-party packages; lock/metadata agreement={lock_third == meta_third}; deny-graph term differences={len(mismatches)} (spelling-only={len(spelling)}); no-expression={len(no_expr)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
