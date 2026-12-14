//! The MLflow tracking REST documents, as MLflow 2.x spells them.
//!
//! Transcribed from the MLflow tracking API (`mlflow/server/handlers.py` and the protobuf documents
//! under `mlflow/protos/service.proto` in the MLflow 2.x tree): snake_case JSON fields, numbers as
//! JSON numbers, optional fields omitted rather than sent as null where MLflow omits them. The
//! routes are in [`super`]; this module is only the wire shape.
//!
//! The conformance fixtures under `tests/fixtures/mlflow/` are the executable form of this file:
//! each pair is a request body and the response body MLflow's own client expects back.

use serde::{Deserialize, Serialize};

/// Where the tracking API is mounted, like MLflow's own base.
pub const API_BASE: &str = "/api/2.0/mlflow";

/// MLflow's run lifecycle statuses.
pub mod status {
    /// Queued, not started.
    pub const SCHEDULED: &str = "SCHEDULED";
    /// Executing.
    pub const RUNNING: &str = "RUNNING";
    /// Ended normally.
    pub const FINISHED: &str = "FINISHED";
    /// Ended with an error.
    pub const FAILED: &str = "FAILED";
    /// Killed by the user.
    pub const KILLED: &str = "KILLED";
}

/// MLflow's error codes, the ones this server can answer with.
pub mod error_code {
    /// A request field is malformed or missing.
    pub const INVALID_PARAMETER_VALUE: &str = "INVALID_PARAMETER_VALUE";
    /// A run id that is not in the record.
    pub const RESOURCE_DOES_NOT_EXIST: &str = "RESOURCE_DOES_NOT_EXIST";
    /// An experiment name that already exists.
    pub const RESOURCE_ALREADY_EXISTS: &str = "RESOURCE_ALREADY_EXISTS";
    /// No principal, or a missing grant.
    pub const PERMISSION_DENIED: &str = "PERMISSION_DENIED";
    /// The server failed while doing the work.
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
    /// A route this server does not implement.
    pub const ENDPOINT_NOT_FOUND: &str = "ENDPOINT_NOT_FOUND";
}

// ── experiments ─────────────────────────────────────────────────────────────

/// A tag on an experiment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentTag {
    /// The tag key.
    pub key: String,
    /// The tag value.
    pub value: String,
}

/// `POST /experiments/create`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateExperimentRequest {
    /// The experiment's unique name.
    pub name: String,
    /// Where its artifacts live. Optional; the server chooses when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_location: Option<String>,
    /// Experiment tags.
    #[serde(default)]
    pub tags: Vec<ExperimentTag>,
}

/// `POST /experiments/create` → 200.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateExperimentResponse {
    /// The new experiment's id, a string.
    pub experiment_id: String,
}

/// The experiment document MLflow returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experiment {
    /// The id, a string.
    pub experiment_id: String,
    /// The unique name.
    pub name: String,
    /// Where artifacts are stored.
    pub artifact_location: String,
    /// `active` or `deleted`.
    pub lifecycle_stage: String,
    /// The experiment's tags.
    #[serde(default)]
    pub tags: Vec<ExperimentTag>,
    /// Creation time (unix milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<i64>,
    /// Last update time (unix milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_time: Option<i64>,
}

/// `GET /experiments/get-by-name` → 200.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetExperimentByNameResponse {
    /// The experiment.
    pub experiment: Experiment,
}

// ── runs ────────────────────────────────────────────────────────────────────

/// One metric value in a run's data or history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    /// The metric name.
    pub key: String,
    /// The value.
    pub value: f64,
    /// When it was logged (unix milliseconds).
    pub timestamp: i64,
    /// The step it was logged at.
    pub step: i64,
}

/// One parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    /// The parameter name.
    pub key: String,
    /// Its value (always a string in MLflow).
    pub value: String,
}

/// One tag on a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTag {
    /// The tag key.
    pub key: String,
    /// The tag value.
    pub value: String,
}

/// The metadata half of a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    /// The run id (32 hex characters in MLflow).
    pub run_id: String,
    /// The deprecated alias MLflow still serialises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_uuid: Option<String>,
    /// The experiment the run belongs to.
    pub experiment_id: String,
    /// A human name for the run.
    #[serde(default)]
    pub run_name: String,
    /// Who created it.
    #[serde(default)]
    pub user_id: String,
    /// One of [`status`].
    pub status: String,
    /// When it started (unix milliseconds).
    pub start_time: i64,
    /// When it ended (unix milliseconds); 0 while running.
    #[serde(default)]
    pub end_time: i64,
    /// `active` or `deleted`.
    pub lifecycle_stage: String,
    /// Where its artifacts live.
    pub artifact_uri: String,
}

/// The measured half of a run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunData {
    /// The latest value of each metric.
    #[serde(default)]
    pub metrics: Vec<Metric>,
    /// The parameters.
    #[serde(default)]
    pub params: Vec<Param>,
    /// The tags.
    #[serde(default)]
    pub tags: Vec<RunTag>,
}

/// One tag of a dataset input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTag {
    /// The tag key.
    pub key: String,
    /// The tag value.
    pub value: String,
}

/// A dataset a run consumed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dataset {
    /// The dataset's name.
    #[serde(default)]
    pub name: String,
    /// Its digest (a content identity).
    #[serde(default)]
    pub digest: String,
    /// Where it came from (`path`, `delta`, ...).
    #[serde(default)]
    pub source_type: String,
    /// The source location.
    #[serde(default)]
    pub source: String,
    /// Its schema.
    #[serde(default)]
    pub schema: String,
    /// Its profile.
    #[serde(default)]
    pub profile: String,
}

/// A dataset with its inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetInput {
    /// Tags on the input.
    #[serde(default)]
    pub tags: Vec<InputTag>,
    /// The dataset.
    pub dataset: Dataset,
}

/// A run's inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInputs {
    /// The datasets it read.
    #[serde(default)]
    pub dataset_inputs: Vec<DatasetInput>,
}

/// One run, as MLflow returns it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    /// The metadata.
    pub info: RunInfo,
    /// The measurements.
    pub data: RunData,
    /// The inputs, when the client sent any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<RunInputs>,
}

/// `POST /runs/create`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateRunRequest {
    /// The experiment this run belongs to.
    pub experiment_id: String,
    /// Who is creating it.
    #[serde(default)]
    pub user_id: String,
    /// When it starts (unix milliseconds). The server uses now when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    /// Initial tags (including `mlflow.parentRunId` for a nested run).
    #[serde(default)]
    pub tags: Vec<RunTag>,
    /// A human name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_name: Option<String>,
}

/// `POST /runs/create` → 200.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateRunResponse {
    /// The run, as it now stands.
    pub run: Run,
}

/// `POST /runs/log-metric`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogMetricRequest {
    /// The run.
    pub run_id: String,
    /// The metric name.
    pub key: String,
    /// The value.
    pub value: f64,
    /// When it was measured (unix milliseconds).
    pub timestamp: i64,
    /// The step.
    pub step: i64,
}

/// `POST /runs/log-parameter`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogParamRequest {
    /// The run.
    pub run_id: String,
    /// The parameter name.
    pub key: String,
    /// Its value.
    pub value: String,
}

/// `POST /runs/set-tag`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTagRequest {
    /// The run.
    pub run_id: String,
    /// The tag key.
    pub key: String,
    /// The tag value.
    pub value: String,
}

/// `POST /runs/log-batch`: metrics, params and tags in one call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LogBatchRequest {
    /// The run.
    pub run_id: String,
    /// The metrics.
    #[serde(default)]
    pub metrics: Vec<Metric>,
    /// The parameters.
    #[serde(default)]
    pub params: Vec<Param>,
    /// The tags.
    #[serde(default)]
    pub tags: Vec<RunTag>,
}

/// `POST /runs/update` (also served as `/runs/update-info`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRunRequest {
    /// The run.
    pub run_id: String,
    /// The new status, one of [`status`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The end time (unix milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    /// The new run name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_name: Option<String>,
}

/// `POST /runs/update` → 200.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRunResponse {
    /// The updated metadata.
    pub run_info: RunInfo,
}

/// `GET /runs/get` → 200.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GetRunResponse {
    /// The run.
    pub run: Run,
}

/// `POST /runs/search`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRunsRequest {
    /// The experiments to search.
    #[serde(default)]
    pub experiment_ids: Vec<String>,
    /// An MLflow filter expression.
    #[serde(default)]
    pub filter: Option<String>,
    /// `ACTIVE_ONLY`, `DELETED_ONLY` or `ALL`.
    #[serde(default)]
    pub run_view_type: Option<String>,
    /// How many runs to return at most.
    #[serde(default)]
    pub max_results: Option<u32>,
    /// `metric.key DESC`, `params.key ASC`, ...
    #[serde(default)]
    pub order_by: Vec<String>,
    /// The opaque cursor from a previous response.
    #[serde(default)]
    pub page_token: Option<String>,
}

/// `POST /runs/search` → 200.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchRunsResponse {
    /// The runs on this page.
    pub runs: Vec<Run>,
    /// The cursor for the next page, omitted at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
}

/// `GET /metrics/get-history` → 200.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricHistoryResponse {
    /// The values, in the order they were logged.
    pub metrics: Vec<Metric>,
}

/// One entry of an artifact listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    /// The path, relative to the run's artifact root.
    pub path: String,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Its size in bytes.
    #[serde(default)]
    pub file_size: u64,
}

/// `GET /artifacts/list` → 200.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListArtifactsResponse {
    /// The root the paths are relative to.
    #[serde(default)]
    pub root_uri: String,
    /// The entries.
    pub files: Vec<FileInfo>,
}

/// `POST /runs/log-artifact` → 200.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogArtifactResponse {
    /// Where the artifact now lives.
    pub artifact_uri: String,
    /// Its sha256.
    pub digest: String,
    /// Its size.
    pub bytes: u64,
}

/// MLflow's error envelope: every failure is this JSON with an HTTP status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// One of [`error_code`].
    pub error_code: String,
    /// A human-readable message.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_metric_document_is_snake_case_and_keeps_its_step() {
        let json = r#"{"key":"loss","value":0.5,"timestamp":1000,"step":3}"#;
        let metric: Metric = serde_json::from_str(json).unwrap();
        assert_eq!(metric.step, 3);
        assert_eq!(serde_json::to_string(&metric).unwrap(), json);
    }

    #[test]
    fn an_error_is_the_mlflow_envelope() {
        let e = ErrorResponse {
            error_code: error_code::INVALID_PARAMETER_VALUE.into(),
            message: "bad key".into(),
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"error_code":"INVALID_PARAMETER_VALUE","message":"bad key"}"#
        );
    }
}
