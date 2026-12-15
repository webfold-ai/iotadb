# MLflow tracking over the experiment record

`iotadb::experiment::mlflow` answers MLflow's tracking REST API from the experiment record, and
`iotadb::experiment::adapters::mlflow` absorbs MLflow's file store into the same record. There is
no second store and no second identity: a run logged by MLflow and a run read from `mlruns/`
produce the same [`Fingerprint`], so `already_ran` answers across them.

The protocol is MLflow 2.x (`mlflow/server/handlers.py` and `mlflow/protos/service.proto`). The
envelope is MLflow's, including its error document:

```json
{ "error_code": "INVALID_PARAMETER_VALUE", "message": "..." }
```

## The record it writes

| MLflow | the record | id |
|---|---|---|
| experiment | the fingerprint's **suite**, plus `experiment` annotations for `name`, `artifact_location`, `lifecycle_stage`, `creation_time`, `tag:<key>` | `experiment:<experiment_id>` |
| run | `RunRecord` | `mlflow:<run_id>` |
| nested run (`mlflow.parentRunId`) | `AttemptRecord` on the parent | `<parent>#<index>` |
| metric | `MetricRecord` with `step` and `timestamp_ms` | `<owner>\|<key>\|<step>\|<timestamp>\|<value digest>` |
| param | `AnnotationRecord` kind `param` | `<owner>\|param\|<key>\|<value digest>` |
| tag | `AnnotationRecord` kind `tag` | `<owner>\|tag\|<key>\|<value digest>` |
| run-info update (status, end time, name) | `AnnotationRecord` kind `info` | `<owner>\|info\|<key>\|<value digest>` |
| artifact | `ArtifactRecord`; the bytes go to the lake's content-addressed chunk store | `<owner>/<role>` |

`AnnotationRecord` is the sixth record kind: params, tags and info updates are neither measurements
(`metric`) nor files (`artifact`), and forcing them into either would corrupt that kind's meaning.
They are appended as events, so the latest value for a key wins by revision, a re-set to the same
value is a no-op, and the event log remains the write-ahead log for them too.

## The Fingerprint

```
fingerprint = sha256( suite \0 target \0 model \0 config_digest \0 dataset_digest )
```

| field | MLflow source |
|---|---|
| `suite` | the experiment's name |
| `target` | `mlflow.project.entryPoint`, else the basename of `mlflow.source.name` |
| `model` | the `model` tag, else the `model` parameter |
| `config_digest` | `sha256` over the parameters sorted by key, each `key=value` + NUL; `unknown` when there are none |
| `dataset_digest` | the dataset input's `dataset.digest`, else the `dataset` / `mlflow.dataset.digest` tag; a non-digest value is itself digested |

The file-store adapter (`adapters/mlflow.rs`) derives the same five fields from `meta.yaml`,
`params/`, `tags/` and `inputs/<id>/dataset.json`, so absorbing a completed MLflow run and logging
it over HTTP agree. The field extraction is one function, `fingerprint::Identity`: the model is
the `model` tag else the `model` parameter, and the dataset is a read input digest else the
`dataset` / `mlflow.dataset.digest` tag. Both faces build that identity; neither re-derives a
field on its own.

**A run is created before its params arrive**, so the fingerprint stored in the `RunRecord` is the
one known at creation. `MlflowService::already_ran` answers from two paths and deduplicates their
union: the writer's fingerprint index (where the file-store adapter's runs are keyed by their
final fingerprint) and a recomputation of each tracking run's canonical fingerprint from its
annotations. So a run logged over HTTP, a run absorbed from `mlruns/`, and a run another adapter
wrote are all found by the same key.

## The endpoints

| route | writes | answers |
|---|---|---|
| `POST /api/2.0/mlflow/experiments/create` | `experiment` annotations | `{ "experiment_id": "<id>" }` |
| `GET /api/2.0/mlflow/experiments/get-by-name?experiment_name=` | — | `{ "experiment": Experiment }` |
| `POST /api/2.0/mlflow/runs/create` | `RunRecord` (+ `AttemptRecord` when nested) | `{ "run": Run }` |
| `POST /api/2.0/mlflow/runs/log-metric` | `MetricRecord` | `{}` |
| `POST /api/2.0/mlflow/runs/log-parameter` | `AnnotationRecord(param)` | `{}` |
| `POST /api/2.0/mlflow/runs/log-batch` | any of the three, one append | `{}` |
| `POST /api/2.0/mlflow/runs/set-tag` | `AnnotationRecord(tag)` | `{}` |
| `POST /api/2.0/mlflow/runs/update` and `/runs/update-info` | `AnnotationRecord(info)` | `{ "run_info": RunInfo }` |
| `POST /api/2.0/mlflow/runs/log-artifact` (multipart) | `ArtifactRecord` + lake bytes | `{ "artifact_uri", "digest", "bytes" }` |
| `GET /api/2.0/mlflow/runs/get?run_id=` | — | `{ "run": Run }` |
| `POST /api/2.0/mlflow/runs/search` | — | `{ "runs": [Run], "next_page_token"?: "<offset>" }` |
| `GET /api/2.0/mlflow/metrics/get-history?run_id=&metric_key=` | — | `{ "metrics": [Metric] }` |
| `GET /api/2.0/mlflow/artifacts/list?run_id=&path=` | — | `{ "root_uri", "files": [FileInfo] }` |

Pagination is MLflow's `page_token`/`next_page_token` contract; this server's token is the decimal
offset of the next page.

## What round-trips

- Experiment: name, id, artifact location, lifecycle stage, tags, creation/update times.
- Run: id, name, user, status, start/end time, artifact URI.
- Params, and tags (the latest value per key).
- Metric **history** with MLflow's own `step`, `timestamp` and logging order; `runs/get` shows the
  latest value per key, by `(step, timestamp, revision)`.
- Artifact bytes: the record stores the sha256 and the size, and the lake stores the bytes by
  content address, so a read-back is byte-identical.
- Search by experiment id, with the filter subset `params.k = 'v'`, `tags.k = 'v'` and
  `metrics.k <op> n` joined by `and`, and `order_by` on those three namespaces.

## What is lossy, stated

- **Experiment ids are derived, not MLflow's counters**: `Default` is `"0"`, every other name is
  `x<12 hex of sha256(name)>`. They are stable across restarts, but they are not the small integers
  an `mlruns/` directory uses.
- **Tags are last-wins**: MLflow keeps one value per tag key, and so does this; there is no tag
  history.
- **Dataset inputs** are read for the fingerprint and are not returned in `runs/get` (`inputs` is
  omitted). The dataset tags/digest survive on the run. There is no `runs/log-inputs` route yet, so
  over HTTP a dataset can only arrive as a tag; a run whose dataset exists only under
  `inputs/<id>/dataset.json` has that part of its identity visible to the file-store face alone.
- **The artifact URI is logical** (`mlflow-artifacts:/…`): the bytes are in the lake, not on the
  client's filesystem, so a client that resolves the URI as a local path cannot fetch them that way,
  and the client's artifact upload goes to MLflow's artifact proxy
  (`/api/2.0/mlflow-artifacts/...`), which this tracking face does not serve: `log_artifact` over
  the Python client is a 404, while `runs/log-artifact` (multipart) answers when called directly.
- **A backtick-quoted field name in a search filter is not parsed**: `params.k = 'v'` matches,
  ``params.`k` = 'v'`` matches nothing. Quote-free names are the supported subset.
- **Run deletion / lifecycle transitions** (`runs/delete`, `restore`) are not implemented; every
  run is `active`.
- **Experiment tags with list values** have no representation: an MLflow tag value is a string. A
  client that sends a list gets `INVALID_PARAMETER_VALUE`, never a silent drop.

## What is refused

- Changing a parameter that already has a different value (`INVALID_PARAMETER_VALUE`) — MLflow's
  own rule.
- A status that is not `SCHEDULED`, `RUNNING`, `FINISHED`, `FAILED` or `KILLED`.
- A filter or `order_by` clause on a namespace this server does not implement
  (`INVALID_PARAMETER_VALUE`), rather than ignoring it and returning unfiltered runs.
- An unknown run or experiment (`RESOURCE_DOES_NOT_EXIST`).
- An artifact upload that is not multipart with `run_id` and `file` fields.

## Auth

The HTTP face sits behind iotadb's existing edge face: one `DurableRel::check` per request, the
same check the Iceberg catalog runs. There is no second policy engine. MLflow's
`Authorization: Bearer <token>` (or an edge-injected `X-MLflow-Principal`) is the principal; a bare
subject is normalised to `user:<subject>`. The relations are `read` and `write` on `mlflow`, or on
`experiment:<name>` / `run:<run_id>` for the routes that name one.

Every route is guarded by one middleware on the router (`runs/log-*`, `runs/set-tag`,
`runs/update`, `runs/update-info`, `runs/log-artifact`, `metrics/get-history` and
`artifacts/list` used to be unguarded). No credential is `401` with `www-authenticate: Bearer`; a
credential without the relation is `403`. `MlflowAuth::AllowAll` exists only for an explicit
unauthenticated run, and the fixture replay runs under it.

## The conformance harness

`tests/fixtures/mlflow/tracking.json` is one request/response pair per route, replayed in order
against one fresh server by `experiment::mlflow::tests::the_tracking_fixture_pairs_replay`. Each
pair is compared **field by field** (an extra field is a mismatch too); only fields something
outside this server mints (`creation_time`, `last_update_time`) are declared volatile and compared
for presence and type. `UPDATE_FIXTURES=1` regenerates the responses from what the server actually
answered, so a fixture is a real answer rather than a hand-written guess.

The request documents are transcribed from the MLflow 2.x tracking API; the other half of the
harness runs the real client. `examples/mlflow_tracking` serves the face on a TCP port and
`scripts/mlflow-client-roundtrip.py` drives MLflow's own Python client against it, writing a JSON
receipt of every call's outcome (`scripts/mlflow-roundtrip.sh` runs both). Measured on the build
box on 2026-12-15 with **mlflow 3.18.1**: `create_experiment`, `create_run`, `log_metric`,
`log_parameter`, `set_tag`, `update_run`, `get_run`, `search_runs` and `get_metric_history` all
answered, and the record read back carried the params, the latest metric, the tag and the
identity tags (the receipt is `measurements/mlflow-client-roundtrip.json`). Two calls did not:
`log_artifact` is addressed by the client through MLflow's artifact proxy
(`/api/2.0/mlflow-artifacts/...`), which the tracking face does not serve (404
`ENDPOINT_NOT_FOUND`), and a filter that backtick-quotes a parameter key (``params.`k` = 'v'``)
matched nothing while the same key unquoted matched (see the lossy list).

## Out of scope: the model registry

`registered-models/*` and `model-versions/*` are **not** implemented here. A registered model is
not a run: it is a named, versioned artifact lineage, which belongs to freighter and is keyed by
the same fingerprint, not to a run record. They are the named follow-up. The router's fallback
answers MLflow's `ENDPOINT_NOT_FOUND` for them; nothing is silently ignored.
