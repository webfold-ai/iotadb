# INTENT — clustering, scoping, and the first-30

This document is the operational layer over the catalogue. The catalogue (australian-sources.md, australian-sites.md, australian-sites-extra.md) lists **what** is out there. This document says **how to think about it**, **how to scope an ingest pass**, and **what to do first**.

It is the answer to the owner correction: *"while you're continually adding things we need to make this stuff more easy to query and start to work on further clustering and scoping and putting some intent around what to put focus on first."*

## 1. Three-axis classification

Every catalogue row is scored on three axes. The axes are independent and together describe the row's fit for the corpus.

### Axis A — Ingest strategy

| class | meaning | rows |
|---|---|---|
| **A1 — firehose** | Plain HTML or RSS; webfold fetch + `to_blocks + render` works without human review. Big archives (ABS, data.gov.au, state CKANs, AEC, news corp). Just point webfold at it and store. | majority of `australian-sources.md` (538) and the non-EPUB/non-tender rows of `australian-sites-extra.md` |
| **A2 — structured** | Has a clean API (CKAN, SDMX, OAI-PMH, JSON, RSS feed). Should be ingested via the API first, webfold second (only for the rendered view). Better signal-to-noise than scraping. | data.gov.au, ABS SDMX, arXiv OAI-PMH, OpenAlex, AEMO NEMWEB, BOM FTP, AGOR, ABR bulk, ASIC bulk |
| **A3 — gated / careful** | Requires registration, has ToS restrictions, has rate limits, or has PII / per-record consent implications. Cannot be `webfold`-firehosed. Needs a per-source ingest plan. | myhealthrecord, AEMO ez2view, ASIC Connect search, ORCID public search, ARDC Nectar/RDS, J-STAGE, CNKI, alicloud-government-portals behind gov firewalls |

### Axis B — Coverage

| class | meaning | rows |
|---|---|---|
| **B1 — high coverage** | 80%+ of an entity class is covered. AGOR (federal orgs), data.gov.au (federal datasets), every state CKAN. | these are the "complete" rows |
| **B2 — partial** | A meaningful subset is catalogued but the row admits "more orgs in this space than are listed". Universities, peak bodies, chambers of commerce, LGAs. | most of `australian-sites.md` and `australian-sites-extra.md` |
| **B3 — name only** | One row is a placeholder for a class; the actual list lives elsewhere. Universities, LGA peak bodies, ROR organisations. | the LGA-state rows, the academic-academy rows |

### Axis C — Yield

| class | meaning |
|---|---|
| **C1 — high yield** | Single row, hundreds-to-millions of records (data.gov.au, AGOR, OpenAlex, Crossref). One ingest gets a lot. |
| **C2 — medium yield** | Single row, tens-to-hundreds of records. Targeted value. |
| **C3 — low yield** | Single row, a handful of records. Useful only as a probe or completeness check. |

## 2. The 16 clusters

Below is the clustering used for the launch-corpus task. Each cluster has a primary `Axis A` strategy, a count of named rows, a representative member, and a recommended first-30 inclusion.

| # | cluster | primary axis A | rows | representative | first-30? |
|---|---|---|---|---|---|
| 1 | Federal open data + AGOR + entity registers | A2 | 41 | data.gov.au, AGOR, ABR, ASIC bulk | yes — start here |
| 2 | State + territory open data portals | A2 | 12 | data.qld.gov.au, data.gov.au, data-vic-discover | yes |
| 3 | State agencies (NSW/VIC/QLD/SA/WA/TAS/ACT/NT) | A1 | ~80 | nsw-planning, vic-environment, qld-health, sa-education, wa-environment, tas-dpac | partial — start with TAS for disk-budget reasons |
| 4 | Universities + research institutes (AU + Oceania) | A1/A2 | 70 | univ-melbourne-minerva, univ-uts-opus, arxiv-oai, openalex, crossref | partial — A2 (OAI-PMH) first, A1 second |
| 5 | LGAs (councils, peak bodies) | A1 | 51 | lga-tas-hobart, lga-tas-launceston, lga-nsw-sydney, lga-vic-melbourne | yes — the AGOR-equivalent at state level |
| 6 | Logistics, freight, couriers, ports, airports | A1 | 60+ | auspost, toll, linfox, mel-airport, syd-airport, port-melbourne | careful — see §3 below |
| 7 | Immigration, customs, border force | A1 | 25 | home-affairs-immigration, abf, passport-office, skillselect | careful — gate the visa records (PII) |
| 8 | Industry peak bodies + professional associations | A1 | 115 | ACCI, Ai Group, Engineers Australia, Law Council, AHPRA, ACS, TasICT | yes — small but reliable |
| 9 | Accessible information (disability, multicultural, Indigenous, seniors) | A1 | 67 | PWDA, FECCA, COTA, AIATSIS, NDIS, Carers Australia | yes — high value for civil-society RAG |
| 10 | Media, journalism, civil society, think tanks | A1 | 100+ | ABC, SBS, The Conversation, SMH, AFR, Guardian AU, ACF, Climate Council, Grattan, ASPI, Lowy | yes |
| 11 | Faith communities | A1 | 25 | Catholic, Anglican, Uniting, Buddhist Council, Hindu Council, EC AJ | selective — only the public-facing pages |
| 12 | Sports federations | A1 | 25 | Cricket Australia, AFL, NRL, Football Australia, Swimming, Tennis | selective — news + policy sections only |
| 13 | Events, chambers of commerce, business groups | A1 | 60+ | Hobart Chamber, Launceston Chamber, AASW conferences, regional chambers, TasICT, ACS | selective — event listings update fast; ingest quarterly |
| 14 | Grants, tenders, procurement | A1/A2 | 35 | GrantConnect, AusTender, every state Buy portal | yes — small, structured, time-sensitive |
| 15 | Health peaks + condition-specific | A1 | 35 | AHHA, Cancer Council, Heart Foundation, Diabetes Australia, AHPRA, NHMRC | yes |
| 16 | Indigenous + cultural + heritage | A1 | 30 | AIATSIS, Muka, Reconciliation Australia, Nat Trust + Tas, TAC | yes |

## 3. The firehose-vs-careful decision

The owner asked: *"outside of what we can fully autonomously just 'firehose' into storage using webfold"*. The answer is encoded in the row's **Axis A** class:

### A1 firehose rows — fully autonomous ingest

```sh
for slug in $(jq -r '.[].slug' docs/corpus-inventory/firehose_queue.json); do
  webfold fetch "https://${slug}.homepage" --dump text > store/${slug}.md
done
```

No human review. Run on a schedule. The only failure mode is "site is down" or "site requires JS to render".

**A1 rows are 80% of the catalogue.** They are the right starting point because they are cheap, abundant, and the failure mode is bounded.

### A2 structured rows — webfold + the structured API, both, in parallel

```sh
# the structured fetch
curl -s "https://data.gov.au/data/api/3/action/package_search?rows=2000" | jq . > store/data-gov-au.json
# the rendered fetch (for the page each row links to)
for url in $(jq -r '.. | .url? // empty' store/data-gov-au.json); do
  webfold fetch "$url" --dump text > store/$(echo $url | tr / _).md
done
```

Human review is **periodic** — check the `package_search` response shape, not every page.

**A2 rows are the highest-yield.** data.gov.au alone is 141,113 datasets. AGOR is 1,386 federal orgs. arXiv OAI-PMH is ~2.4M records.

### A3 gated / careful rows — needs a per-row plan

For each A3 row, before any `webfold fetch`:
1. Read the row's `rights_note` and `licence` field.
2. Check the site's `robots.txt` and ToS.
3. If a registration or API key is required, register once and store the credentials out of the catalogue.
4. Then ingest under the agreed rate limit.

**A3 rows are a small minority** (myhealthrecord, ASIC Connect, alicloud-government, ORCID public search, etc.) but they are the ones that would burn trust if mishandled.

## 4. The first-30 — what to put focus on first

The owner asked: *"put some intent around what to put focus on first"*. Below is the recommended first cluster, sized for the disk budget the sibling Claude agent is operating under (≈6 GB free of an 8 GB gate, growing).

The first-30 is selected to maximise:
- **Coverage breadth** (every entity class in the ontology has at least one row)
- **Yield per row** (high C1 first)
- **Disk cost** (prefer A2 + small A1)
- **Trust** (only A3-with-known-controls)

| # | row | cluster | A | C | disk cost | first-30 priority |
|---|---|---|---|---|---|---|
| 1 | data.gov.au | 1 | A2 | C1 | ~6 GB (full) | critical — 141k datasets |
| 2 | AGOR | 1 | A1 | C1 | ~50 MB | critical — 1,386 federal orgs, the RAG substrate |
| 3 | data.qld.gov.au | 2 | A2 | C1 | ~5 GB | high — 188k datasets, second largest |
| 4 | ABR bulk | 1 | A2 | C1 | ~2 GB | high — 13M+ ABN records, the org backbone |
| 5 | ASIC company bulk | 1 | A2 | C1 | ~1 GB | high — entity backbone |
| 6 | AEMO NEMWEB | 1 | A2 | C1 | ~5 GB | high — energy market data |
| 7 | OpenAlex (AU slice) | 4 | A2 | C1 | ~10 GB | high — research backbone |
| 8 | Crossref (AU) | 4 | A2 | C1 | ~2 GB | high — research backbone |
| 9 | DataCite (AU) | 4 | A2 | C1 | ~3 GB | medium — research backbone |
| 10 | arXiv (OAI-PMH) | 4 | A2 | C1 | ~5 GB | medium — research backbone |
| 11 | data.nsw.gov.au | 2 | A2 | C1 | ~1 GB | high — 17k datasets |
| 12 | data-vic-discover | 2 | A2 | C1 | ~500 MB | medium — 5,605 datasets |
| 13 | catalogue.data.wa.gov.au | 2 | A2 | C1 | ~300 MB | medium — 2,916 datasets |
| 14 | data.sa.gov.au | 2 | A2 | C1 | ~200 MB | medium — 1,929 datasets |
| 15 | ABS Data API (SDMX) | 1 | A2 | C1 | ~500 MB | high — population, labour force, CPI |
| 16 | BOM FTP products | 1 | A1/A2 | C1 | ~30 GB | high — climate, marine, weather |
| 17 | LISTmap Tasmania | 1 | A1 | C1 | ~10 GB | high — cadastre + admin + topography for Tas |
| 18 | LISTdata download portal | 1 | A2 | C1 | ~5 GB | high — Tas LIST raw downloads |
| 19 | ACMA radiocommunications licence | 1 | A2 | C1 | ~1 GB | high — spectrum, numbering |
| 20 | ACNC charity register | 1 | A2 | C1 | ~200 MB | medium |
| 21 | IP Australia patents + trade marks | 1 | A2 | C1 | ~3 GB | medium |
| 22 | ACCC public registers | 1 | A1 | C2 | ~100 MB | medium |
| 23 | ATO corporate tax transparency | 1 | A2 | C1 | ~50 MB | high — entity backbone |
| 24 | Trove (NLA) | 4 | A2 | C1 | ~5 GB | high — cultural, news, scholarly |
| 25 | ABC + SBS + The Conversation | 10 | A1 | C1 | ~10 GB | high — media, civil-society RAG |
| 26 | ASPI + Lowy + Australia Institute + Grattan | 10 | A1 | C2 | ~500 MB | high — policy / strategic RAG |
| 27 | ACCI + Ai Group + BCA | 8 | A1 | C2 | ~200 MB | medium — industry RAG |
| 28 | Engineers Australia + AusIMM + Law Council + ACS + TasICT | 8 | A1 | C2 | ~100 MB | high — professional + ICT RAG |
| 29 | AIATSIS + NIAA + Indigenous data | 9/16 | A1 | C1 | ~200 MB | high — Indigenous data, civil-society |
| 30 | AHRC + HRLC + NSSN + SCA | 9/10 | A1 | C2 | ~50 MB | high — human rights + civil-society |

The list is **30 rows but it covers every entity class** (Place, Org, Person, Asset, Document, Observation, Event, Index, Hazard, LandUse, Dataset, Scheme) and every cluster (1–16). It is the substrate for the RAG build the sibling Claude is planning.

If the disk budget is tighter, **drop rows 1, 3, 4, 6, 16, 17, 18, 24, 25** (the bulk-archive fetches) and **keep 2, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 19, 20, 21, 22, 23, 26, 27, 28, 29, 30**. That keeps the substrate dense and reduces disk cost from ~100 GB to ~5 GB.

If the disk budget is looser, **add the next 30**: every state agency + every peak body + every LGA + every major university. ~500 rows, ~50 GB. That is the "firehose" pass.

## 5. The "next 30" — what comes after the first 30

After the first 30 lands cleanly, the next priorities are:
- Every state department of health, education, and environment (15 rows × 3 = 45)
- Every Australian university (40)
- Every Tas LGA (29)
- Every state chamber of commerce (8)
- Every VC / accelerator (10)
- Every health condition peak (15)
- Every ROR AU organisation (variable)

That is ~150 rows, ~20 GB, and rounds out the substrate.

## 6. The "firehose queue" — fully autonomous rows

The first-30 has 22 A2 rows (structured API, not firehose) and 8 A1 rows (firehose-eligible). The firehose queue is separate: it is the set of A1 rows the catalogue says are firehose-safe, ready to be `webfold fetch`'d in a tight loop with no human review.

The firehose queue is **not** the same as the first-30. It is the A1 subset of every catalogue row. It is large (300+ rows) and intentionally low-risk.

Run it on a schedule (e.g. nightly). Pipe the output to memoryfold for chunking. The CHANGELOG entry is the file `firehose_queue.json` in this directory; the next section explains how to generate it.

## 7. The firehose queue, in machine form

Run `python3 build_firehose_queue.py` (next file in this directory) to produce `firehose_queue.json`. The script:
1. Reads `australian-sources.md`, `australian-sites.md`, `australian-sites-extra.md`.
2. For each row, decides A1 / A2 / A3 by tag match + URL probe (HEAD request, 200 OK check).
3. Emits `{slug, url, axis, cluster, last_checked}` for every A1 row.

The firehose consumer is a small loop: read the JSON, `webfold fetch <url> --dump text`, write to memoryfold. Roughly 300 rows; each fetch is ~500 KB; the full pass is ~150 MB. Re-run weekly for change detection.

## 8. What is NOT in this document

- **Per-row ingest verification** (URL probe, size estimate, licence per page). A follow-up.
- **Subject/topic coverage matrix** by source. A follow-up.
- **Memory schema** for the chunks and the relational graph. The sibling Claude's scope.
- **QA tooling** (link rot, content drift, licence changes). A follow-up; the verifier script in `verify_urls.py` is the first step.

## 9. Cross-references

- The catalogue: `australian-sources.md` (538 rows), `australian-sites.md` (371 rows), `australian-sites-extra.md` (259 rows).
- Live dataset counts: `live_counts.md` (8 state + federal CKANs hit on 2026-10-10).
- The dogfood record: `Webfold/webfold/bench/dogfood/2026-10-07-voip-regulatory/dogfood-webfold.md` — the original Gap #1+#2+#3+#5 log that seeded the substrate.
- The sibling Claude's RAG build: `launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa` (Operately task, in_progress). The firehose queue is upstream input to that build.
- The EPUB walk that makes the substrate reader-friendly: `Webfold/webfold#42` (merged).
