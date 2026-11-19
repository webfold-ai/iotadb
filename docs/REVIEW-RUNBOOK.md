# RUNBOOK — the PRISMA 2020 review layer (iotadb)

One page. The whole layer: a review is a **record stream** in iotadb, and the report is a
projection of it. Nothing here draws a flow diagram; the flow is computed.

## Where things are

| what | where |
|---|---|
| the code | `iotadb/src/review/` (`schema`, `protocol`, `flow`, `screening`, `appraisal`, `citation`, `log`, `writeup`, `png`) |
| the records | one iotadb lake ref, `reviews/<protocol-id>`; the `.chain` checkpoint in `reviews/<protocol-id>.chain` |
| the CLI | `cargo run --bin review -- <command> <lake-dir> <ref>` |
| the schema | `docs/REVIEW-SCHEMA.md` |

## The pipeline

```sh
# 1. pre-register: question, searches, criteria, analysis plan. Hashed and LOCKED.
#    A change after the lock is a NEW version (never an edit).
# 2. record: reports, studies, screening decisions, arbitration, RoB 2, GRADE, references,
#    and the 27 checklist items with their evidence pointers.
# 3. commit: store.commit(&mut lake, "reviews/demo")  ->  Lorelake commit_indexed,
#    with an IndexInput::time zone map over the record timestamps.
# 4. seal:  review seal <lake-dir> reviews/demo <out-dir>   (seal_to_dir)
# 5. read back and render.
```

## The commands

```sh
review demo   <lake-dir> <ref>          # write a complete demo review and seal it
review flow   <lake-dir> <ref>          # the PRISMA flow, computed from the records
review audit  <lake-dir> <ref>          # Cohen's kappa per screen round; RoB 2 and GRADE
review render <lake-dir> <ref>          # the report — refused unless every gate passes
review writeup <lake-dir> <ref>         # the report with the rendered figure and the critic's verdict
review chain  <lake-dir> <ref>          # the .chain digest verdict
review seal   <lake-dir> <ref> <out>    # seal the lake to a directory
review gate   <lake-dir> <ref>          # the citation gate (needs --features citations)
```

Every command verifies the `.chain` digest **before** it reads anything: a review whose records
no longer hash to their checkpoint is refused, not reported.

## Try it

```sh
cargo run --bin review -- demo /tmp/review-demo reviews/demo
cargo run --bin review -- flow /tmp/review-demo reviews/demo
cargo run --bin review -- render /tmp/review-demo reviews/demo
```

The demo writes 40 records — three reports (one duplicate, one excluded at screening, one
included), one study, four blinded screening decisions, one arbitration, one RoB 2 assessment,
one reference and all 27 checklist items — and seals them into a lake. The flow it produces:

```text
Records identified: 3   (removed before screening: 1 duplicate)
Records screened: 2     (excluded: 1 wrong_design)
Reports assessed: 1    Studies included: 1
Screening round 1: 2 blinded pairs, 1 agreement, κ = 0.000, 1 dispute, arbitrated
Appraisal: s1 → RoB 2 high (D3 attrition) → GRADE certainty low, downgraded for risk of bias
```

Rewrite one byte of a chunk under `/tmp/review-demo/chunks/` and every command refuses the
lake (exit 1): the content hash no longer matches, the version is dropped, and the `.chain`
checkpoint is what catches a record that was rewritten in place.

## The four gates — what stops a build

| gate | refuses when |
|---|---|
| the flow | a record is still in flight (identified, unscreened, undecided) or a dispute is unarbitrated |
| the checklist | any of the 27 PRISMA 2020 items has no evidence pointer, or one that resolves to nothing |
| the citation gate | a reference is unverifiable, retracted, post-cutoff, or has no DOI |
| the critic | the rendered figure does not match its own spec, or the critic cannot be reached |

A gate refuses; it never warns. The citation gate returns an error, not a report with a
rejection list, so a caller cannot accidentally ignore it.

## The environment

| variable | used by | meaning |
|---|---|---|
| `REVIEW_VLM_ENDPOINT` | `review writeup` (with `--features vlm`) | the vision endpoint's base URL |
| `REVIEW_VLM_MODEL` | " | the model to ask |
| `REVIEW_VLM_API_KEY` | " | the key |

Without them the write-up uses the **local critic** — a mechanical check that every bar is
drawn once, in its own colour, on a canvas that is not blank. The local critic is not a vision
model and does not pretend to be one; the vision critic catches what it cannot (an axis that
lies), the local critic catches what a vision model cannot judge (a figure that contradicts
its own data).

Without `--features citations` the citation gate has no resolver and **rejects every
reference** — fail closed, exactly as the library does.

## The lake's chunk geometry

The reader must use the sizes the writer used: `(64, 256, 1024)`. `review` uses them; a
different writer must use them too.

## The baseline this compresses

Borah et al., *BMJ Open* 2017: **mean 67.3 weeks** from PROSPERO registration to publication
across ~200 reviews. The point of the layer is that the gap between *registered* and
*published* is where the evidence trail goes stale; here the protocol is locked and hashed
before the first screening record exists, so the trail cannot be edited after the fact.

## What is not here

- The compiled **PDF**: the pipeline produces the report body, the rendered figures and a
  manifest; typesetting is a renderer problem, and the contract it consumes is in place.
- The **live screening software**: ASReview, Covidence, Rayyan, Elicit, Consensus and Scite
  exist and are not rebuilt here. What fills the citation gate is the literature agent above
  this layer.
