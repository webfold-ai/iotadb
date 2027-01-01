#!/usr/bin/env python3
"""Deterministic public-style log corpus generator for the Astra head-to-head baseline.

The corpus is the FIXED dataset both sides of the head-to-head will use. It is generated from a
seed with a documented field contract so that the iotaDB side can regenerate it byte-for-byte and
compare hit counts exactly (the correctness oracle).

Field contract (Astra reserves these names - see
slackhq/astra astra/src/main/java/com/slack/astra/logstore/schema/ReservedFields.java and
LogMessage.ReservedField):
  @timestamp   DATE    - ISO-8601 UTC with milliseconds ("2026-12-01T00:00:00.123Z")
  level        KEYWORD - one of debug|info|warn|error (weighted, see LEVEL_WEIGHTS)
  service      KEYWORD - one of SERVICE_POOL (zipf-ish skew)
  message      TEXT    - template-generated log line, always lowercase words so that the standard
                        analyser tokenises predictably (needed for the phrase query)
  trace_id     KEYWORD - 32 hex chars, one per simulated trace (runs of events share a trace id)

Time window: 6 hours (360 one-minute bins) starting at the ANCHOR (--anchor-ms, the dataset
partition's start time; the anchor is recorded in plan.json/receipt.json). It is not "now" at
generation time: Astra only routes a query to snapshots whose data time range overlaps the
query's, and a dataset partition only covers the time from its assignment onwards, so a corpus
dated before the partition start is unreachable. seed + anchor => the same bytes, so the dataset
stays reproducible for the iotaDB side.

Usage:
  python3 generate_corpus.py --seed 42 --events 10000000 --out /corpus/corpus.jsonl \
      --plan /corpus/plan.json --receipt /corpus/receipt.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import time
from datetime import datetime, timedelta, timezone

# ---------------------------------------------------------------------------------------------
# Fixed contract
# ---------------------------------------------------------------------------------------------
WINDOW_SECONDS = 6 * 3600
BINS = 360  # one-minute bins over the 6-hour window

# The corpus window is anchored, not relative to "now" at generation time: Astra routes a query to
# the snapshots whose data time range overlaps the query's, and a dataset's partition only covers
# the time from its assignment onwards. A corpus dated before the partition start is therefore
# unreachable through the query API. The anchor is passed in (--anchor-ms, the dataset partition's
# start time) so the dataset stays byte-reproducible for the iotaDB side: seed + anchor => bytes.
DEFAULT_ANCHOR_MS = 1796083200000  # 2026-12-01T00:00:00Z (fallback when no anchor is given)

LEVELS = ("debug", "info", "warn", "error")
LEVEL_WEIGHTS = (0.02, 0.70, 0.20, 0.08)

SERVICES = (
    "web-gateway",
    "web-frontend",
    "checkout-api",
    "billing-worker",
    "search-indexer",
    "auth-service",
    "notification-worker",
    "platform-api",
)
# Zipf-ish weights: a couple of hot services, a long tail.
SERVICE_WEIGHTS = (0.24, 0.18, 0.15, 0.13, 0.11, 0.09, 0.06, 0.04)

# Distinctive needles the query set hits. Each needle is emitted with a deterministic
# probability so the expected hit counts are computable and are recorded in plan.json.
NEEDLES = (
    ("connection refused", 0.010),
    ("timeout exceeded", 0.008),
    ("deadline exceeded", 0.006),
    ("circuit breaker open", 0.004),
    ("cache miss ratio high", 0.003),
)

MESSAGE_TEMPLATES = (
    "GET {path} returned {status} in {ms}ms",
    "POST {path} returned {status} in {ms}ms upstream={upstream}",
    "completed {op} for tenant {tenant} duration={ms}ms",
    "flushed {op} batch size={size} duration={ms}ms",
    "healthcheck {upstream} status={status} latency={ms}ms",
)

PATHS = ("/api/v1/orders", "/api/v1/orders/8472", "/api/v1/users", "/api/v1/search",
         "/api/v1/checkout", "/api/v2/invoices", "/internal/metrics", "/api/v1/cart")
OPS = ("indexing", "compaction", "replication", "billing-run", "notification-dispatch",
      "session-expire", "cache-warm")
UPS = ("payments", "inventory", "email", "sms", "redis-cache", "kafka")
TENANTS = ("acme", "globex", "initech", "umbrella", "hooli")
STATUSES = ("200", "200", "200", "201", "204", "400", "404", "429", "500", "503")

# One-minute intensity profile over the 6-hour window: a morning ramp, a midday plateau and an
# evening decay, so the event rate is realistic but reproducible.
def _intensity() -> list[float]:
    import math
    out = []
    for i in range(BINS):
        h = i / 60.0
        ramp = math.exp(-((h - 1.6) ** 2) / (2 * 1.1 ** 2))
        midday = 0.8 * math.exp(-((h - 3.6) ** 2) / (2 * 1.4 ** 2))
        evening = 0.6 * math.exp(-((h - 5.4) ** 2) / (2 * 0.9 ** 2))
        out.append(0.05 + ramp + midday + evening)
    return out


def _cdf(weights: list[float]) -> list[float]:
    total = sum(weights)
    acc = 0.0
    out = []
    for w in weights:
        acc += w / total
        out.append(acc)
    return out


def _pick(cdf: list[float], u: float) -> int:
    lo, hi = 0, len(cdf) - 1
    while lo < hi:
        mid = (lo + hi) // 2
        if cdf[mid] < u:
            lo = mid + 1
        else:
            hi = mid
    return lo


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--events", type=int, default=10_000_000)
    ap.add_argument("--anchor-ms", type=int, default=0,
                    help="epoch ms of the first event (the dataset partition start); 0 = now")
    ap.add_argument("--out", default="/corpus/corpus.jsonl")
    ap.add_argument("--plan", default="/corpus/plan.json")
    ap.add_argument("--receipt", default="/corpus/receipt.json")
    args = ap.parse_args()

    rng = random.Random(args.seed)
    ts_cdf = _cdf(_intensity())
    level_cdf = _cdf(list(LEVEL_WEIGHTS))
    service_cdf = _cdf(list(SERVICE_WEIGHTS))
    # One trace id per simulated trace; a trace is a run of 1..6 events.
    traces_per_event: list[str] = []
    current_trace = ""
    remaining_in_trace = 0

    # Exact counters -> the oracle. Counted while generating, so the oracle is derived from the
    # bytes that are actually written (not from a separate model of the generator).
    level_counts = {lvl: 0 for lvl in LEVELS}
    service_counts = {svc: 0 for svc in SERVICES}
    needle_counts = {needle: 0 for needle, _ in NEEDLES}
    hour_counts = [0] * (WINDOW_SECONDS // 3600)
    svc_prefix_web = 0
    min_ms = None
    max_ms = None
    last_ms = 0
    tail5m_count = 0
    last_trace_id = ""
    last_ts_ms = 0
    docs_total = 0
    bytes_total = 0

    sha = hashlib.sha256()
    anchor_ms = args.anchor_ms or int(time.time() * 1000)
    window_start_ms = anchor_ms
    window_end_ms = anchor_ms + WINDOW_SECONDS * 1000
    tail5m_start_ms = window_end_ms - 300000
    t0 = time.time()
    out_dir = os.path.dirname(args.out)
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)

    with open(args.out, "wb") as fh:
        buf: list[str] = []
        for i in range(args.events):
            # --- timestamp: stratified inverse-CDF sampling of the intensity profile, so the
            #     event stream is in time order by construction (no sort, no memory blow-up) and
            #     the distribution follows the diurnal-ish profile.
            u = (i + 0.5) / args.events
            bin_idx = _pick(ts_cdf, u)
            # The offset inside the bin is derived from u, not from a random draw, so the event
            # stream is strictly increasing by construction (a random offset makes the stream
            # non-monotone and the "catch up to the previous event" correction then drifts the
            # whole tail past the end of the window - measured: 1.6 s of events landed after the
            # window end, which the query range (closed on both ends) then excluded).
            lower = ts_cdf[bin_idx - 1] if bin_idx > 0 else 0.0
            upper = ts_cdf[bin_idx]
            pos = 0.0 if upper <= lower else (u - lower) / (upper - lower)
            ms_in_bin = int(pos * 60000)
            ts_ms = window_start_ms + bin_idx * 60000 + ms_in_bin
            # No event may land exactly on an hour boundary (or on the tail-window boundary):
            # OpenSearch range filters are closed on both ends while the oracle's hour buckets are
            # half-open, and an event exactly on the boundary is counted in two different hours
            # (measured: exactly one such event, +1 on the first hour's count).
            while (ts_ms - window_start_ms) % 3_600_000 == 0 or ts_ms == tail5m_start_ms:
                ts_ms += 1
            if ts_ms <= last_ms:
                ts_ms = last_ms + 1  # strictly increasing (append-only log semantics)
            # No event may land exactly on an hour boundary (or on the tail-window boundary):
            # OpenSearch range filters are closed on both ends while the oracle's hour buckets are
            # half-open, so an event exactly on a boundary is counted in two different hours
            # (measured: +1 on the first hour's count). The monotone bump above can create such a
            # value, so it is pushed past the boundary.
            while (ts_ms - window_start_ms) % 3_600_000 == 0 or ts_ms == tail5m_start_ms:
                ts_ms += 1
            last_ms = ts_ms

            # --- level / service
            lvl = LEVELS[_pick(level_cdf, rng.random())]
            svc = SERVICES[_pick(service_cdf, rng.random())]
            level_counts[lvl] += 1
            service_counts[svc] += 1
            if svc.startswith("web"):
                svc_prefix_web += 1
            hour_idx = (ts_ms - window_start_ms) // 3600000
            if 0 <= hour_idx < len(hour_counts):
                hour_counts[hour_idx] += 1

            # --- trace id: runs of events share a trace
            if remaining_in_trace <= 0:
                current_trace = "%032x" % rng.getrandbits(128)
                remaining_in_trace = rng.randint(1, 6)
            remaining_in_trace -= 1

            # --- message
            tpl = MESSAGE_TEMPLATES[rng.randrange(len(MESSAGE_TEMPLATES))]
            msg = tpl.format(
                path=PATHS[rng.randrange(len(PATHS))],
                status=STATUSES[rng.randrange(len(STATUSES))],
                ms=rng.randrange(1, 5000),
                upstream=UPS[rng.randrange(len(UPS))],
                op=OPS[rng.randrange(len(OPS))],
                tenant=TENANTS[rng.randrange(len(TENANTS))],
                size=rng.randrange(10, 10000),
            )
            for needle, prob in NEEDLES:
                if rng.random() < prob:
                    msg = msg + " reason=" + needle
                    needle_counts[needle] += 1
                    break

            # --- iso timestamp
            dt = datetime.fromtimestamp(ts_ms / 1000.0, tz=timezone.utc)
            iso = dt.strftime("%Y-%m-%dT%H:%M:%S.") + "%03dZ" % (dt.microsecond // 1000)

            rec = (
                '{"@timestamp":"%s","level":"%s","service":"%s","message":"%s","trace_id":"%s"}'
                % (iso, lvl, svc, msg, current_trace)
            )
            last_trace_id = current_trace
            last_ts_ms = ts_ms
            buf.append(rec)
            docs_total += 1
            if min_ms is None or ts_ms < min_ms:
                min_ms = ts_ms
            if max_ms is None or ts_ms > max_ms:
                max_ms = ts_ms
            if ts_ms >= tail5m_start_ms:
                tail5m_count += 1
            if len(buf) >= 20000:
                blob = ("\n".join(buf) + "\n").encode("utf-8")
                fh.write(blob)
                sha.update(blob)
                bytes_total += len(blob)
                buf = []
        if buf:
            blob = ("\n".join(buf) + "\n").encode("utf-8")
            fh.write(blob)
            sha.update(blob)
            bytes_total += len(blob)

    elapsed = time.time() - t0
    digest = sha.hexdigest()

    plan = {
        "_comment": "Exact expected results for the pinned query set. Astra hit counts MUST equal "
                    "these numbers; this is the correctness oracle the iotaDB side has to match.",
        "seed": args.seed,
        "events": docs_total,
        "dataset_sha256": digest,
        "dataset_bytes": bytes_total,
        "window": {
            "start_ms": window_start_ms,
            "end_ms": window_end_ms,
            "anchor_ms": anchor_ms,
            "first_hour_end_ms": window_start_ms + 3600000,
            "tail_5m_start_ms": tail5m_start_ms,
        },
        "min_timestamp_ms": min_ms,
        "max_timestamp_ms": max_ms,
        "last_event": {
            "trace_id": last_trace_id,
            "timestamp_ms": last_ts_ms,
            "doc_index": docs_total - 1,
        },
        "counts": {
            "total": docs_total,
            "by_level": level_counts,
            "by_service": service_counts,
            "by_needle": needle_counts,
            "by_hour": hour_counts,
            "service_prefix_web": svc_prefix_web,
            "tail_5m": tail5m_count,
        },
        "top_service": [
            {"key": svc, "doc_count": service_counts[svc]}
            for svc in sorted(SERVICES, key=lambda s: (-service_counts[s], s))[:10]
        ],
        "top_level": [
            {"key": lvl, "doc_count": level_counts[lvl]}
            for lvl in sorted(LEVELS, key=lambda s: (-level_counts[s], s))[:10]
        ],
    }
    with open(args.plan, "w") as fh:
        json.dump(plan, fh, indent=1, sort_keys=True)

    receipt = {
        "generator": "bench/astra-h2h/corpus/generate_corpus.py",
        "seed": args.seed,
        "anchor_ms": anchor_ms,
        "events": docs_total,
        "dataset_sha256": digest,
        "dataset_bytes": bytes_total,
        "generation_seconds": round(elapsed, 3),
        "node": os.environ.get("BENCH_NODE", "cp1-mini1"),
    }
    with open(args.receipt, "w") as fh:
        json.dump(receipt, fh, indent=1, sort_keys=True)
    print(json.dumps(receipt, sort_keys=True))


if __name__ == "__main__":
    main()
