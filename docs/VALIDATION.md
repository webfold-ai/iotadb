# Data validation in iotaDB

`iotadb::validation` is the store's own data-validation face: **expectations as data**, checked
natively in Rust over iotadb's faces, and **results as experiment records**. It is the shape of
the data-validation landscape (Great Expectations, TFDV, DataOps TestGen, Cerberus, JSON Schema)
implemented on what this repository already has, with no Python and no second store.

## The expectation vocabulary (closed)

An expectation is one typed record:

```text
Expectation { target: Target, expr: Expr, severity: fail | warn }
Target      = table { name } | column { table, column } | index { name } | query { name }
            | document { collection }
```

`Expr` is a closed enum (`src/validation/mod.rs`). A name that is not a variant cannot be
written, so an unimplemented check is a compile-time absence, not a name that silently passes.

| expression | what it measures |
|---|---|
| `row_count_between { min, max }` | the row count |
| `column_not_null_fraction_at_least { min }` | non-null share (an absent column is null) |
| `column_values_in_set { values }` | values outside the set |
| `column_matches_regex { pattern }` | values not matching |
| `column_between { min, max }` | non-numeric or out-of-range values |
| `column_unique` | duplicate non-null values |
| `column_type_is { ty }` | values of another JSON type |
| `referential_integrity { left, right, min_hit_rate }` | join hit rate inside one table |
| `freshness { column, max_age_secs, now_unix }` | age of the newest timestamp |
| `index_term_exists { term, df_min, df_max }` | a term's document frequency in the term directory |
| `term_directory_doc_count_agrees` | directory totals vs the segment table (the posting-count/doc-count agreement) |
| `posting_completeness` | every named segment present and openable, every bucket ordinal in range |
| `manifest_face_digests_match_sealed` | the sealed ontology account vs the faces recomputed now |
| `index_freshness` | term directory and posting pack bound to the shard's head |
| `document_json_schema { schema }` | documents against a JSON Schema (documented subset) |
| `dataset_unchanged_from { digest, max_distance }` | profile distance from a named baseline |

Every evaluator is a Rust function over a `Dataset`: rows (a table or document collection), the
sealed `OntologyManifest` account, and an `IndexView` of a shard (term directory, posting pack,
segment presence). The index checks run against the same durable index the search path reads.

## The profile

`TableProfile { table, row_count, columns, manifest_digest }`, one `ColumnProfile` per column:

* `count`, `nulls`, `distinct` (exact set, merges by union), `min`, `max`, per-type counts;
* `statfold::Moments` for the numeric mean/variance;
* `statfold::DdSketch` (alpha 0.01) for the distribution.

All of these are monoids, so a profile of shards merges in any order (the moments merge is
commutative up to floating-point rounding, statfold's own stated contract; the discrete parts
are exact). A profile is recorded as a `metric` with value = row count and the profile JSON in
the metric's `payload` field: the five record kinds are kept.

## Drift, pre-registered

`profile_diff(old, new)` compares each column as a probability distribution plus a null mass and
uses **total variation**, `TV(p,q) = ½ Σ |pᵢ − qᵢ| ∈ [0,1]`:

* numeric: 33 evenly spaced quantile probes from the sketch, 32 equal-width bins of the pooled
  range, plus the null mass;
* categorical: uniform over the exact distinct set, plus the null mass;
* a column on one side only, or a type change between numeric and non-numeric: `1.0`.

**The threshold is 0.25**, decided before the implementation: a column drifts when `TV > 0.25`,
and the dataset drifts when any column does. The alternative (Jensen–Shannon) was not used
because TV is bounded, needs no logarithms, and reads as "the share of mass that moved".

A drift report becomes a validation run whose `dataset_digest` is the NEW profile's manifest
digest and whose `config_digest` is the digest of the expectation `unchanged from <old manifest
digest>`.

## Stability between validation sets

`stability::compare(reference, current)` reads two validation sets against each other. A
validation set is a list of scored rows - `ScoredRow { source, score, label }` - and the read is
per source, because a shift in one source is not a shift in another.

**Population stability index (PSI)** compares the score distribution of one source between the
two sets. The bins are the reference's quantiles (ten), with shares `e_i` (reference) and `a_i`
(current):

```text
PSI = Σ_i (a_i − e_i) · ln(a_i / e_i)
```

Every share is floored at `1e-6` first, so an empty bin stays finite. The **threshold is 0.25**,
decided before the implementation: below 0.1 is noise, 0.1–0.25 is mild, above 0.25 the
distribution has materially moved.

**A constant reference has no bins to compare.** When every reference score is the same value,
every quantile edge is that value too, so the binning separates nothing: a current set shifted
anywhere above it lands in the same last bin and the raw formula reads `0.0` - "no shift" -
which is false. PSI therefore returns the documented cap `PSI_CONSTANT_REFERENCE_CAP` (`+inf`)
whenever the reference has zero variance, for an identical current set as much as a shifted one:
no comparison is defined against a point mass, and identity is what the set digests answer. The
cap is above every threshold, so the source is reported as shifted and its run outcome fails
rather than passing silently. The rank-AUC read is unaffected - it ranks within each set and
never reads the reference's spread.

**Rank-ordered AUC** is the area under the ROC curve of the label ranked by the score - the
Mann–Whitney statistic with ties averaged:

```text
AUC = (Σ_{positive rows} rank − n₁(n₁ + 1) / 2) / (n₁ · n₀)
```

`0.5` is a coin, `1` is every positive above every negative, and it is unmeasured (`None`) when a
set has one class. The **rank-AUC delta** is `current − reference`; a ranking has moved when
`|delta| > 0.01`. A source present on one side only is named in `one_sided`, never scored.

A stability report becomes a validation run (`StabilityReport::to_run`) whose `dataset_digest`
is the current set's canonical digest - the rows' source, score bits and label, sorted and
hashed - and whose `config_digest` is the digest of the two thresholds.

## Generated expectations

`Proposal::from_profile` proposes: row count within ±10%, per column the observed type, the
observed non-null fraction, the observed numeric range or value set / shape regex, and
uniqueness when every value differed. A proposal is a document: a human accepts, edits or
rejects it. `Proposal::accept` yields an `AcceptedSuite`, which is a versioned document with its
own digest and a **manifest face** (`seal_face("validation.suite", …)`), so the accepted set is
part of the sealed account like any other face. The regression test profiles a table, accepts
the proposal, changes the table (a new value outside the set, a null, extra rows) and shows the
accepted set fails on the change.

## Results are experiment records

A validation run is a `run` with suite `validation`, target the checked table/index, model
`iotadb-validation`, `config_digest` = the expectation set's digest, and `dataset_digest` = the
profile/manifest digest. Every outcome is two `metric` records owned by that run:
`<id>.pass` (1/0) and `<id>.measured` (the null fraction, row count, df, distance, …). So
`already_ran` answers "was this expectation set already checked against this dataset version?",
and validation results are queryable beside every other experiment record (the MLflow adapter,
the agent-evals records) under the same `Fingerprint`.

## The lake-profile fixture

`src/validation/fixtures/lake_profile_1m.json` is the committed projection of two
`TableProfile`s of the deterministic synthetic corpus the lake benchmark harness generates
(`corpus_ingest::synthetic`, the generator `examples/lake_search_bench.rs` runs). It is not WET
data: the corpus is a pure function of the parameters recorded in the fixture (`docs`,
`seed_mix`/`seed_mul`, the LCG, and the algorithm constants), so the test **re-derives** it and
never downloads anything. The same fixture records the `profile_diff` report between the base
corpus and a second version whose tail is deterministically transformed (a null `warc_date`, a
changed marker set, a scaled numeric column, changed free text, and a column that appears), so
the drift is exercised, not only the identity.

The projection keeps low-cardinality columns as one exact row each and free-text columns as
**segment-level rows** in place of their exact value sets (which are millions of long strings,
never a fixture). Floating-point summaries are rounded to nine decimals in the projection; the
counts, distinct counts, lengths and value sets are exact. The 6M profile is a **run receipt**
(`measure_the_6m_lake_profile`) whose numbers belong in the PR body, never in the repository.

## Memory and the search index

* `source::memory_rows(dir, collection)` replays a memory journal's `.kvlog` AOF into documents
  and records, so the same vocabulary checks the memory stores (not-null, JSON Schema on the
  document shape, freshness).
* `IndexView::from_lake(lake, shard)` reads a shard's term directory, its bucket chunks, its
  `LXS3` segments and its posting pack. The index suite checks term/df, directory-vs-segment doc
  counts, posting completeness, the sealed face account and freshness against a real sealed
  index built by the corpus ingester.

## What was not taken from the list

* Great Expectations' Python DSL and its data-docs renderer: the vocabulary and the result
  document are taken, the implementation is not.
* TFDV's full schema inference: the profile and the drift comparison are taken; a protobuf
  schema and a serving-time anomaly detector are not.
* Cleanlab's label-error detection: it is model-adjacent and needs a classifier; the enum has
  room for an `eval` expectation later.
* A full JSON Schema implementation: a documented subset is checked (see
  `src/validation/json_schema.rs`), because the schemas iotadb produces use that subset.
