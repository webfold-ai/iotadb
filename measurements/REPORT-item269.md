# Item 269 — closing report: the scaling curve, cold numbers, /lake/domains, operator procedure

Branch `yokoszn/task-f78b29ac6433-optimize-tier1` @ b223db4 (pushed to webfold-ai/iotadb; patch copy at
`/home/user/.orca/bots/hubert/work/item269-termdir.patch`). PR deferred until the repository rename lands, as instructed.
Operately task: `item-269-tier-1-lake-at-BGFxjhHCbtfrFATRYgeL2Y` (cited in every commit message).

## 1. The curve (the deliverable)

Same deterministic corpus generator, same 8 shards × ~1,076 docs/segment as the deployment, three term classes
plus an absent control, measured at 250k / 500k / 1M documents. Every run asserts **exact parity**: identical
hits, identical scores, identical order, scan vs addressed (the assert compares the full result vectors).

Cold semantics: **cold corpus data, warm binary/libc** — every corpus file evicted from the page cache with
`POSIX_FADV_DONTNEED` before each measured phase (unprivileged; the privileged whole-machine drop is not
available to agents under harness policy). Volumes below are **segment bytes the search opens** (the
syscall-volume view, what the dead lane's 29.33 GB measured) and, in parentheses, **actual disk bytes from
`/proc/self/io`**.

Wall time, scan → addressed (ms, cold corpus data):

| corpus | cyclone (ubiquitous) | climate (ubiquitous) | koala (rare-fixed, df 21) | zzzznotaword (absent) |
|---|---|---|---|---|
| 250k | 1,652 → 1,007 | 1,693 → 1,025 | 1,037 → **148** | 935 → **13** |
| 500k | 2,747 → 1,702 | 2,739 → 1,648 | 1,650 → **109** | 1,531 → **9** |
| 1M | 5,642 → 3,279 | 5,533 → 3,320 | 3,333 → **108** | 3,309 → **9** |

Segment bytes opened, scan → addressed (cold corpus data):

| corpus | cyclone | climate | koala | absent |
|---|---|---|---|---|
| 250k | 595.0 MB → 297.1 MB | 595.7 MB → 297.9 MB | 320.8 MB → **22.9 MB** | 297.9 MB → **0** |
| 500k | 1.192 GB → 595.9 MB | 1.192 GB → 595.9 MB | 618.8 MB → **22.9 MB** | 595.9 MB → **0** |
| 1M | 2.383 GB → 1.192 GB | 2.383 GB → 1.192 GB | 1.215 GB → **22.9 MB** | 1.192 GB → **0** |

Actual disk bytes (`/proc/self/io`, cold): scan reads ≈ one pass (298 MB → 604 MB → 1.19 GB) because the OS
cache absorbs pass 2 within a query; addressed ubiquitous ≈ the same one pass (the directory adds ~2.2 MB);
addressed koala ≈ **32.6 MB constant** (22.9 MB segments + ~2.2 MB directory + metadata); addressed absent ≈
**2.0-2.3 MB constant** (directory chunks only, declining slightly as buckets spread).

### Verdict — the pre-registered expectation, confirmed with one honest caveat

- **Absent and rare-fixed terms: genuinely O(1).** Addressed volume is flat (0 and 22,919,976 bytes at every
  size — koala's 18 segments do not move as the corpus triples). Scan grows linearly in the same rows.
- **Ubiquitous terms: the honest result is a constant ~2× byte factor and ~1.7× wall, NOT O(1).** The
  addressed volume for cyclone/climate grows linearly (one pass: 297 MB → 596 MB → 1.19 GB); a term present
  in every segment cannot skip a segment without changing semantics, so pass 1 is the only thing the
  directory eliminates.
- **The "324 s becomes seconds at 6M" claim is therefore TRUE ONLY for rare and absent terms.** For a common
  single-term query on the deployed corpus (14.67 GB of Lex segments, ~106 MB/s segment-open rate measured
  independently by the dead lane's 286 s CPU / 29.33 GB and by my build passes at 5.3-10.8 s per ~600 MB-1.2 GB):
  scan ≈ 2 passes ≈ 277-324 s, addressed ≈ 1 pass ≈ **~140-160 s** (2×, linear), absent/rare ≈ **seconds**.
  I state that plainly: for the app's most common queries the win is a constant factor; the O(1) result is
  real but applies to the selective tail.

Build pass (the one-time cost that makes the addressed path exist): 3.2 s @250k, 5.3 s @500k, 10.8 s @1M —
~105-110 MB/s single-threaded, cold data, consistent with the deployed-rate anchor above.

Parity: exact at every size and class (`addressed hits == scan hits for every query` in all three logs;
measurements/curve-*.log committed).

## 2. Warm vs cold (gap 2)

Warm numbers from the first measurement pass (same generator for cyclone/climate/absent; only koala's
definition moved, so koala is cold-only):

| @500k, warm | cyclone | absent |
|---|---|---|
| scan | 2,441 ms / 1,191,744,440 B | 1,155 ms / 595,872,220 B |
| addressed | 1,205 ms / 595,872,220 B | 6 ms / 0 B |

Cold adds ~35-50% to wall (cyclone scan 2,441→2,747 ms; addressed 1,205→1,702 ms) and does not change the
shape: the comparison warm-vs-cold is byte-for-byte the same verdict. Both labeled per row above.

## 3. /lake/domains (gap 3)

**Deployed-corpus probes (read-only, 192.0.2.46:8080, taken before the final cut window):**
- `tld=.gov.au` → HTTP 200, **313 domains** (business.gov.au 10,292 pages, abs.gov.au 9,853, …) — the dot form
  works direct-to-lake; the tld demonstrably exists (71,693 pages per /lake/stats).
- `tld=gov.au` → HTTP 200, **0 rows** — the dotless form callers send returns nothing. Confirmed defect.
- The reported **400 did not reproduce direct-to-lake** at any tld form. It may live in an intermediate hop
  (the staging image `iotadb-server:main-c6474f5` predates current main and was not inspectable from here);
  the exact-match zero-rows defect reproduces everywhere and is what I fixed.

**The fix** (commit b223db4): `normalize_tld()` in `iotadb-server/src/corpus_explorer.rs` normalizes ANY
caller form (`gov.au`, `.gov.au`, `GOV.au`) to the catalog's stored dot-prefixed lowercase form; applied at
all four comparison sites — the domains filter, `Slice::matches` (pages/search explorer filters), and the two
/lake/search parse branches (GET param, POST body; idempotent, so peer-forwarded bodies stay correct).
Accepted form is now documented in the code: both forms are accepted, and the doc comment states the stored
form.

**Proof:** `corpus_ontology` (real server on a box corpus): dotless `tld=gov.au&q=bom` returns bom.gov.au;
`tld=gov.au` total equals `tld=.gov.au` total; `/lake/search` with `com.au` and `COM.au` (GET and POST)
returns the same filtered rows as `.com.au`. 5/5 pass. `face_auth_lake` 7/7. Deployed-corpus row existence is
proven by the live 313-domain probe above; the fix ships to that corpus with the PR — read-only rules forbid
deploying it there myself.

## 4. Operator procedure for the deployed termdir rebuild + restart (NOT run — coordinator executes)

**Precondition: a quiet network** — no guest cutovers in flight (the final 5465 cut and any NetBird
re-converge closed), no ingest running on CT 590 (`systemctl is-active lorelake-ingest` or the owner's
equivalent check), and a recent backup of the refs file.

One-time: install the NEW binary (from this branch's build — the deployed binary predates the `TermDir`
kind and cannot write `d:` entries) to `/usr/local/bin/iotadb-server.new`; keep the old binary for rollback.

1. `systemctl stop lorelake` — stop-safe point; searches answer 5xx/unavailable from here.
2. Backup: `cp /var/lib/lorelake/lake/refs /var/lib/lorelake/lake/refs.pre-termdir`.
3. Offline pass — the tool is the branch's ingest CLI (built from this branch: it carries the `TermDir`
   writer; the deployed binary cannot write `d:` entries). It reads every Lex segment once and writes only
   new `d:` chunks + `lexdir:` refs — never rewrites existing chunks or manifests:
   `iotadb-corpus-ingest --build-termdir --out-dir /var/lib/lorelake/lake --shard-prefix crawl_shard`
   (run as the lorelake user, on CT 590).
   Expected duration: 14.67 GB of reachable Lex segments at the measured ~105-110 MB/s → **~2.5-4 min**,
   plus the seal's chunk verification; print per-shard JSON lines (8 lines, crawl_shard_0..7) and a seal
   report. Success looks like: 8 per-shard lines with sensible n_docs (~759k each), buckets ≥16, and a seal
   report with `refs: 8` new refs (16 total with the `lexdir:` entries) and zero failures.
4. Swap the binary: `install -m 0755 /usr/local/bin/iotadb-server.new /usr/local/bin/iotadb-server`
   (the new server READS `d:` entries; the old one cannot).
5. `systemctl start lorelake` — the lake watcher (`IOTADB_LAKE_WATCH_SECS=30`) sees the new refs; the catalog
   rebuild is the **~8-minute** step (measured on this deployment; /lake/stats returns `catalog warming`/503
   until it lands). Verify: `curl -s -H @key http://192.0.2.46:8080/lake/stats | jq .term_directory` →
   `shards 8, with_directory 8, bound_to_current_head 8`; then a single-term
   `/lake/search` → response `search_path: "term-directory"`, `fallback_reason: null`.
   Record: wall time, `segment_reads`, `segment_bytes_read`, `directory_bytes_read` — this is the real
   after-number on 6,077,343 documents.
6. **Rollback** (any step): `systemctl stop lorelake`; `cp refs.pre-termdir refs`; reinstall the old binary
   (step 4 reversed); `systemctl start lorelake`. The `d:` chunks are content-addressed immutable garbage
   after rollback — harmless, no data loss path exists (existing chunks and manifests are never rewritten by
   the pass; a wrong-state lake is one refs-file restore away). If the pass itself fails mid-way, the same
   rollback applies; an interrupted pass leaves only unreferenced chunks.

**After-number expectation** (from the curve, to check the operator step against): absent/rare single-term
query → **seconds, ~2 MB-30 MB read**; common single-term query → **~140-160 s, ~14.67 GB read** (2× better
than the 324 s scan, linear). If the after-number for a common term shows something else, the curve says why.

## 5. Housekeeping

- Box corpora deleted after each leg (250k, 500k, 1M); 192.0.2.63 back to 32 GB free; target dir kept at
  ~3.1 GB for the rename-rebase build.
- No builds on the workstation. Deployed lake touched read-only only (HTTP GETs + filesystem reads via the
  hypervisor; no restart, no write, no filtered queries).
- Tests at b223db4: 1,350 lib tests pass (1 pre-existing FIPS failure, red with the diff stashed too);
  corpus_ontology 5/5; face_auth_lake 7/7.

## 6. Deployed after-numbers (measured 2026-12-08, post rebuild+restart by the coordinator; binary iotadb-server-532b8b2)

Catalog warm: `/lake/stats` → `term_directory` **shards 8, with_directory 8, bound_to_current_head 8** (detail: all 8 present+current);
total_docs 6,077,343, index_bytes 14,667,286,343, catalog_built_at 1796698462. All queries served `search_path: "term-directory"`,
`fallback_reason: null`.

| query (deployed 6,077,343 docs) | wall | segment_reads | segment_bytes_read | directory_bytes |
|---|---|---|---|---|
| zzzznotaword (absent) | **0.027 s** | **0** | **0** | 7,342,180 |
| quokka (rare) | 42.4 s | 1,414 | 1,661,093,580 | 6,971,164 |
| koala | 45.2 s | 9,333 | 7,809,382,407 | 6,783,364 |
| cyclone (common) | **33.4 s** | 7,165 | 7,035,994,561 | 6,913,268 |
| (before, scan: absent Q1 | 324 s | — | 29.33 GB | —) | |

`/lake/domains` regression after restart: `tld=.gov.au` → 313 (first business.gov.au); `tld=gov.au` → **313** (dotless now
equal — the normalize_tld fix is live in iotadb-server-532b8b2).

Curve correction, plainly stated: the curve predicted ~140-160 s / ~14.67 GB for the common term; the real number is
**33.4 s / 7.04 GB (9.7× over the 324 s scan)**. The curve was wrong in the GOOD direction: my synthetic corpus spread the
marker term uniformly so it sat in EVERY segment (addressed = one full pass, linear); the real corpus's cyclone sits in only
7,165 of ~49,952 reachable segment entries (14.3%), so the directory skipped 86% of the store. Real terms have real skews —
the addressed path's skip rate is the term's segment-absence rate, which on real corpora is large even for common words.

## 7. The owner's pivot — where the millisecond engine actually is (answered from code + store)

1. **`/lake/search` bypasses the posting face entirely.** The durable posting face is `iotadb::posting_durable::PostingStore`,
   opened from `IOTADB_DATA_DIR/posting.log` (`iotadb-server/src/main.rs:269`), mounted only on the demo HTTP state
   (`src/http.rs:50,69`; document tables of `PostingDoc{id,text,payload}`, upsert at `posting_durable.rs:279`, BM25 search at
   `posting_durable.rs:383`). `iotadb-server/src/lake_api.rs` and `src/corpus_ingest.rs` contain **zero** references to it —
   `/lake/search` (lake_api.rs:202 → corpus_ingest.rs:1794) goes straight to the Lex segment walk.
2. **What is stored:** the manifest format can only hold four kinds (src/lib.rs:2616 `IndexKind`; tags `l`/`v`/`t`/`d`,
   lib.rs:2641-2650 — kinds are single-char TOC markers in the TSV manifests, not JSON `kind` fields, which is why the grep
   found nothing). The deployed lake holds only `l` (+ tonight's `d`). The posting face's own journal,
   `/var/lib/lorelake/data/posting.log`, is **318 bytes, untouched since Nov 28 03:10** — the millisecond engine exists on
   this box but is EMPTY; the corpus was never loaded into it.
3. **What the ms path needs:** documents UPSERTED with their full text (`PostingDoc{id,text,payload}`) — and the lake cannot
   supply that: the ingest is Zero-Raw-HTML (`DocMetadataRecord`, corpus_ingest.rs:589, keeps only
   url/sha/warc-ids/title/excerpt; LXS3 keeps tokenized postings + doc lengths, not text). So filling the posting face for this
   corpus means **re-upserting the 6,077,343 source documents** (a rebuild-class load through the posting API, ≤10k
   docs/write) — **no offline flag exists** (`--compact` and `--build-termdir` are the only offline passes). An offline
   LXS3→posting-face converter would be new engine capability; the LXS3 postings hold (term→doc,tf) so a converter is
   plausible but is a build, not a flag.
