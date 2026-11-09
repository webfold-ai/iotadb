#!/usr/bin/env python3
"""
build_fireshose_queue.py — emit a fireshose DAG queue from the catalogue.

Format: webfold-dag compatible. Each row in the catalogue becomes a
DAG node. The execution model:

  seed (catalogue org row)
    -> fetch landing page
    -> extract (to_blocks + render)
    -> entity-resolve (link to the publisher Org + the parent Dataset)
    -> write-back to memoryfold ontology.* tables

The queue file is JSONL, one task per line. Each task has:
  - id: org:domain:<host>:<kind>:<seq>  (matches the substrate's id pattern)
  - depends_on: list of upstream task ids (catalogue → landing page → link)
  - type: fetch | extract | resolve | write
  - url: the URL the task operates on
  - target_table: ontology.org | ontology.dataset | ontology.document | ontology.event
  - source: catalogue row, with all {f}_source / {f}_as_of provenance

Run:  python3 generate.py [--top N] [--filter kind=fetch] [--out queue.jsonl]

Operately task: launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa.
"""
import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

OUT_DIR = Path(__file__).parent  # docs/corpus-inventory/fireshose/
CATALOGUE = OUT_DIR.parent  # docs/corpus-inventory/
ORG_FILE = CATALOGUE / "world_model" / "org.ndjson"
DATASET_FILE = CATALOGUE / "world_model" / "dataset.ndjson"


def slugify(s):
    return re.sub(r"[^a-z0-9]+", "-", s.lower()).strip("-")


def host_of(url):
    return re.sub(r"^https?://(?:www\.)?", "", url).split("/")[0].lower()


def make_id(prefix, host, kind, seq):
    return f"{prefix}:{host}:{kind}:{seq:04d}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--top", type=int, default=0, help="emit only the first N tasks (0 = all)")
    ap.add_argument("--filter-kind", default="", help="only emit tasks of this kind (fetch|extract|resolve|write)")
    ap.add_argument("--out", default=str(OUT_DIR / "queue.jsonl"))
    args = ap.parse_args()

    # Load the world model
    orgs = [json.loads(l) for l in open(ORG_FILE)]
    datasets = [json.loads(l) for l in open(DATASET_FILE)]
    org_by_id = {o["id"]: o for o in orgs}
    dataset_by_portal = {}
    for d in datasets:
        portal = d["portal"]
        dataset_by_portal[portal] = d

    # 1 task per org (a fetch of the landing page).
    # The actual DAG has 4 stages per org but for the queue file we
    # emit one task per stage with explicit depends_on.
    tasks = []
    for org in orgs:
        org_id = org["id"]
        host = org["alt_ids"].get("domain", "unknown")
        # determine which CKAN portal this org is published through
        portal = next((d["portal"] for d in datasets if d.get("publisher_org_id") == org_id), None)
        url = f"https://{host}"

        # Stage 1: fetch
        t_fetch = {
            "id": make_id("task", host, "fetch", 1),
            "type": "fetch",
            "url": url,
            "target_table": "ontology.document",
            "depends_on": [],
            "source": "Webfold/memoryfold/au-corpus-inventory/fireshose/generate.py",
            "as_of": "2026-10-10T00:00:00Z",
            "params": {
                "method": "native",
                "user_agent": "bedrock/0.1.0",  # the native pinned UA; falls back to the captive curl path with Chrome UA for sites that bot-block
                "max_body_bytes": 1_048_576,
                "follow_redirects": True,
            },
        }
        tasks.append(t_fetch)

        # Stage 2: extract (markdown render)
        t_extract = {
            "id": make_id("task", host, "extract", 2),
            "type": "extract",
            "url": url,
            "target_table": "ontology.document",
            "depends_on": [t_fetch["id"]],
            "source": "Webfold/memoryfold/au-corpus-inventory/fireshose/generate.py",
            "as_of": "2026-10-10T00:00:00Z",
            "params": {
                "render": "markdown",
                "min_words": 50,  # skip empty / SPA shell pages
            },
        }
        tasks.append(t_extract)

        # Stage 3: entity-resolve
        t_resolve = {
            "id": make_id("task", host, "resolve", 3),
            "type": "resolve",
            "url": url,
            "target_table": "ontology.org",
            "depends_on": [t_extract["id"]],
            "source": "Webfold/memoryfold/au-corpus-inventory/fireshose/generate.py",
            "as_of": "2026-10-10T00:00:00Z",
            "params": {
                "org_id": org_id,
                "alt_ids": org["alt_ids"],
            },
        }
        tasks.append(t_resolve)

        # Stage 4: write-back to memoryfold
        t_write = {
            "id": make_id("task", host, "write", 4),
            "type": "write",
            "url": url,
            "target_table": "ontology.org",
            "depends_on": [t_resolve["id"]],
            "source": "Webfold/memoryfold/au-corpus-inventory/fireshose/generate.py",
            "as_of": "2026-10-10T00:00:00Z",
            "params": {
                "store": "memoryfold",
                "table": "ontology.org",
            },
        }
        tasks.append(t_write)

    if args.filter_kind:
        tasks = [t for t in tasks if t["type"] == args.filter_kind]
    if args.top:
        tasks = tasks[: args.top]

    with open(args.out, "w") as f:
        for t in tasks:
            f.write(json.dumps(t) + "\n")

    print(f"wrote {len(tasks)} tasks to {args.out}", file=sys.stderr)
    print(f"  distinct orgs: {len(orgs)}", file=sys.stderr)
    print(f"  total tasks if all 4 stages per org: {len(orgs) * 4}", file=sys.stderr)


if __name__ == "__main__":
    main()
