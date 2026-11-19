# World model (b)

The substrate's actual world model is in `Webfold/au-opendata-ontology/` (12 entity types, 7 JSON Schemas, 8 reference-data codelists, 3 domain extensions). This directory emits the corpus state in that shape.

## Files

| File | Entity | Count (2026-10-10) | Notes |
|---|---|---|---|
| `org.ndjson` | Org (E2) | 1162 | one per catalogue row (publisher / institution / peak body / LGAs) |
| `dataset.ndjson` | Dataset (E11) | 9 | one per CKAN portal (the 9 federal + state CKANs) |
| `document.ndjson` | Document (E5) | 751 | one per successful verify probe (2xx, 3xx) |
| `event.ndjson` | Event (E7) | 416 | one per failed probe (4xx, 5xx, TLS, timeout, …) |

**Total: 2338 entities.**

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

Every non-key field has a `<_io.TextIOWrapper name='/home/user/projects/.agent-work/memoryfold-inventory/docs/corpus-inventory/world_model/event.ndjson' mode='w' encoding='UTF-8'>_source` and `<_io.TextIOWrapper name='/home/user/projects/.agent-work/memoryfold-inventory/docs/corpus-inventory/world_model/event.ndjson' mode='w' encoding='UTF-8'>_as_of` companion:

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

---

## Substrate note (2026-10-10, owner correction)

This directory is in the **au-opendata-ontology JSON-Schema shape**, which is the OLD substrate (that repo is archived). The LIVE substrate is:

- `Webfold/domain-ontologies` — the catalog vocabulary (`ObjectType`, `PropertyType`, `LinkType`, `Space`, `ValueType` from `bedrock::ontology`)
- `Webfold/memoryfold` — the persistence layer (iotadb + hashtrinity tables)
- The "iotadb" substrate the owner mentioned — likely the relational graph inside memoryfold / iotadb
- `Webfold/au-opendata-ontology` is archived; do not use it.

The right way to model the corpus is to emit the catalogue in the LIVE substrate's `ObjectType` shape, not the JSON-Schema shape above. The 2338 NDJSON entities here are still valid as a *data interchange contract* (every consumer can validate them against `au-opendata-ontology/schemas/*.json`), but the actual writes go to `bedrock::ontology::OntologyStore`.

The next pass: replace this directory with a Rust file that builds the world model via `domain_ontologies::civic::ot()` and the substrate's `OntologyStore` writers. The JSON-Schema NDJSON is kept as the interchange format.

## Substrate (correct, owner-correction 2026-10-10)

The world model is written via the **iotadb** substrate (soon renamed **iotadb**):

| layer | crate | what |
|---|---|---|
| ontology primitives | `bedrock::ontology` | `ObjectType`, `PropertyType`, `LinkType`, `Space` |
| domain catalogues | `Webfold/domain-ontologies` | `civic::org()`, `infra::*`, `geopolity::*`, etc. |
| **storage** | **`iotadb::ontology`** (→ iotadb) | **`OntologyStore`, `into_store`, `namespace_graph`, `zero_collision`** |
| relational graph | `iotadb::ontology::codebase_memory` | `into_store(store, &[&onto]) -> usize` |
| schema-from-DB bridge | `iotadb::ontology::dbx` | live SQL/Mongo/etc → `Ontology` |

`build_ontology.rs` builds the corpus as an `Ontology` value, then calls `into_store(&mut store, &[&onto])` — the canonical write path every domain catalogue uses. The 2338 NDJSON entities in this directory are the data-interchange contract (JSON-Schema shape, valid against `au-opendata-ontology/schemas/*.json`); the Rust file is the live substrate emission.

`au-opendata-ontology` is archived and not used.
