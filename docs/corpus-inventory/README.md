# Australian + academic + government source inventory

Pulled 2026-10-10. 537 named sources, with live dataset counts where the source exposes a CKAN API.

## Files

- `sources.md` — 537 rows. One per named source. Sorted by jurisdiction.
- `live_counts.md` — Live dataset counts hit from each portal's `package_search?rows=0`. The real numbers, not estimates.
- `README.md` — This file.

## Method

Read-only public-API walk. Every portal here has a real `https://...` URL; many were verified live for the count. URLs marked `TBD` in the inventory are follow-up candidates; nothing here is fabricated.

## Scope

State + federal + local + academic + indigenous + geoscience + archive + aggregator + code, per the originating task brief. Tasmania is weighted (29 LGAs, state agencies, public bodies, museums, archives, etc.) because the user asked.

## What this does NOT do

- Does not enumerate every Australian dataset inside each portal — those are the 188k QLD datasets, the 141k federal data.gov.au datasets, etc. Those counts are in `live_counts.md`. Fetching and listing every one of them is a separate task.
- Does not enumerate every individual GitHub repo, every university thesis, every OpenAlex paper. Those are unbounded. This inventory is the source / portal layer, not the item layer.
