# The E2 abstention benchmark (Orca item 577)

Frozen: this set was drawn ONCE with seed **577** and is never regenerated. The
test `memoryfold_mcp::tests::the_committed_fixture_calibrates_the_abstain`
reads these files and re-derives every number; it does not redraw them.

## What is here

| file | what it holds |
| --- | --- |
| `fixture.json` | the seed, the 120-record fictional ops-log corpus, the 200 KNOWN queries with their evidence record ids, the 200 UNKNOWN queries |
| `scores.jsonl` | one row per query from `memory_recall`'s ranking: the top fused score, and for a known query whether its evidence is in the top 5 |
| `calibration.json` | the calibrated quantile, its interval, the two pre-registered reads and the ship decision |

`fixture.json` sha256 `489cad05…679844`, `scores.jsonl` sha256 `5def44b0…14b3c1`,
`calibration.json` sha256 `3e73c47b…583212`.

## How the set was drawn

The generator is `examples/memory_abstain_fixture.rs` (SplitMix64 over the seed, no
crate-version dependence), run once on the build box:

```sh
cargo run -p iotadb --example memory_abstain_fixture -- tests/fixtures/memory-abstain-577
```

The corpus is a fictional ops log (service, event, time, place, value, cause). A
KNOWN query is drawn from one record's own fields with one of four templates, and
its evidence is that record. An UNKNOWN query is the recipe-question form of
Neuro's benchmark - a cooking question asked against a store of operations logs -
drawn from cooking vocabulary. It is off-domain by construction, not a string
picked to miss.

This stands in for the RRSI benchmark cases named in the item: the repo carries
the RRSI machinery (`src/memory/auto/rrsi/`) but no dataset, and the external
LoCoMo/LongMemEval corpora are not ours to commit.

## The measured distribution

`memory_recall`'s default fusion, flat sessions:

| set | n | min top score | max top score | evidence@5 |
| --- | --- | --- | --- | --- |
| known | 200 | 9.841700 | 16.157745 | 200 / 200 |
| unknown | 200 | 0.0 | 0.004263 | - |

The unknown scores take two values (82 at `0.0`, 118 at `0.004263`, the score of a
query that shares only common function words with the corpus), so the 95th
percentile of the unknown set sits at the tied maximum.

## The calibration

- Threshold: the next representable score above the 11th-largest unknown score
  (`threshold_for_precision`, `iotadb::memory::abstain`): **0.004263434** (f32).
- Its distribution-free 95 percent interval from the order statistics:
  **[0.004263, 0.004263]** - degenerate because 118 unknown queries tie at that
  score; the interval is the tie, not a claim of precision.
- Pre-registered read (a), abstain precision on the unknown set: **1.0000**
  (200 / 200 abstained; required >= 0.95). The statfold interval is `[1, 1]`
  because every observation is 1 and the sample variance is zero.
- Pre-registered read (b), known recall@5 at the threshold: **1.0000** against the
  no-threshold **1.0000** - a loss of **0.0 points** (allowed 1.0).
- Decision: **both hold, the abstain ships**, with the calibrated value as the
  constructor default. No known query is near the threshold (its minimum is
  2,300x the maximum unknown score), so the margin is recorded rather than a
  near miss.

## The product surface

`memory_recall`'s reply gains `abstained` and `threshold` when a threshold is
configured; below the threshold the memories are withheld. The threshold is a
constructor argument (`Server::with_abstain_threshold`), defaulting to the
calibrated value; `None` is the pre-abstention reply, and
`MEMORYFOLD_ABSTAIN_THRESHOLD=off` (or a number) selects it at run time.
