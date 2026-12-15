#!/usr/bin/env python3
"""Round-trip MLflow's own Python client against iotadb's MLflow tracking face.

The Rust fixture replay (`experiment::mlflow::tests::the_tracking_fixture_pairs_replay`)
proves the routes against transcribed request documents. This script is the other half of
the conformance harness: the real client, against a real listener, with its version and
every call's outcome recorded in a JSON receipt. It needs Python and `mlflow` (CPU-only,
`pip install mlflow`), so it is a manual / build-box check, never CI.

    # serve the face (unauthenticated, loopback) over a scratch data directory
    cargo run --example mlflow_tracking -- /tmp/mlflow-roundtrip 5000 &
    python3 scripts/mlflow-client-roundtrip.py --uri http://127.0.0.1:5000 --out receipt.json

Exit status is 0 only when every required call answered; artifact logging is recorded
but not required, because the client addresses artifacts through MLflow's artifact proxy
(`/api/2.0/mlflow-artifacts/...`), which the tracking face does not serve.
"""

import argparse
import json
import os
import sys
import tempfile
import time


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--uri", default=os.environ.get("MLFLOW_TRACKING_URI", "http://127.0.0.1:5000"))
    parser.add_argument("--out", default=None, help="write the receipt JSON here (default: stdout)")
    parser.add_argument("--experiment", default="roundtrip")
    args = parser.parse_args()

    import mlflow
    from mlflow.tracking import MlflowClient

    mlflow.set_tracking_uri(args.uri)
    client = MlflowClient(tracking_uri=args.uri)

    receipt = {
        "tracking_uri": args.uri,
        "mlflow_version": mlflow.__version__,
        "measured_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "calls": {},
        "checks": {},
        "required_failures": [],
    }

    def call(name, fn, required_call=True):
        try:
            value = fn()
            receipt["calls"][name] = {"status": "ok"}
            return value
        except Exception as error:  # noqa: BLE001 - the receipt records the client's own error
            receipt["calls"][name] = {"status": "failed", "error": f"{type(error).__name__}: {error}"}
            if required_call:
                receipt["required_failures"].append(name)
            return None

    experiment_id = call("create_experiment", lambda: client.create_experiment(args.experiment))
    if experiment_id is None:
        # A re-run against the same store: the experiment already exists.
        found = call("get_experiment_by_name", lambda: client.get_experiment_by_name(args.experiment))
        experiment_id = found.experiment_id if found is not None else None
        if experiment_id is not None and "create_experiment" in receipt["required_failures"]:
            receipt["required_failures"].remove("create_experiment")
    if experiment_id is None:
        print(json.dumps(receipt, indent=2, sort_keys=True))
        return 1
    receipt["experiment_id"] = experiment_id

    model_tag = "model"
    tags = {
        model_tag: "foldtrain-ridge",
        "dataset": "sha256:roundtrip-dataset",
        "mlflow.source.name": "scripts/mlflow-client-roundtrip.py",
        "mlflow.project.entryPoint": "roundtrip",
    }
    run = call("create_run", lambda: client.create_run(experiment_id, run_name="run-1", tags=tags))
    if run is None:
        print(json.dumps(receipt, indent=2, sort_keys=True))
        return 1
    run_id = run.info.run_id
    receipt["run_id"] = run_id

    call("log_parameter", lambda: client.log_param(run_id, "train.ridge", "0.001"))
    call("log_parameter", lambda: client.log_param(run_id, "train.order", "3"))
    call("log_metric", lambda: client.log_metric(run_id, "train_accuracy", 0.97, step=0))
    call("log_metric", lambda: client.log_metric(run_id, "train_accuracy", 0.99, step=1))
    call("set_tag", lambda: client.set_tag(run_id, "note", "roundtrip"))
    call("update_run", lambda: client.update_run(run_id, status="FINISHED"))

    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as artifact:
        artifact.write('{"roundtrip": true}\n')
        artifact_path = artifact.name
    try:
        call("log_artifact", lambda: client.log_artifact(run_id, artifact_path), required_call=False)
    finally:
        os.unlink(artifact_path)

    fetched = call("get_run", lambda: client.get_run(run_id))
    if fetched is not None:
        data = fetched.data
        receipt["checks"]["param_train_ridge"] = data.params.get("train.ridge")
        receipt["checks"]["metric_latest"] = data.metrics.get("train_accuracy")
        receipt["checks"]["tag_note"] = data.tags.get("note")
        receipt["checks"]["status"] = fetched.info.status
        receipt["checks"]["identity_tags"] = sorted(
            [key, data.tags.get(key)]
            for key in (model_tag, "dataset", "mlflow.source.name", "mlflow.project.entryPoint")
        )
        expected = {"param_train_ridge": "0.001", "metric_latest": 0.99, "tag_note": "roundtrip"}
        for name, want in expected.items():
            if receipt["checks"][name] != want:
                receipt["required_failures"].append(f"get_run.{name}")

    # runs/search is required unfiltered; the filter subset is recorded per clause, because a
    # filter the server does not implement must be visible in the receipt, not silently empty.
    search = call(
        "search_runs",
        lambda: client.search_runs([experiment_id], order_by=["metrics.train_accuracy DESC"], max_results=5),
    )
    if search is not None:
        ids = [r.info.run_id for r in search]
        receipt["checks"]["search_hits"] = len(ids)
        receipt["checks"]["search_found_run"] = run_id in ids
        receipt["checks"]["search_first_run_id"] = ids[0] if ids else None
        if run_id not in ids:
            receipt["required_failures"].append("search_runs")
    filters = {
        "param_dotted": "params.train.ridge = '0.001'",
        "tag_dotted": "tags.dataset = 'sha256:roundtrip-dataset'",
        "metric": "metrics.train_accuracy > 0.98",
        "param_and_tag": "params.train.ridge = '0.001' and tags.dataset = 'sha256:roundtrip-dataset'",
        "param_backticked": "params.`train.ridge` = '0.001'",
    }
    receipt["checks"]["filtered_search_hits"] = {}
    for name, filter_string in filters.items():
        hits = call(
            f"search_runs[{name}]",
            lambda filter_string=filter_string: client.search_runs(
                [experiment_id], filter_string=filter_string, max_results=5
            ),
            required_call=False,
        )
        receipt["checks"]["filtered_search_hits"][name] = None if hits is None else len(hits)

    history = call("get_metric_history", lambda: client.get_metric_history(run_id, "train_accuracy"))
    if history is not None:
        receipt["checks"]["metric_history"] = [(m.step, m.value) for m in history]
        if receipt["checks"]["metric_history"] != [(0, 0.97), (1, 0.99)]:
            receipt["required_failures"].append("get_metric_history")

    receipt["ok"] = not receipt["required_failures"]
    text = json.dumps(receipt, indent=2, sort_keys=True)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as handle:
            handle.write(text + "\n")
        print(f"receipt: {args.out} (mlflow {mlflow.__version__}, ok={receipt['ok']})")
    else:
        print(text)
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
