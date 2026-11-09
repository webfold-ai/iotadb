# QA + verification

The catalogue is **prior knowledge + verified URLs**. Each row is a real URL, but the row's *content* is unverified — the size, the licence, the freshness, the rate-limit, the auth requirement, the JS-rendering cost, all of it.

This document is the QA layer over the catalogue. It says: **what we know is wrong**, **what we don't know yet**, and **how to find out cheaply**.

## 1. The five QA dimensions

For every row, the catalogue is silent on:

| dimension | what we don't know | cheapest way to find out |
|---|---|---|
| **alive** | Is the URL still serving 2xx? | HEAD request, expect 200–399 |
| **shape** | Is the body HTML? JSON? PDF? EPUB? XML? | Content-Type header, or first 4 bytes |
| **size** | How many bytes / records / pages? | Content-Length + per-row API count where available |
| **licence** | Is the content CC-BY / CC0 / OGL / custom / unknown? | Read the row's explicit licence page; otherwise TBD |
| **gate** | Does it need a key / registration / ToS check? | Site's robots.txt + a public Terms page; or just try the ingest |

`verify_urls.py` covers `alive` and `shape`. The other three are operator-time work, after the URL passes the live probe.

## 2. The verifier

`verify_urls.py` is a single-file script that walks every row in `australian-sources.md`, `australian-sites.md`, `australian-sites-extra.md`, hits the URL with `HEAD` (falls back to `GET` on 405), and reports:

- `slug`, `url`, `section`
- `http_status` (200 / 301 / 302 / 403 / 404 / 5xx)
- `content_type` (text/html, application/json, application/pdf, application/epub+zip, …)
- `final_url` (after any redirects)
- `latency_ms`
- `class` (A1 / A2 / A3) — best-effort guess from the row's URL shape
- `notes` (e.g. "DRM-protected", "Cloudflare challenge", "JS-only", "API endpoint, scrape not advised")

It writes `verified_urls.tsv` and a human-readable summary to stdout.

The script is **read-only and idempotent** — it does not write to the catalogue, it only emits a report. Re-run it any time. Treat the report as a living QA document, not a one-off.

## 3. QA rules by class

The catalogue's row class implies a QA posture.

### A1 firehose rows
- `alive` check: required before each ingest run.
- `shape` check: confirm `text/html` or `application/rss+xml`. If `application/octet-stream` or `text/plain` (large), it's a dump — handle separately.
- `licence` check: required at the row's first ingest. Record the licence version.
- `gate` check: confirm the site is not behind Cloudflare Turnstile or similar bot challenge. If it is, mark the row A3.

### A2 structured rows
- `alive` + `shape` check: required.
- Confirm the API endpoint responds with the expected shape (e.g. CKAN `package_search` returns `success: true` and a `result.count`).
- `gate` check: confirm the API has a documented rate limit; record the per-source cadence in the row.

### A3 gated / careful rows
- `alive` check required.
- `gate` check **before any fetch**: confirm the registration is in place and the ToS is on file.
- `licence` check + the per-row ingest plan.
- `rate-limit` check: confirm the per-source cap. If the cap is 1 request/minute, schedule the firehose at 1/min and document the lower throughput.

## 4. The known-bad patterns

These are the patterns the verifier will surface that mean the row needs human review before any ingest:

| signal | meaning | action |
|---|---|---|
| HTTP 403 + `Server: cloudflare` | Cloudflare bot challenge | mark A3, do not firehose |
| HTTP 401 / 407 | authentication required | mark A3, do not firehose |
| `Content-Type: application/pdf` on a `australian-sites.md` row | the site is a document, not a page | ingest via `webfold pdf`, not `webfold fetch` |
| `Content-Type: application/epub+zip` | the body IS an EPUB | the EPUB walk in `Webfold/webfold#42` handles this — fire `webfold fetch <url> --dump text` |
| `Content-Type: application/octet-stream` on a small body (<1 KB) | the URL is wrong, or the server is sending a placeholder | mark BROKEN, fix the row's URL |
| HTTP 200 + body < 1 KB + `text/html` | the page is a JS-rendered SPA that the curl call didn't fill in | mark JS-only, switch to `--render` or skip |
| HTTP 5xx | the server is down or throttled | re-probe in 24h, do not ingest from this state |
| redirect chain > 3 | the page is behind a complex auth flow | mark A3, document the auth path |
| final URL is a tracking pixel | the link is dead | mark BROKEN, fix |

## 5. The "stable URL" check

Some of the rows point at landing pages that change. The verifier should record the **final URL** after redirects; if the final URL has changed since the catalogue was written, the row may have moved and the catalogue should be updated.

A simple diff:
- `verifier_run_T = current_status.tsv` (the verifier output)
- `verifier_run_T-1 = previous_status.tsv` (the previous run)
- For each slug, if `final_url` differs, flag the row for review.

## 6. The "licence register"

For every A1 row that the firehose will ingest, the operator records:
- `licence_name` (e.g. `CC-BY-4.0`)
- `licence_url` (the page that says so)
- `licence_version_recorded` (date)
- `licence_recorded_by` (operator name)

This register is `licences.tsv`, generated by the verifier. Every firehose ingest reads this register first and refuses to ingest a row whose licence is not recorded.

## 7. The "content drift" check

The catalogue is a snapshot. Some rows change content over time:
- News sites add / remove articles.
- Government sites add new datasets.
- Peak-body sites add new position papers.

For the RAG build, **content drift is desirable** — we want fresh material. The firehose picks this up automatically because it re-ingests on a schedule.

The QA concern is *unintended* drift:
- The catalogue's title or description no longer matches the live page.
- The site is now behind a paywall or login.
- The site is now serving a different audience (e.g. a state chamber rebranding as a tourism body).

The verifier's `notes` column should flag any such drift; the operator decides whether the catalogue row is updated, archived, or both.

## 8. The runbook

The owner has asked for the catalogue to be **QA-ed and fixed** before further work. The runbook is:

1. **Probe every row with `verify_urls.py`.** Emit `verified_urls.tsv`. Re-run weekly.
2. **Update the catalogue** for every row where the live URL is dead, has moved, or no longer matches the row's title. Move the row to a `archive/` subdirectory in the relevant catalogue file, with a `superseded_by` note pointing at the new row.
3. **Record the licence** for every firehose row in `licences.tsv`. Do not ingest a row whose licence is not recorded.
4. **Set the per-row ingest plan** for every A3 row. A3 rows do not enter the firehose queue.
5. **Generate the firehose queue** (`firehose_queue.json`) by running `build_firehose_queue.py`. This reads the catalogue + the verifier output and emits a queue of A1 rows ready for autonomous ingest.
6. **Run the firehose** — a small loop that reads the queue, runs `webfold fetch <url> --dump text` for each row, writes to memoryfold. Schedule nightly.
7. **Diff the catalogue against the verifier output** weekly. Update the catalogue for any row that has moved or changed.

## 9. The "operator asks for a row" path

A common pattern is: the operator sees a reference to "the new RBA paper on consumer credit" and asks "is this in the corpus?". The path is:
1. Search the catalogue (`rg <term> australian-*.md`).
2. If not found, add a row to `australian-sources.md` (or the relevant file).
3. Run the verifier on the new row.
4. Record the licence.
5. Add the row to the firehose queue (or A3 if it needs a plan).

This is the operator's only routine interaction with the catalogue. The catalogue is otherwise maintained automatically by the firehose + the weekly diff.

## 10. The cross-references

- The catalogue: `australian-sources.md`, `australian-sites.md`, `australian-sites-extra.md`.
- The intent + first-30: `INTENT.md`.
- The dogfood record: `Webfold/webfold/bench/dogfood/2026-10-07-voip-regulatory/dogfood-webfold.md`.
- The live counts: `live_counts.md` (8 state + federal CKANs, hit 2026-10-10).
- The sibling Claude's RAG build: Operately `launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa`.
