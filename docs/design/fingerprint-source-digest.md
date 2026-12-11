# The source digest on the experiment fingerprint

Status: design + failing-first tests (item 454). The record-layer change is small; what it changes
is the meaning of "the same experiment".

## What it is

`schema::Fingerprint` answers *what experiment was run*. It already separates

- `config_digest` - how it was configured (binary + instrument),
- `dataset_digest` - what it measured,

and it deliberately carries **no source-format field**: the format a record was absorbed from must
never enter the key, or "did we already run this?" would only answer inside one format.

`source_digest` is not a format. It is the third identity: **the code that produced the run**,
content-addressed. Two runs of the same suite on the same dataset with the same configuration but
different code are not the same experiment, and before this field the record said they were.

## Where it sits in the tuple

```
Fingerprint { suite, target, model, config_digest, dataset_digest, source_digest }
key = sha256( suite \0 target \0 model \0 config_digest \0 dataset_digest [\0 source_digest \0] )
```

The digest is the last field, and it is appended to the key **only when it is known**:

- unknown (`UNKNOWN`, the existing sentinel) - the key is byte-for-byte the key the five-field
  tuple produced. Nothing already in the record is re-keyed, so `already_ran` keeps answering for
  every historical run.
- known - one more NUL-terminated field. It can never equal an unknown key, so an unproven code
  identity cannot answer "yes".

This is the existing fail-closed rule applied to one more position: `unknown` only matches
`unknown`.

## How it is computed

`experiment::source_digest::source_digest(&[paths])`:

1. for each crate path, walk it (sorted), skipping `.git`, `target`, `node_modules`,
   `__pycache__`, `.venv` - a VCS store, build output or installed dependency is not code the run
   built from;
2. each regular file contributes `(crate label, path inside the crate, sha256 of its bytes)`;
3. sort the triples and sha256 them, NUL-separated.

Absolute paths never enter it, so the same code hashes the same in any checkout on any machine.
An unreadable path is an error, never a partial digest.

## Every consumer the field touches

| consumer | what changes |
|---|---|
| `schema::Fingerprint` | the field; `new` defaults it to `UNKNOWN`; `with_source_digest` sets it; `key` appends it when known |
| `schema::RunRecord` | a denormalised `source_digest` column beside `config_digest` / `dataset_digest`; `#[serde(default)]` keeps every record written before the field readable |
| `writer::already_ran` | no code change - it queries by `key()`; its answer changes exactly when the caller supplies a digest |
| `bin/experiment_record already-ran` | a repeatable `--source <path>` that computes the digest from crate paths |
| adapters (`peregrine`, `caretaker`, `agent_evals`, `experiments_bin`, `mlflow`) | **not wired**: none of their inputs names crate paths, so each keeps `UNKNOWN` and its key is unchanged. Wiring one is a separate, per-format decision |
| `mlflow::service::fingerprint_of` | rebuilds a `Fingerprint` from the stored run columns; it reads the new column once a record carries it |
| `validation::Validator::fingerprint` | unchanged: its source is a validation config, not a code tree |
| `docs/EXPERIMENT-RECORD.md` | the run row and the key derivation |

## What it does not claim

- **Not data provenance.** It says which code ran, not which data it read; `dataset_digest` is
  that, separately.
- **Not a dependency graph.** Only the paths the caller names are hashed. A crate that resolves a
  dependency to a different revision without its own tree changing is invisible here - the
  lockfile is part of the path, so pass it (a file root is hashed too).
- **Not a build identity.** Two builds of the same source are the same digest by design; the
  binary's own hash stays in `Identity::binary_sha256`.

## Tests (failing first)

- `schema::tests::a_known_code_digest_rekeys_and_an_unknown_one_keeps_the_legacy_key` - the legacy
  key is pinned by value; a known digest changes it; an empty digest stays the sentinel.
- `schema::tests::records_written_before_the_code_digest_still_read` - JSON without the field
  parses to `UNKNOWN` for both `RunRecord` and `Fingerprint`, and keeps the legacy key.
- `source_digest::tests::a_changed_source_changes_the_digest_and_an_unchanged_one_does_not` - the
  done-means row.
- `source_digest::tests::build_outputs_and_vcs_stores_do_not_enter_the_digest`.
- `source_digest::tests::the_digest_is_order_independent_and_crate_labelled`.
- `source_digest::tests::an_unreadable_path_fails_closed`.
