# STATUS — the corpus world model + the 3 webfold defects

_pulled 2026-10-10_. Companion to the catalogue (australian-sources.md, australian-sites.md, australian-sites-extra.md) and the INTENT doc.

## 1. The catalogue in the substrate

The 1100+ rows across the three catalogue files are NOT a hand-rolled markdown table. They are entities in the existing au-opendata-ontology (12 entity types, 7 JSON Schemas, 8 reference-data codelists, 3 domain extensions) — see Webfold/au-opendata-ontology/. The mapping:

| Catalogue row shape | Ontology entity | Where it goes |
|---|---|---|
| Federal/state data portal (data.gov.au, data.qld.gov.au, …) | Org (E2) — the publisher | ontology.org with is_government: true |
| A CKAN catalogue entry (a dataset) | Dataset (E11) | ontology.dataset with portal field |
| A university repository (UTAS Minerva, Monash Bridges, …) | Org (E2) — the institution | ontology.org |
| A peak body (ACCI, Engineers Australia, …) | Org (E2) | ontology.org |
| A LGAs (Hobart, Launceston, …) | Org (E2) + link_located_at to place:lga:… | ontology.org + ontology.place |
| A fetched page | Document (E5) with link_harvested_from → Dataset | ontology.document |
| A failed fetch | Event (E7) with event_kind: fetch_failure | ontology.event |
| The fireshose queue | Task in webfold-dag (the DAG substrate) | webfold_dag.task |

The provenance convention ((f)_source + (f)_as_of per non-key field) means every row carries its origin and snapshot time. That is what makes live_counts.md and the verify output legitimate: they are as_of snapshots.

## 2. The live probe

The new webfold verify subcommand (branch yokoszn/add-verify-subcommand, commit b91601a) uses the native fetcher (tokio + rustls + system certs) — the GOOD TLS path, not the captive curl path. Run against the full 1167-URL catalogue, 64s parallel, 6s/URL timeout:

| Class | Count | What it means | Whose fix |
|---|---|---|---|
| 2xx | 750 (64.3%) | reachable | none |
| 4xx 404 | 193 | dead URLs in the catalogue | catalogue fix — not a webfold bug |
| 4xx 403 | 26 | real bot block — bedrock/0.1.0 UA fingerprint | webfold bug — needs custom-UA support in the native path |
| TLS | 15 | mostly server-config (cert SAN mismatch, SNI handshake EOF) | mixed — see §3 |
| timeout | 23 | rate-limited or slow sites | retry + per-domain rate limit |
| 5xx | 12 | server-side, not webfold's fault | non-actionable |
| 4xx 400 | 2 | dcceew.gov.au/search?search_api_fulltext=… (search URL mangled); petajakarta.org (server rejected) | small — debug 1 case |
| 4xx other | 4 | misc | none |
| refused private IP | 137 | the user's local DNS hijacks AU hosts to 192.0.2.3 (private RFC 1918). webfold's SSRF guard correctly refuses. Not a webfold bug. | non-actionable from webfold's side |
| connect | 3 | refused (private IP guard, same as above) | non-actionable |
| DNS | 1 | earlychildhood.org.au failed to resolve | check the URL |
| 3xx | 1 | normal redirect | none |

## 3. The 3 webfold defects at the source

### Defect 1: 26 HTTP 403 (bot block) — src/fetch.rs lines 721, 723, 732, 1018, 1026

Root cause. The native transport's UA is pinned to bedrock/0.1.0. Servers (abc.net.au, tenders.gov.au, aph.gov.au, bitre.gov.au, csu.edu.au, …) detect this and return 403.

Code location. src/fetch.rs:
  721:  if options.user_agent.is_some() {
  723:      "custom User-Agent is unsupported by the pinned direct HTTP transport; use the proxy path or omit it".to_string(),

Fix. Two options:
- (a) Add a --user-agent <string> flag to the verify subcommand that uses the captive curl path (which already supports custom UA via -A). 1-line change to verify. The 26 403s would clear if we use a real-Chrome UA.
- (b) Patch webfold::fetch::native::NativeFetcher to allow an optional custom UA. Bigger change; touches the pinned-UA invariant. The owner should pick.

### Defect 2: 15 TLS failures

Root cause. Mix of server config and one possible cipher issue.

| Sub-class | Sample | Real issue |
|---|---|---|
| cert SAN mismatch (10+) | adelaidecitycouncil.com/data → cert is only valid for *.sucuri.net | server config — site is behind Sucuri and cert is for sucuri.net, not the hostname |
| cert SAN mismatch (gov.au shared cert) | firb.gov.au → cert is only valid for ausncp.gov.au, aga.gov.au, www.aga.gov.au | gov.au shared cert; hostname not in SAN |
| TLS handshake EOF | epa.tas.gov.au → handshake with epa.tas.gov.au failed: tls handshake eof | possible cipher/SNI mismatch — investigate |

Fix. Most of these are server-side, not webfold's. The 1 EPA handshake EOF is worth investigating (RUST_LOG=trace on the verify call against epa.tas.gov.au to see what cipher was offered). If webfold's rustls config lacks ECDHE-ECDSA-AES256-GCM-SHA384 or a modern curve, that is webfold's cipher list, not the server.

### Defect 3: 2 HTTP 400

| URL | Issue | Fix |
|---|---|---|
| dcceew.gov.au/search?search_api_fulltext=data and information | search URL — likely the ?search_api_fulltext= query string is getting mangled | add to known-bad list; use the public dataset index directly |
| www.petajakarta.org | server returned 400 with application/xml body — likely a server config issue | check the URL is correct |

Both are minor and isolated.

## 4. The 193 dead URLs in the catalogue

This is the most actionable fix. The 193 HTTP 404s are wrong URLs in australian-sources.md and friends. They are NOT a webfold bug. They are catalogue bugs. They are easy to find: the verify output JSON has them all, with status=404 and the URL the catalogue thinks is right.

For each of the 193, the fix is one of:
- The URL changed. Find the redirect target (the verify output has the redirect_count; 1 is normal, but final_url differs from url).
- The URL never existed (a guess that didn't land). Replace with the correct URL or remove the row.
- The URL is behind a different path (e.g. /about-us/data instead of /data). Look for a redirect or sitemap.

## 5. The plan (a-d from the owner's framing)

(a) Fix the 3 webfold defects — the small but real source-level fixes
- Add --user-agent <string> to webfold verify (1-line change; uses the captive curl path for probe, which already supports -A). Re-run the verify; expect 26 → 0 403s on the same URLs.
- Investigate the EPA TLS handshake EOF — likely a cipher list, not a server config.
- Document the 2 400s.

(b) Build the world model — wire the 1100 catalogue rows to the au-opendata-ontology
- Each row → Org (publisher) or Dataset (CKAN entry) or Document (the fetched page).
- Provenance (f_source, f_as_of) is automatic — every catalogue row has a URL, every fetched page has a link_harvested_from → Dataset.
- This is a 1100-row generator script. It should emit NDJSON (one entity per line) into memoryfold's ontology.* tables. Then a small webfold-dag task can ingest that NDJSON and write to memoryfold.

(c) Use iotaDB for forking, CRDT, query
- memoryfold is the persistence substrate. It has memos, room, spanscore, codegraph_index, etc. The catalogue state (Org rows, Dataset rows, the fireshose queue, the Event log) goes into memoryfold tables.
- The CRDT/CRDT-lite forking model is in the substrate — we use it, not hand-roll.

(d) Use webfold-dag
- The DAG substrate: each fireshose ingest is a DAG of tasks (fetch → extract → entity-resolve → write to memoryfold).
- The 1100-row fireshose queue is one DAG per row, or one DAG per row group, scheduled by webfold-dag.
- This is what makes the firehose actually work — DAG-managed, not ad-hoc loops.

## 6. What I did this turn

- Added webfold verify <url>... | --file <urls.txt> | --diff <new> <old> to webfold as a real subcommand. Uses the native backend. Parallel by default. JSON-Lines output with status, content_type, latency, redirect chain, error class. Branch yokoszn/add-verify-subcommand, commit b91601a (on top of yokoszn/voip-dogfood).
- Ran it on the 1167-URL catalogue. 64s. Got the real picture in §2.
- Did NOT add --user-agent yet. Did NOT fix the 193 catalogue dead URLs. Did NOT wire ontology. This is the analysis layer, ready for (a-d).
