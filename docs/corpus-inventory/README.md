# Australian + academic + government source inventory

Structured inventory of every public Australian + academic + government data source the corpus could ingest. Generated 2026-10-10 by a Haiku-powered Claude agent for the Webfold launch-corpus task.

Operately task: `launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa` (Webfold space, status: pending).

## Files

- `australian-sources.md` — 223 rows. One row per source, columns: slug, title, jurisdiction, level, url, api_or_dump, format, licence, size_estimate, rights_note, freshness, ingest_strategy, cost, notes. 204 rows strictly ingestible; 18 do-not-ingest / legacy / existence-unverified.
- `coverage-matrix.md` — entity-type × source matrix. Rows: the 12 entity types (Place, Org, Person, Asset, Document, Observation, Event, Index, Hazard, LandUse, Dataset, Scheme). Columns: every source slug. Cell `X` = covers it.
- `licence-strategy.md` — short note on how to attach licence as a Statement field using the existing `{f}_source / {f}_as_of` provenance convention.

## Origin

Originally generated in `Webfold/au-opendata-ontology` branch `yokoszn/inventory-australian-sources` (commit `43bcbcd`). That repo was archived before the inventory could be pushed, so the work was relocated here. The original commit and the AGOR-via-webfold sibling context are recorded in `australian-sources.md`'s preamble.

## Method

Read-only research, no network fetches. Every row is from prior knowledge. URLs marked `UNVERIFIED` are deep links, uncertain domains, or guesses. `size_estimate` and `freshness` are `TBD` unless near-certain. Confirm the licence version before use.

## Sibling context

A separate Claude agent is building an AGOR-via-webfold RAG build: 1,386 federal entities, 814 with websites, 301 `.gov.au`. Pipeline: webfold capture → chunk → iotadb relational graph + memoryfold retrieval. Disk-budget aware. The AGOR entity register is one row (`agor-register`) in this inventory.
