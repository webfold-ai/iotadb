#!/usr/bin/env python3
"""
verify_urls.py — probe every row in the corpus catalogue. PARALLEL, 5s/req, 32 workers.

Replaces the serial version. Per-row timeout is 5s, default fallback to GET
on 405. Writes verified_urls.tsv and prints a class summary.
"""
import json
import os
import sys
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed

CATALOGUE = [
    "australian-sources.md",
    "australian-sites.md",
    "australian-sites-extra.md",
]

DIR = os.path.dirname(os.path.abspath(__file__))
HEADERS = {
    "User-Agent": "Webfold-corpus-verifier/0.2",
    "Accept": "text/html,application/json,application/xml,application/pdf;q=0.9,*/*;q=0.5",
}
TIMEOUT = 5
WORKERS = 32


def parse_table(path):
    rows = []
    with open(path) as f:
        for line in f:
            line = line.rstrip("\n")
            if not line.startswith("|") or "---" in line:
                continue
            if "slug" in line and "url" in line:
                continue
            cells = [c.strip() for c in line.strip("|").split("|")]
            url = next((c for c in cells if c.startswith("http")), None)
            if not url:
                continue
            rows.append({
                "slug": cells[0],
                "title": cells[1] if len(cells) > 1 else "",
                "url": url,
                "file": os.path.basename(path),
            })
    return rows


def probe(url):
    t0 = time.time()
    try:
        req = urllib.request.Request(url, method="HEAD", headers=HEADERS)
        with urllib.request.urlopen(req, timeout=TIMEOUT) as r:
            return (r.status, r.headers.get("Content-Type", ""), r.url,
                    int((time.time() - t0) * 1000), None)
    except urllib.error.HTTPError as e:
        if e.code == 405:
            try:
                req = urllib.request.Request(url, method="GET",
                                            headers={**HEADERS, "Range": "bytes=0-0"})
                with urllib.request.urlopen(req, timeout=TIMEOUT) as r:
                    return (r.status, r.headers.get("Content-Type", ""), r.url,
                            int((time.time() - t0) * 1000), None)
            except Exception as e2:
                return (0, "", url, int((time.time() - t0) * 1000), str(e2)[:60])
        return (e.code, e.headers.get("Content-Type", "") if e.headers else "",
                url, int((time.time() - t0) * 1000), str(e)[:60])
    except Exception as e:
        return (0, "", url, int((time.time() - t0) * 1000), str(e)[:60])


def classify(status, content_type, err):
    if status == 0 or status >= 500:
        return "DOWN"
    if status in (401, 403, 407):
        return "GATED"
    if status in (404, 410):
        return "BROKEN"
    if status in (301, 302, 303, 307, 308):
        return "REDIRECT"
    if status >= 400:
        return "ERROR"
    if "application/epub" in content_type or "application/octet-stream" in content_type and "epub" in (err or "").lower():
        return "EPUB"
    if "application/pdf" in content_type:
        return "PDF"
    if "application/json" in content_type or "application/ld+json" in content_type:
        return "JSON-API"
    if "application/xml" in content_type or "text/xml" in content_type:
        return "XML"
    if "text/html" in content_type:
        return "HTML"
    if "application/rss" in content_type or "application/atom" in content_type:
        return "FEED"
    if "text/plain" in content_type:
        return "TEXT"
    return "OTHER"


def main():
    t0 = time.time()
    all_rows = []
    for f in CATALOGUE:
        all_rows.extend(parse_table(os.path.join(DIR, f)))
    if not all_rows:
        print("no rows parsed; are the catalogue files in", DIR, "?")
        return 1
    print(f"probing {len(all_rows)} URLs with {WORKERS} workers ({TIMEOUT}s timeout)...",
          file=sys.stderr, flush=True)

    results = [None] * len(all_rows)
    with ThreadPoolExecutor(max_workers=WORKERS) as ex:
        futs = {ex.submit(probe, row["url"]): i for i, row in enumerate(all_rows)}
        done = 0
        for fut in as_completed(futs):
            i = futs[fut]
            row = all_rows[i]
            try:
                status, ct, final, ms, err = fut.result()
            except Exception as e:
                status, ct, final, ms, err = 0, "", row["url"], 0, str(e)[:60]
            klass = classify(status, ct, err)
            results[i] = {
                "slug": row["slug"], "title": row["title"][:50], "file": row["file"],
                "url": row["url"], "final_url": final if final != row["url"] else "",
                "status": status, "latency_ms": ms, "content_type": ct[:60],
                "class": klass, "error": err or "",
            }
            done += 1
            if done % 100 == 0:
                print(f"  {done}/{len(all_rows)}", file=sys.stderr, flush=True)

    out_tsv = os.path.join(DIR, "verified_urls.tsv")
    with open(out_tsv, "w") as f:
        f.write("slug\ttitle\tfile\turl\tfinal_url\tstatus\tlatency_ms\tcontent_type\tclass\terror\n")
        for r in results:
            f.write("\t".join([r["slug"], r["title"], r["file"], r["url"],
                                r["final_url"], str(r["status"]), str(r["latency_ms"]),
                                r["content_type"], r["class"], r["error"]]) + "\n")
    elapsed = time.time() - t0
    by_class = {}
    for r in results:
        by_class[r["class"]] = by_class.get(r["class"], 0) + 1
    print(f"\nwrote {out_tsv} ({len(results)} rows, {elapsed:.1f}s elapsed)")
    print("\nSummary by class:")
    for k, v in sorted(by_class.items(), key=lambda x: -x[1]):
        print(f"  {k}: {v}")
    down = [r for r in results if r["class"] == "DOWN"]
    broken = [r for r in results if r["class"] == "BROKEN"]
    gated = [r for r in results if r["class"] == "GATED"]
    if down:
        print(f"\n{len(down)} DOWN rows (first 20):")
        for r in down[:20]:
            print(f"  {r['slug']}  {r['status']}  {r['url'][:90]}  err={r['error']}")
    if broken:
        print(f"\n{len(broken)} BROKEN rows (first 20):")
        for r in broken[:20]:
            print(f"  {r['slug']}  {r['status']}  {r['url'][:90]}")
    if gated:
        print(f"\n{len(gated)} GATED rows (first 20):")
        for r in gated[:20]:
            print(f"  {r['slug']}  {r['status']}  {r['url'][:90]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
