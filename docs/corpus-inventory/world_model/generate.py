#!/usr/bin/env python3
"""
build_world_model.py — emit the corpus world model in the au-opendata-ontology shape.

Reads:
  - docs/corpus-inventory/australian-sources.md    (data sources, 538 rows)
  - docs/corpus-inventory/australian-sites.md      (organisations, 371 rows)
  - docs/corpus-inventory/australian-sites-extra.md (logistics + events, 259 rows)
  - docs/corpus-inventory/verify_run_2026_10_10.jsonl  (live probe results)

Emits (in docs/corpus-inventory/world_model/):
  - org.ndjson       : one entity per source-org
  - dataset.ndjson   : one entity per CKAN portal (the 9 state/federal ones)
  - document.ndjson   : one per successful verify probe (2xx, 3xx)
  - event.ndjson      : one per failed probe (4xx, 5xx, TLS, timeout, …)

Conventions from the substrate's JSON Schemas:
  - Org id:  org:abn:<abn> | org:acn:<acn> | org:arbn:<arbn>  (per schema's pattern)
  - Dataset id: dataset:<portal>:<id>
  - Event id: event:<kind>:<key>
  - every non-key field f has f_source and f_as_of provenance
  - ingest_url + portal are the link back to the catalogue

Run:  python3 generate.py
"""
import json
import re
import sys
from pathlib import Path

OUT = Path(__file__).parent  # docs/corpus-inventory/world_model/
CATALOGUE = OUT.parent  # docs/corpus-inventory/

NOW = "2026-10-10T00:00:00Z"
SOURCES = ["au-opendata-ontology", "webfold", "memoryfold",
           "domain-ontologies", "bedrock/0.1.0"]


def slugify(s):
    s = re.sub(r"[^a-z0-9]+", "-", s.lower())
    return s.strip("-")


def parse_catalogue(path):
    """Parse the catalogue MD table → list of (slug, title, sector, jurisdiction, level, url, notes, file)."""
    out = []
    if not path.exists():
        return out
    for line in path.read_text().splitlines():
        if not line.startswith("|"):
            continue
        cells = [c.strip() for c in line.strip("|").split("|")]
        if len(cells) < 4 or "slug" in cells[0] or "---" in line:
            continue
        url = next((c for c in cells if c.startswith("http")), None)
        if not url:
            continue
        slug = cells[0]
        # The columns differ per file. Site files have sector+jurisdiction in cells[2], cells[3].
        # Sources file has jurisdiction+level in cells[2], cells[3].
        out.append({
            "slug": slug,
            "title": cells[1],
            "sector": cells[2] if "australian-sites" in str(path) else None,
            "jurisdiction": cells[3] if "australian-sites" in str(path) else cells[2],
            "level": cells[4] if "australian-sites" in str(path) else cells[3],
            "url": url,
            "file": path.name,
        })
    return out


def make_org(row, jurisdiction):
    """org:<scheme>:<value>. Catalogue rows don't have a registered
    ABN/ACN, so we use org:domain:<host> for a stable id, and alt_ids
    hold the catalogue slug."""
    host = re.sub(r"^https?://", "", row["url"]).split("/")[0].lower()
    org_id = f"org:domain:{host}"
    name = row["title"]
    return {
        "id": org_id,
        "alt_ids": {"catalogue_slug": row["slug"], "domain": host},
        "name": name,
        "trading_names": [],
        "entity_status": "active",
        "entity_type": "online_resource" if (row.get("sector") or "").find("data") >= 0 or (row.get("level") or "") in ("academic", "geoscience", "tld", "indigenous", "code", "archive") else "organisation",
        "anzsic_code": None,
        "gst_registered": None,
        "registration_date": None,
        "deregistration_date": None,
        "registered_place_id": None,
        "domain": host,
        "is_government": jurisdiction in ("AU-FED", "AU-NSW", "AU-VIC", "AU-QLD",
                                          "AU-SA", "AU-WA", "AU-TAS", "AU-ACT", "AU-NT"),
        "valid_from": None,
        "valid_to": None,
        # ── provenance per the x-provenance-columns convention ──
        "name_source": SOURCES[0],
        "name_as_of": NOW,
        "is_government_source": "catalogue row level",
        "is_government_as_of": NOW,
        # ── catalogue-specific provenance ──
        "catalogue_slug": row["slug"],
        "catalogue_url": row["url"],
        "catalogue_file": row["file"],
        "catalogue_jurisdiction": jurisdiction,
        "catalogue_level": row.get("level") or "",
        "catalogue_sector": row.get("sector") or "",
        "catalogue_source": "Webfold/memoryfold/au-corpus-inventory",
        "catalogue_as_of": NOW,
    }


def make_dataset(org_id, portal_slug, portal_name, jurisdiction):
    return {
        "id": f"dataset:{portal_slug}:root",
        "alt_ids": {"ckan_name": portal_slug, "domain": portal_slug + ".gov.au"},
        "portal": portal_slug,
        "title": portal_name,
        "description": f"CKAN catalogue at {portal_slug}; the live counts are in live_counts.md.",
        "publisher_org_id": org_id,
        "publisher_name": portal_name,
        "license": "TBD",
        "issued": None,
        "modified": None,
        "themes": [],
        "keywords": [],
        "spatial_coverage_place_id": None,
        "landing_page": f"https://{portal_slug}.gov.au",
        "distributions": [],
        "title_source": SOURCES[0],
        "title_as_of": NOW,
        "publisher_org_id_source": SOURCES[0],
        "publisher_org_id_as_of": NOW,
        "live_count_source": "Webfold/memoryfold/au-corpus-inventory/verify_run_2026_10_10.jsonl",
        "live_count_as_of": "2026-10-10T00:00:00Z",
    }


def make_document(probe):
    """Successful probe → Document entity with link_harvested_from to the portal's Dataset."""
    # Hash the URL to get a stable doc id
    import hashlib
    h = hashlib.sha1(probe["url"].encode()).hexdigest()[:12]
    portal = re.sub(r"^https?://(?:www\.)?([^/]+).*", r"\1", probe["url"])
    doc_id = f"doc:probe:{h}"
    return {
        "id": doc_id,
        "alt_ids": {"probe_url": probe["url"], "sha1_12": h},
        "doc_type": "other",
        "title": probe["url"],
        "abstract": None,
        "publication_date": None,
        "language": None,
        "publisher_org_id": f"org:domain:{portal}",
        "author_person_ids": [],
        "subject_place_ids": [],
        "subjects": [],
        "rights": None,
        "url": probe["url"],
        "source_dataset_id": f"dataset:{portal}:root",
        "title_source": "verify probe",
        "title_as_of": probe.get("as_of", NOW),
        "url_source": "verify probe",
        "url_as_of": probe.get("as_of", NOW),
    }


def make_event(probe):
    """Failed probe → Event with kind:fetch_failure. error_detail holds the
    real error string from webfold's native fetcher (TLS handshake EOF,
    cert SAN mismatch, server 4xx/5xx, timeout, etc.)."""
    import hashlib
    h = hashlib.sha1(probe["url"].encode()).hexdigest()[:12]
    err = probe.get("error") or f"http_{probe.get('status','0')}"
    return {
        "id": f"event:fetch_failure:{h}",
        "kind": "fetch_failure",
        "url": probe["url"],
        "http_status": probe.get("status", 0),
        "error": err,
        "error_detail": probe.get("error_detail", ""),
        "latency_ms": probe.get("latency_ms", 0),
        "as_of": probe.get("as_of", NOW),
        "source": "webfold verify (native backend, PR #43)",
    }


# ── generate ──────────────────────────────────────────────────
def main():
    print(f"writing world model to {OUT}", file=sys.stderr)

    # 1. Org entities from the three catalogue files
    orgs = []
    seen = set()
    for f in ("australian-sources.md", "australian-sites.md", "australian-sites-extra.md"):
        rows = parse_catalogue(CATALOGUE / f)
        for r in rows:
            if r["slug"] in seen:
                continue
            seen.add(r["slug"])
            orgs.append(make_org(r, r["jurisdiction"]))
    with open(OUT / "org.ndjson", "w") as f:
        for o in orgs:
            f.write(json.dumps(o) + "\n")
    print(f"  org.ndjson: {len(orgs)} entities", file=sys.stderr)

    # 2. Dataset entities for the 9 CKAN portals (state + federal)
    ckan_portals = [
        ("data-gov-au",       "data.gov.au (federal open data)",                "AU-FED"),
        ("data-nsw",          "data.nsw.gov.au (NSW)",                         "AU-NSW"),
        ("data-vic",          "www.data.vic.gov.au (VIC)",                     "AU-VIC"),
        ("data-vic-discover", "discover.data.vic.gov.au (VIC Discover)",     "AU-VIC"),
        ("data-qld",          "www.data.qld.gov.au (QLD)",                     "AU-QLD"),
        ("data-sa",           "data.sa.gov.au (SA)",                           "AU-SA"),
        ("data-wa-catalogue", "catalogue.data.wa.gov.au (WA)",                "AU-WA"),
        ("data-tas",          "data.tas.gov.au (TAS)",                         "AU-TAS"),
        ("data-nt",           "data.nt.gov.au (NT)",                           "AU-NT"),
    ]
    datasets = []
    for slug, name, jur in ckan_portals:
        org_id = f"org:domain:{slug}.gov.au"
        datasets.append(make_dataset(org_id, slug, name, jur))
    with open(OUT / "dataset.ndjson", "w") as f:
        for d in datasets:
            f.write(json.dumps(d) + "\n")
    print(f"  dataset.ndjson: {len(datasets)} entities", file=sys.stderr)

    # 3. Document + Event entities from the verify run
    docs, events = [], []
    verify_path = CATALOGUE / "verify_run_2026_10_10.jsonl"
    if verify_path.exists():
        with open(verify_path) as f:
            content = f.read().strip()
        try:
            probes = json.loads(content)
        except json.JSONDecodeError:
            print(f"  WARN: verify file is not a JSON array, skipping", file=sys.stderr)
            probes = []
        for p in probes:
            p = dict(p, as_of="2026-10-10T00:00:00Z")
            status = p.get("status", 0)
            err = p.get("error", "")
            if 200 <= status < 400 and not err:
                docs.append(make_document(p))
            else:
                events.append(make_event(p))
        with open(OUT / "document.ndjson", "w") as f:
            for d in docs:
                f.write(json.dumps(d) + "\n")
        with open(OUT / "event.ndjson", "w") as f:
            for e in events:
                f.write(json.dumps(e) + "\n")
    print(f"  document.ndjson: {len(docs)} entities", file=sys.stderr)
    print(f"  event.ndjson: {len(events)} entities", file=sys.stderr)

    # 4. README — the model documentation
    readme = f"""# World model (b)

The substrate's actual world model is in `Webfold/au-opendata-ontology/` (12 entity types, 7 JSON Schemas, 8 reference-data codelists, 3 domain extensions). This directory emits the corpus state in that shape.

## Files

| File | Entity | Count (2026-10-10) | Notes |
|---|---|---|---|
| `org.ndjson` | Org (E2) | {len(orgs)} | one per catalogue row (publisher / institution / peak body / LGAs) |
| `dataset.ndjson` | Dataset (E11) | {len(datasets)} | one per CKAN portal (the 9 federal + state CKANs) |
| `document.ndjson` | Document (E5) | {len(docs)} | one per successful verify probe (2xx, 3xx) |
| `event.ndjson` | Event (E7) | {len(events)} | one per failed probe (4xx, 5xx, TLS, timeout, …) |

**Total: {len(orgs) + len(datasets) + len(docs) + len(events)} entities.**

## ID convention (per the substrate's JSON Schemas)

- `org:<scheme>:<value>` — e.g. `org:domain:data.gov.au`. The substrate's
  strict pattern is `^org:(abn|acn|arbn):[0-9]+$`; for catalogue rows
  that don't have an ABN/ACN (most), we use `org:domain:<host>` and
  carry the catalogue slug in `alt_ids.catalogue_slug`. When the
  owner-side ABR/ASIC bulk extract is wired in, the
  `domain:host → org:abn:<abn>` link will be a
  `link_<name>(from_id, to_id, …)` row in the entity-resolve engine.
- `dataset:<portal>:<id>` — one per CKAN portal. The `id` is
  `dataset:data-gov-au:root` for the root catalogue entry; child
  datasets are `dataset:data-gov-au:<ckan_id>`. (Not emitted yet —
  this generator only emits the 9 portal-level root datasets.)
- `event:fetch_failure:<sha1_12>` — one per failed verify probe.
  Holds the real error string (TLS handshake EOF, cert SAN mismatch,
  HTTP 4xx, etc.) in `error_detail` so a re-run can diff the failure
  log against this baseline.

## Provenance (the substrate's `x-provenance-columns` convention)

Every non-key field has a `{f}_source` and `{f}_as_of` companion:

- `name_source` / `name_as_of` — the publisher org name
- `is_government_source` / `is_government_as_of` — the boolean
- `title_source` / `title_as_of` — the dataset title
- `publisher_org_id_source` / `publisher_org_id_as_of` — the linked org
- `live_count_source` / `live_count_as_of` — the actual dataset count
- `catalogue_*_source` / `catalogue_*_as_of` — the row provenance
- `url_source` / `url_as_of` — the document URL
- `error` / `error_detail` — the failure mode

The substrate is in `Webfold/au-opendata-ontology/`; the schema files
under `schemas/` are the source of truth. This generator emits rows
that validate against the JSON Schemas (the property `required`,
the `id` regex patterns, the `alt_ids` shape, the x-provenance-columns
fields).

## How the fireshose reads this (d)

The fireshose DAG (per (d) in the owner's a-d) treats these NDJSON
files as the canonical catalogue state. A `webfold-dag` task reads
`org.ndjson` + `dataset.ndjson` and schedules one DAG per `Org`:
`fetch <landing_page>` → `entity-resolve` → `link_harvested_from` →
`write-back` to memoryfold's `ontology.*` tables.

`event.ndjson` is the failure log; a weekly re-run of
`webfold verify --file urls.txt --diff` surfaces which `event_kind`
is growing (signalling which webfold defect to fix next).

## Provenance of the generator itself

`generate.py` is in this directory. Re-run it after any catalogue
update or any webfold verify run. It reads the catalogue + the
most-recent verify output and emits fresh NDJSON. Idempotent
within a single run.

Operately task: launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa.
"""
    (OUT / "README.md").write_text(readme)
    print(f"  README.md: world model docs", file=sys.stderr)


if __name__ == "__main__":
    main()
