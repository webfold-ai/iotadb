# The experiment record — `iotadb.experiment/1`

One place where a run of anything is recorded. Six formats are absorbed into one
schema with five measurement kinds plus annotations, written through one writer, into iotadb's own faces.

Code: `src/experiment/` (schema, adapters, writer) and `src/bin/experiment_record.rs` (the CLI).

---

## 1. Why this exists

Four systems each kept their own record of "a run", in four shapes, none of them durable in the
same way:

| source | shape | what it had |
|---|---|---|
| peregrine-agent `crates/intent/artifacts/` | a directory tree | per-trial `events.jsonl` with a tamper-evident `.chain` digest, `transcript.json`, `patch/`, `result.json`, `stats.db`, `stats-cost.json`; per-run `harness.json` / `eval.json` / `report.json` |
| caretaker-evidence | a JSONL stream | ED25519-signed events, 15 kinds, plus the QA row shapes (`qa_run`, `qa_visual`, `qa_baseline`, `qa_finding`, `qa_publication`) |
| agent-evals | one `MetricsReport`, or one promptfoo results export | `benchmark_id`, `runner`, `queries*`, phases, tokens, tools, system usage, per-query samples; promptfoo's `evalId`, per-result pass/fail and stats |
| the experiment binaries | a binary's stdout | a human report: `label: value` lines, and for the evolve bins `→ … [verdict]` candidate lines |
| MLflow | `mlruns/` file store | `meta.yaml`, `params/`, `metrics/`, `tags/`, `artifacts/`, `inputs/` |
| ATIF v2.0 / Harbor (`atif-v2`) | `.atif.jsonl`, `.atif-e.jsonl`, v1.x `trajectory.json`, or Harbor trial/job dir | consolidated trajectories, streaming event logs with `response_id` dedup and branching, Harbor `result.json` verifier rewards, and inner extension metadata |

Nobody could ask "did we already run this?" across them, because the identity of a run lived in
four different vocabularies and in four different directories.

The record answers that with **one key** and **one writer**.

---

## 2. The schema

Five measurement kinds, plus the annotation kind that carries what a tracking client attaches to a run without measuring it. Every record carries `schema = "iotadb.experiment/1"` and an id derived from the
source's own identity, so re-absorbing a source is a no-op rather than a second copy.

| kind | one record is | id | key columns |
|---|---|---|---|
| **run** | one invocation of a benchmark or experiment | `<format>:<source run id>` | `suite`, `target`, `model`, `config_digest`, `dataset_digest`, `source_digest`, `fingerprint`, `source_format`, `source_ref`, `started_at`, `finished_at`, `status`, `score`, `score_units`, `n_attempts`, `k`, `split`, `strata`, `identity` |
| **attempt** | one repetition or trial inside a run | `<run_id>#<index>` | `run_id`, `shard_id`, `index`, `task`, `terminal`, `reward`, `wall_ms`, `graded`, `grading_status`, `model`, `binary_sha256`, `instrument_sha256`, `source_sha256`, `patch_sha256`, `chain_head`, `chain_verified`, `chain_count`, `events`, `started_at`, `finished_at` |
| **shard** | one separately-reportable slice of a run's work | `<run_id>@<index>` | `run_id`, `index`, `kind`, `host`, `replica`, `status`, `items`, `started_at`, `finished_at` |
| **artifact** | one file or blob the run produced or consumed | `<owner>/<role>#<n>` | `owner_id`, `role`, `media_type`, `bytes`, `digest` (sha256), **`integrity`**, `chunk_hash`, `source_path` |
| **metric** | one measured number | `<owner>\|<name>` | `owner_id`, `owner_kind`, `name`, `value`, `unit`, `higher_is_better`, `step`, `timestamp_ms` |
| **annotation** | one key/value a tracking client attaches to a run: a parameter, a tag, or a run-info update | `<owner>\|<annotation>\|<key>\|<value digest>` | `owner_id`, `annotation` (`param`/`tag`/`info`), `key`, `value` |

`integrity` is the **artifact integrity column**: the tamper-evident value the *source* published
for that artifact — the peregrine digest-chain head, the caretaker ED25519 signature. It is a
column on the artifact row, not a second store.

### The faces it lands on

| face | what the record puts there |
|---|---|
| **row** | one row per record: `(experiment.<kind>, <id>)` → the chunk hash of the record's canonical JSON. The record *is* a chunk: content-addressed, deduplicated for free. |
| **edge** | run → attempt, run → shard, owner → artifact, owner → metric, owner → annotation. |
| **posting** | `fingerprint:<key>` → the run that last carried it; `run:<id>` → itself. |
| **count** | the column face's fold accumulator: `(metric:<name>, <suite>)` → `CountStat { sum, sum_sq, n }` — the metric history per suite, folded. |
| **time index** | the run's timeline, committed with an `IndexInput::time` zone map, so "which runs happened in this window" is a **prune** (`time_segments`), not a scan. |
| **vector** | **not used, deliberately.** An experiment record carries measurements, not embeddings. Stating that is part of the schema. |

### The fingerprint — the key

```
fingerprint = sha256( suite \0 target \0 model \0 config_digest \0 dataset_digest [\0 source_digest \0] )
```

It carries **no source-format field**. That is the whole point: the same experiment recorded by
two different tools produces the same key, so the query spans formats instead of being scoped to
one.

`source_digest` is the third identity beside configuration and dataset: the digest of the **code**
the run built from, computed by `source_digest::source_digest(&[crate paths])` (sha256 over each
file's crate label, path inside the crate and content hash, sorted). It is a code digest, not a
source format. It is appended to the key only when it is known, so a fingerprint that cannot say
which code it ran keeps the exact key it had before the field existed and every run already in
the record stays findable; a known code digest never matches an unknown one.

Fail-closed: a field a source cannot supply is the sentinel `unknown`, and a fingerprint with
`unknown` in a position only matches another fingerprint with `unknown` in the *same* position. A
missing field can never turn into a false "yes, we already ran this".

### The query

```sh
experiment_record already-ran --data-dir <data-dir>/experiments \
    --suite domains/tiny --target base --model script/recorded \
    --config <sha256> --dataset <sha256>
```

answers across every format the record holds, and prints each prior run with its event-log
revision, its source format and its score.

---

## 3. The writer — one writer, and the durability order

```text
source ──adapter──▶ NormalizedRun ──▶ records ──▶ artifact bytes ──▶ SEAL (durable)
                                                              └──▶ WAL append (the ACK)
                                                                   └──▶ projection (rows/edges/posting/counts/time index)
```

1. **bytes** go into the lake's content-addressed chunk store and the lake is **sealed** — the
   bytes are on disk before anything is acknowledged;
2. **records** are appended to iotadb's event log — the append is fsync-before-reply, so a
   returned `Ok` means the record is durable, and the append is idempotent by event id, so
   re-absorbing the same source writes nothing;
3. the **projection** (rows/edges/posting/counts/time index) is updated in memory and sealed with
   the next batch.

A crash between 2 and 3 loses nothing: the event log is the source of truth and the projection is
rebuilt from it on the next open.

There is **one** write path. The adapters differ only in how they read their format; they
all produce the same `NormalizedRun`.

---

## 4. Migration notes — one per source format

### 4.1 peregrine-agent — `crates/intent/artifacts/`

| old path | new path |
|---|---|
| `crates/intent/artifacts/<campaign>/harness.json` | row `experiment.run` (`identity.*`, `suite`, `k`, `mode`) + artifact `harness.json` |
| `crates/intent/artifacts/<campaign>/run-N/eval.json` | shard `experiment.shard` (`<run>@<n>`, kind `repetition`) + metric `score` + artifact `eval.json` |
| `crates/intent/artifacts/<campaign>/run-N/report.json` | shard (`status`, `terminal_mix`) + attempts (`trials[]`) + artifact `report.json` |
| `crates/intent/artifacts/<campaign>/run-N/stats-cost.json` | metrics (`events`, `cost.total_usd`, cache tokens) + artifact `stats-cost.json` |
| `crates/intent/artifacts/<campaign>/run-N/stats.db` | artifact `stats.db` (bytes, content-addressed) |
| `crates/intent/artifacts/<campaign>/run-N/t*/trial_N/events.jsonl` | attempt + artifact `events.jsonl`; the `.chain` sidecar is **recomputed and verified** |
| `…/trial_N/events.jsonl.chain` | artifact `events.jsonl.chain`; `attempt.chain_head` / `chain_verified` / `chain_count` |
| `…/trial_N/result.json` | attempt (`reward`, `terminal`, `wall_ms`, `patch_sha256`, …) + artifact `result.json` |
| `…/trial_N/transcript.json` | artifact `transcript` |
| `…/trial_N/patch/*` | artifact `patch` (one per file) |

**Grain:** the campaign is the **run**; each `run-N` is a **shard** (a repetition); each
`trial_N` is an **attempt**.

**Identity mapping:** `suite` ← `harness.suite`; `target` ← `eval.job`; `model` ← `harness.model`
(falling back to the trials' model); `config_digest` ← `sha256(binary_sha256 ‖ instrument_sha256)`;
`dataset_digest` ← `source_sha256`.

**Integrity:** the chain is `head' = sha256(head ‖ '\n' ‖ line)`, folded over the event log's exact
line bytes, genesis `sha256("")`. The adapter **recomputes** it and records
`chain_verified = true` only when the recomputed head and count match the sidecar. A tampered
event log is therefore visible in the record, not hidden by it.

### 4.2 caretaker-evidence — the signed event stream

| old path | new path |
|---|---|
| `<stream>.jsonl` (one signed event per line) | run (the stream) + one attempt per event + one artifact per signed line |
| the event's `kind` | attempt `task` |
| the event's `result` / `decision` / `outcome` / `allowed` | attempt `terminal` |
| the event's `repository_id` / `tenant_id` | shard (`kind = repository`) + the fingerprint's `target` |
| the event's `policy_digest` | the fingerprint's `config_digest` |
| the event's `head_sha` / `commit` | the fingerprint's `dataset_digest` |
| the event's `signing_key_id` + `signature` | artifact `integrity` (`<key>:<signature>`) |
| every number the event carries | a metric on the attempt |
| the event's `ts` | the run's timeline (the time index zone map) |

**Grain:** the stream is the **run** (an audit of one change over time); each signed event is an
**attempt** at a control.

**Integrity:** the signature is **carried, not verified** — verification needs the signer's
public key, which lives in the operator's key registry, not in the stream. The record says what it
saw and does not claim it was checked.

**Not covered:** the QA row shapes (`qa_run`, `qa_visual`, `qa_baseline`, `qa_finding`,
`qa_publication`) live in a database table, not in a file, and are **not** part of this file
adapter. Their mapping is a separate step and is not claimed here.

### 4.3 agent-evals — one `MetricsReport`

| old path | new path |
|---|---|
| the captured stdout (`dataset=`, `benchmark=`, `family=`, `accuracy=` …) | run + metrics |
| the `---METRICS_REPORT---` JSON | the run's counters, phases, tokens, tools, system usage |
| `samples[]` with a `q=<n>` label | one **attempt** per query |
| `samples[]` without a `q=` label | a run-level metric (indexing, wall clock) |
| the dataset file the stdout names | artifact `dataset`; its sha256 is the fingerprint's `dataset_digest` |
| the captured stdout itself | artifact `stdout` |

**Grain:** the report is the **run**; a per-query sample is an **attempt**.

**Identity mapping:** `suite` ← the harness' `family` (`reasoning`, `code`, `vision`, …);
`target` ← `benchmark_id`; `model` ← `runner`; `config_digest` ← `unknown` (the report carries no
adapter version); `dataset_digest` ← the sha256 of the dataset file when it is still on disk,
otherwise `unknown`.

### 4.3b promptfoo — one exported eval

The same adapter reads promptfoo's exported results (`promptfoo eval -o results.json`), because
promptfoo is a harness we call rather than port. It is recognised by `evalId` plus a
`results.results` array.

| promptfoo | the record |
|---|---|
| the eval (`evalId`) | one **run**, id `agent-evals:promptfoo:<evalId>` |
| one entry of `results.results[]` | one **attempt**: `success` is the reward, `latencyMs` the wall time, `error` a failed terminal |
| `results.stats` | run metrics: `tests`, `successes`, `failures`, `errors`, `pass_rate`, `duration_ms`, `assertions_total` (from `results.stats.tokenUsage.assertions.total` - promptfoo 0.127 does not emit a top-level `assertions`), `tokens_*`, `cost_usd` (recorded even at 0 - a zero cost is a measured fact) |
| a result's `tokenUsage`, `cost`, `namedScores` | attempt metrics under the same names |
| the results file | artifact `results` |

An export with no test result carries no score and status `unknown`: it measured nothing, which is not the same as failing. A directory given to the adapter is filtered to files that parse as one of the two report shapes, so a sidecar (`results.json.meta.json`) or a log beside the export is skipped rather than failing the absorb.

**Identity mapping:** `suite` ← `promptfoo`; `target` ← the sidecar's `target`, else the
provider label (`ai-gateway`); `model` ← the sidecar's `model`, else the model segment of a
`<provider>:chat:<model>` provider id, else `unknown`; `config_digest` ← sha256 of the exported
promptfoo config; `dataset_digest` ← the sha256 of `config.tests` (the case set), so the key is
rebuildable from the results file alone. `evals/promptfoo/` holds the suite and `run.sh`.

### 4.4 The experiment binaries — a binary's stdout

| old path | new path |
|---|---|
| the captured stdout | run + artifact `stdout` |
| the `═══ title ═══` header | the fingerprint's `model` (the variant) |
| `label: value` lines | metrics (the first number of the value, with its unit) |
| `→ … [verdict]` lines | one **attempt** per candidate; the verdict is the attempt's `terminal` |
| `F <n>` / `acc <n>%` inside a candidate line | metrics on that attempt |
| an optional `meta.json` sidecar (`bin`, `model`, `argv`, `dataset`, `binary_sha256`, `source_sha256`) | the fingerprint's `target`, `model`, `config_digest` and `dataset_digest` |

**Grain:** the captured stdout is the **run**; each evolve candidate is an **attempt**.

**The sidecar is one contract, shared.** `<stdout>.meta.json` (or `meta.json` beside it) is read by
the **agent-evals** adapter as well, and it is what makes the two agree: the same stdout absorbed
through `agent-evals` and through `experiments-bin` yields the **same fingerprint**, because
the suite, the target, the model, the config digest and the dataset digest are all read the same
way. That is the cross-format case the query exists for: one measurement, two pipelines, one key.

**Limitation, stated:** a bin's stdout carries no configuration identity. Without a `meta.json`
sidecar, `config_digest` and `dataset_digest` are `unknown`, and "did we already run this?" means
"did we run this binary, in this variant, before" — the numbers behind it live in the metrics.
With the sidecar the answer is exact.

### 4.5 MLflow — the file store (`mlruns/`)

| old path | new path |
|---|---|
| `mlruns/<exp_id>/meta.yaml` (`name`) | the fingerprint's `suite` |
| `<run_id>/meta.yaml` | the run: `run_id`, `status`, `start_time`, `end_time`, `run_name`, `source_name` |
| `<run_id>/params/<key>` | the run's configuration (and `config_digest`) |
| `<run_id>/tags/<key>` and the `tags:` list in `meta.yaml` | the identity: `model`, `dataset`, `mlflow.parentRunId`, `mlflow.source.name`, `mlflow.source.git.commit` |
| `<run_id>/metrics/<key>` lines `timestamp value step` | one **metric** per line, carrying MLflow's own `step` and `timestamp_ms` |
| `<run_id>/artifacts/**` | one **artifact** per file, bytes sealed into the lake |
| `<run_id>/inputs/<id>/dataset.json` (`digest`) | the fingerprint's `dataset_digest` |
| a run whose `mlflow.parentRunId` names another | an **attempt** on that parent run |

**Grain:** one run directory is one run; the nested runs under it are its attempts.
The same mapping serves the tracking HTTP face (`iotadb::experiment::mlflow`), so a run logged
over MLflow's API and a run absorbed from `mlruns/` share a fingerprint. See
`docs/experiment/mlflow.md` for the endpoint table and what is lossy.

### 4.6 ATIF v2.0 and Harbor (`atif-v2`)

Format name: `atif-v2`.

Accepted shapes:

- Consolidated ATIF v2.0 `.atif.jsonl` files (`meta` line with `schema_version` starting `"ATIF-v2"` and `document_type`/`content_type` of `trajectories`, `trajectory`, or `consolidated`, plus `session`, `trajectory`, `step`, `action`, and `extension` records).
- Streaming ATIF v2.0 `.atif-e.jsonl` files (`meta` line with `document_type`/`content_type` of `events`, or headerless event streams), supporting official `EventRecord` envelopes (including `response_id` deduplication and `branch.after_event_id` displaced child trajectories) as well as flat lifecycle events (`session_start`, `trajectory_start`, `step_start`, `message`, `action_call`, `action_result`, `step_end`, `trajectory_end`, `session_end`).
- ATIF v1.x monolithic `trajectory.json` files (`schema_version` starting `"ATIF-v1."` with a `steps` array).
- Harbor trial directories with `result.json` plus a trajectory file directly in the trial directory or under `agent/` (preferring `.atif.jsonl` over `.atif-e.jsonl` over `trajectory.json`).
- Harbor job directories containing one or more trial subdirectories discovered recursively (optional job-level `result.json`).
- Standalone directories of ATIF files: non-ATIF sidecars (`*.meta.json`, `meta.json`, `config.json`, logs, unrelated JSON/JSONL) are skipped. Empty directories, corrupt JSON, unsupported schema versions, and missing trajectory records fail closed with `AdapterError::Shape`.

| ATIF v2.0 / Harbor | the record |
|---|---|
| session / trial / job | one `RunRecord` (`atif-v2:<id>` with `#` and `@` sanitized so owner-id splitting stays unambiguous) |
| each trial dir in a Harbor job | one `ShardRecord` (`kind = "trial"`) |
| each trajectory (including displaced branches and v1 subagents) | one `AttemptRecord` (`terminal`, `reward`, `wall_ms`, `graded`, `model`, `events`, `started_at`, `finished_at`, `shard_id`) |
| original source files | `SourceArtifact` with sha256 digest (`application/x-ndjson` for `.jsonl`, `application/json` for `.json`) |
| `final_metrics` / deduplicated step metrics | `MetricRecord`s: `tokens_prompt`, `tokens_completion`, `tokens_cached`, `tokens_total` (`input + output` without double-counting inclusive cache tokens), optional `tokens_cache_write` / `tokens_reasoning`, `cost_usd` (including `0.0`), `total_steps`, `total_llm_calls`, `total_duration_ms` |
| Harbor `verifier_result.rewards` / `com.harborframework.evaluation` breakdown | attempt `reward`, `score`, and `verifier_<name>` metrics; run mean `score` |
| RFC 3339 timestamps across meta, session, trajectory, steps, actions, events, and `result.json` | run `timeline` (UTC unix seconds, sorted and deduplicated) |

**Fingerprint fields** (fail-closed `unknown` when a source omits a field; `agent.name` is never used as `model`):

| field | precedence |
|---|---|
| `suite` | sidecar `suite`/`family` → Harbor job/trial `source`/`suite`/`job_name` → `com.harborframework.evaluation.{suite,benchmark}` → `ai.webfold.safety.family` → `ai.webfold.{telos,trace-ledger,trace_ledger}.{suite,family}` → v1 `extra.{suite,family,benchmark}` → `unknown` |
| `target` | sidecar `target`/`benchmark`/`benchmark_id` → Harbor `result.task_name` / `task_id.path` → `com.harborframework.evaluation.{target,task_id}` → `ai.webfold.{telos,trace-ledger,trace_ledger}.{target,task_id,benchmark_id}` → v1 `extra.{target,task_id,benchmark_id}` → `unknown` |
| `model` | sidecar `model` → trajectory `agent.model.name` / `agent.model_name` → step `model.name` / `model_name` → Harbor `config.agent.model_name` / `agent_info.model_info.name` → `unknown` |
| `config_digest` | sidecar `config_digest` → shared sidecar `config_digest(meta)` → extension/v1 `config_digest` → sha256 of canonical Harbor `config` JSON → `unknown` |
| `dataset_digest` | sidecar `dataset_digest` → sha256 of sidecar `dataset` file → extension/v1 `dataset_digest` → Harbor `result.task_checksum` → `unknown` |
| `source_digest` | sidecar/extension/v1 `source_digest` (or `--source` via `absorb_with_sources`) → `unknown` |

Because the adapter reads the shared `<file>.meta.json` / `meta.json` sidecar contract, an ATIF v2.0 run and an `agent-evals` run describing the same `(suite, target, model, config_digest, dataset_digest, source_digest)` yield the same fingerprint key.

**Extension annotations** (extracted only from inner `session`, `trajectory`, `step`, `action`, and top-level `extension` records — transport-only outer `event.extensions` are never promoted):

| namespace | stored `AnnotationRecord` |
|---|---|
| `org.opentelemetry.trace` | `tag` rows `org.opentelemetry.trace.trace_id`, `org.opentelemetry.trace.span_id`, `org.opentelemetry.trace.parent_span_id` |
| `com.harborframework.evaluation` | `tag` row keyed by namespace with canonical JSON value |
| `ai.webfold.trace-ledger` (and `ai.webfold.trace_ledger`) | `tag` row keyed by namespace with canonical JSON value |
| `ai.webfold.telos` | `tag` row keyed by namespace with canonical JSON value |

---

## 5. Controls this is bound to

| control | where | how this satisfies it |
|---|---|---|
| **MIG-4** — "New storage code MUST live in `bedrock::sangdb` or `bedrock::lorelake`. A crate MUST NOT re-create a `sangdb` or `lorelake` crate." | `rust-implementation-spec.md` §14 | The record is a face of the store itself: the writer uses the lake's chunk store, refs, manifests and the event log's journal. No new crate, no new store shape. |
| **MIG-1** — no `HashMap`/`Vec` as primary state (and the collector migration) | `rust-implementation-spec.md` §14, `~/projects/AGENTS.md` STORAGE RULE | The RAM-only `ExperimentStore` (four `wirefold::Table`s in a struct, no persistence, never wired) was **deleted, not wrapped**. The durable path is the event log + the lake. |
| **REG-1** — the benchmark contract: quality, speed and baseline on the same data; "the run MUST store the sample in sangdb" | `rust-implementation-spec.md` §15 | The record *is* that store: every absorbed run lands in it, with its baseline columns (`config_digest`, `dataset_digest`) kept on the row so a later comparison has a baseline to compare against. |
| **"Any durability claim needs a SIGKILL test through the real store — an ACK against an in-memory map is a false claim."** | `~/projects/AGENTS.md` | `src/experiment/writer.rs` tests: the writer is killed with SIGKILL *after* it acknowledged a record; the record must survive the kill. The same scenario against an in-memory map is the negative control and it loses the record. |
| **Anti-loop: one home per capability** | `~/projects/AGENTS.md`, the iotadb consolidation project | The RAM-only experiment store is gone; there is one experiment record and it is durable. |

---

## 6. What was replaced

`src/experiment.rs` was a RAM-only `ExperimentStore` — `runs`, `metrics`, `artifacts` and
`lineage` as four `wirefold::Table`s in a struct, with no persistence and, by its own doc, "never
wired in". A record that forgets on restart is the failure the durable faces exist to prevent, so
it was **deleted**. Its useful shape (run / metric / artifact / lineage) is now the durable
schema above; nothing outside the crate referenced it.

`Lorelake::read_segment_bytes` was added to the engine next to `read_segment`: the existing
accessor hands back a reference into RAM and so cannot serve a lake that was loaded from disk
(its chunks are *backed*, not resident). The record's time-window query needs the durable read, so
the durable accessor exists — one method, documented, no behaviour change to the old one.

---

## 7. The CLI

```sh
experiment_record ingest --data-dir D --format F --path P
experiment_record already-ran --data-dir D --suite S --target T --model M [--config C] [--dataset DS]
experiment_record runs --data-dir D
experiment_record window --data-dir D --from UNIX --to UNIX
```

Formats: `peregrine-agent`, `caretaker-evidence`, `agent-evals`, `experiments-bin`, `mlflow`, `atif-v2`.

---

## 8. Measured

Three columns (`REG-1`): quality, speed, baseline — on the same data.

### The tests

| | iotadb lib | iotadb-bm25 | iotadb-log | kleis | total |
|---|---|---|---|---|---|
| baseline (`de9a0da`, "absorb memoryfold") | 960 pass / 0 fail / 5 ignored | 5 | 74 / 12 ignored | 74 | **1113 pass / 0 fail** |
| after | 978 pass / 0 fail / 5 ignored | 5 | 74 / 12 ignored | 74 | **1131 pass / 0 fail** |

The 5 tests the RAM-only toy had were deleted with it; 23 durable-record tests were added
(schema, the four adapters' parsers, the writer, the SIGKILL test and its negative control, the
idempotent re-ingest, the tamper check, the time index).

`cargo clippy -p iotadb --lib --bins --tests`: **no finding in `src/experiment/` or
`src/bin/experiment_record.rs`**. The pre-existing findings elsewhere in the crate (the memoryfold
absorption left unused imports in `src/memory/`, `src/crud.rs`, `src/bom.rs`, …) are unchanged
and are the absorption PR's to fix, not this one's.

### The record, on real and faithful data

`ingest` of four sources into one record (the peregrine campaign and the draco bench log are
**real** files on this machine; the caretaker evidence stream and the agent-evals report are
**synthetic**, structurally faithful to the crates' own shapes and labelled as such):

```
ingested 1 run(s) from peregrine-agent: 472 record(s), 0 duplicate(s)
ingested 1 run(s) from experiments-bin: 16 record(s), 0 duplicate(s)
ingested 1 run(s) from caretaker-evidence: 19 record(s), 0 duplicate(s)
ingested 1 run(s) from agent-evals: 40 record(s), 0 duplicate(s)
ingested 1 run(s) from experiments-bin: 8 record(s), 0 duplicate(s)
```

| column | number | baseline |
|---|---|---|
| quality — the cross-format query answers | 2 prior runs for one fingerprint, one from `agent-evals` and one from `experiments-bin` | the record held 0 runs before this change (four formats, four stores) |
| quality — the time-window query answers by pruning | 1 run in `[1791098977, 1791099242]`, 0 in a window with no events | a scan of the records (no index) |
| quality — re-ingesting the same source | 472 records, **472 duplicates, 0 written** | a second copy of every run |
| speed — the whole five-source ingest (debug build) | 4.8 s for the 472-record campaign, ~0.1 s for the others | — |
| speed — the query | 2 prior runs in one event-log stream read (no scan of the record) | — |
| durability — SIGKILL after the acknowledgement | the acknowledged records survive the kill; the in-memory control loses everything | an in-memory `HashMap` (the control) |
