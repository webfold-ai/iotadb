//! The MLflow tracking service: the record as an MLflow server, and the router that serves it.
//!
//! # The model
//!
//! MLflow's tracking model is an **experiment** holding **runs**; each run has **info** (status,
//! times, name), **data** (metrics, params, tags) and **inputs** (datasets). This module maps that
//! model onto the experiment record without a second store:
//!
//! | MLflow | the record |
//! |---|---|
//! | experiment | the fingerprint's **suite** (plus `experiment` annotations for its metadata) |
//! | run | [`RunRecord`] |
//! | nested run (`mlflow.parentRunId`) | [`AttemptRecord`] on the parent |
//! | metric (`key`, `value`, `step`, `timestamp`) | [`MetricRecord`] with `step`/`timestamp_ms` |
//! | param | [`AnnotationRecord`] kind `param` |
//! | tag | [`AnnotationRecord`] kind `tag` |
//! | run-info update (status, end time, name) | [`AnnotationRecord`] kind `info` |
//! | artifact | [`ArtifactRecord`], bytes in the lake's content-addressed chunk store |
//!
//! Params, tags and info updates are **events**, not mutations of the run record: the latest one for
//! a key wins by revision. That is why the log stays the write-ahead log for them too, and why a
//! re-set to the same value is a no-op while a new value is a new event.
//!
//! # The fingerprint, and what it costs
//!
//! A run is created before its params and tags arrive, so the fingerprint stored in the
//! [`RunRecord`] is the one known at creation. The canonical fingerprint is **recomputed** from the
//! run's annotations on every query ([`MlflowService::fingerprint_of`]), and
//! [`MlflowService::already_ran`] answers from that recomputation plus the writer's fingerprint
//! index, so it matches across tools and across writers, not only within MLflow. Both paths use
//! the one identity derivation in [`super::fingerprint`].
//!
//! # Auth
//!
//! The same edge face the Iceberg catalog uses: one `DurableRel::check` per request, no second
//! policy engine. MLflow's `Authorization: Bearer <token>` is read as the principal, exactly as the
//! catalog reads it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use servelet_core::{Method, Request, Response, StatusCode};
use servelet_router::{BoxHandler, Router};

use crate::experiment::schema::{
    sha256_hex, AnnotationRecord, ArtifactRecord, AttemptRecord, Fingerprint, MetricRecord, Record,
    RecordKind, RunRecord,
};
use crate::experiment::source::NormalizedRun;
use crate::experiment::writer::ExperimentRecordWriter;
use crate::rel_store::DurableRel;

use super::fingerprint;
use super::protocol::*;

// ── errors ──────────────────────────────────────────────────────────────────

/// A failure in MLflow's own envelope: an HTTP status, an `error_code` and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlflowError {
    /// The HTTP status.
    pub status: u16,
    /// One of [`error_code`].
    pub code: String,
    /// What went wrong, named.
    pub message: String,
}

impl MlflowError {
    /// A malformed or missing request field.
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: error_code::INVALID_PARAMETER_VALUE.to_string(),
            message: message.into(),
        }
    }

    /// A run, experiment or artifact that is not in the record.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: 404,
            code: error_code::RESOURCE_DOES_NOT_EXIST.to_string(),
            message: message.into(),
        }
    }

    /// A unique name that is taken.
    #[must_use]
    pub fn already_exists(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: error_code::RESOURCE_ALREADY_EXISTS.to_string(),
            message: message.into(),
        }
    }

    /// No principal, or a missing grant.
    #[must_use]
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            status: 403,
            code: error_code::PERMISSION_DENIED.to_string(),
            message: message.into(),
        }
    }

    /// No credential at all: the caller never identified itself.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: 401,
            code: error_code::PERMISSION_DENIED.to_string(),
            message: message.into(),
        }
    }

    /// A failure doing the work.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: error_code::INTERNAL_ERROR.to_string(),
            message: message.into(),
        }
    }

    /// A store error, reported as MLflow's internal error.
    #[must_use]
    pub fn io(e: io::Error) -> Self {
        Self::internal(e.to_string())
    }

    /// The MLflow error document.
    #[must_use]
    pub fn body(&self) -> ErrorResponse {
        ErrorResponse {
            error_code: self.code.clone(),
            message: self.message.clone(),
        }
    }
}

/// The result type of the service.
pub type MlflowResult<T> = Result<T, MlflowError>;

// ── auth ───────────────────────────────────────────────────────────────────

/// The edge face, as the tracking API uses it.
#[derive(Clone)]
pub enum MlflowAuth {
    /// No policy (an explicit RAM-only/test run).
    AllowAll,
    /// iotadb's relation graph: the same `check` the Iceberg catalog runs.
    Edge {
        /// The tenant the grants are scoped to.
        warehouse: String,
        /// The durable relation store.
        rel: Arc<RwLock<DurableRel>>,
    },
}

impl std::fmt::Debug for MlflowAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MlflowAuth::AllowAll => f.write_str("MlflowAuth::AllowAll"),
            MlflowAuth::Edge { warehouse, .. } => f
                .debug_struct("MlflowAuth::Edge")
                .field("warehouse", warehouse)
                .finish(),
        }
    }
}

impl MlflowAuth {
    /// An in-memory edge face with no disk behind it.
    #[must_use]
    pub fn ephemeral_edge(warehouse: &str) -> Self {
        MlflowAuth::Edge {
            warehouse: warehouse.to_string(),
            rel: Arc::new(RwLock::new(DurableRel::ephemeral())),
        }
    }

    /// Open the edge face in `dir`.
    ///
    /// # Errors
    /// The relation store cannot be opened.
    pub fn open_edge(warehouse: &str, dir: impl AsRef<Path>) -> io::Result<Self> {
        Ok(MlflowAuth::Edge {
            warehouse: warehouse.to_string(),
            rel: Arc::new(RwLock::new(DurableRel::open(dir)?)),
        })
    }

    /// Write a grant (tests, an operator).
    ///
    /// # Errors
    /// The tuple is invalid or cannot be made durable.
    pub fn grant(&self, object: &str, relation: &str, subject: &str) -> MlflowResult<bool> {
        match self {
            MlflowAuth::AllowAll => Ok(true),
            MlflowAuth::Edge { warehouse, rel } => {
                let mut rel = rel.write().unwrap_or_else(|e| e.into_inner());
                rel.relate(warehouse, object, relation, subject)
                    .map_err(|e| MlflowError::internal(e.to_string()))
            }
        }
    }

    /// Require `relation` on `object`.
    ///
    /// # Errors
    /// [`MlflowError::denied`] when there is no principal or the relation is missing.
    pub fn require(
        &self,
        principal: Option<&str>,
        object: &str,
        relation: &str,
    ) -> MlflowResult<()> {
        match self {
            MlflowAuth::AllowAll => Ok(()),
            MlflowAuth::Edge { warehouse, rel } => {
                let Some(principal) = principal else {
                    return Err(MlflowError::denied("no principal: send `Authorization: Bearer <subject>` or `X-MLflow-Principal`"));
                };
                let rel = rel.read().unwrap_or_else(|e| e.into_inner());
                if rel.check(warehouse, object, relation, principal) {
                    Ok(())
                } else {
                    Err(MlflowError::denied(format!(
                        "`{principal}` lacks `{relation}` on `{object}`"
                    )))
                }
            }
        }
    }
}

/// The caller, from `X-MLflow-Principal` (what an edge injects) or `Authorization: Bearer`.
#[must_use]
pub fn principal(req: &Request) -> Option<String> {
    let header = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let raw = header("x-mlflow-principal")
        .map(str::to_string)
        .or_else(|| {
            header("authorization").map(|bearer| {
                bearer
                    .strip_prefix("Bearer ")
                    .or_else(|| bearer.strip_prefix("bearer "))
                    .unwrap_or(bearer)
                    .trim()
                    .to_string()
            })
        })?;
    if raw.is_empty() {
        return None;
    }
    Some(if raw.contains(':') {
        raw
    } else {
        format!("user:{raw}")
    })
}

// ── the service ────────────────────────────────────────────────────────────

/// The tracking service: one experiment record, MLflow's API over it.
pub struct MlflowService {
    pub(crate) writer: ExperimentRecordWriter,
    experiments: BTreeMap<String, Experiment>,
    by_name: BTreeMap<String, String>,
    artifact_root: String,
    seq: u64,
}

impl std::fmt::Debug for MlflowService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MlflowService")
            .field("experiments", &self.experiments.len())
            .field("artifact_root", &self.artifact_root)
            .finish_non_exhaustive()
    }
}

impl MlflowService {
    /// Open the record at `data_dir` and rebuild the experiment view from it.
    ///
    /// # Errors
    /// The data directory cannot be opened.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let writer = ExperimentRecordWriter::open(data_dir)?;
        // A logical artifact URI: the bytes live in the lake's chunk store, so the URI names
        // this API's artifact namespace, never a filesystem path (which would leak the host).
        let artifact_root = "mlflow-artifacts:".to_string();
        let mut service = MlflowService {
            writer,
            experiments: BTreeMap::new(),
            by_name: BTreeMap::new(),
            artifact_root,
            seq: 0,
        };
        service
            .rebuild_experiments()
            .map_err(|e| io::Error::other(e.message))?;
        Ok(service)
    }

    /// The data directory.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.writer.data_dir()
    }

    /// The experiment an id names.
    #[must_use]
    pub fn experiment(&self, id: &str) -> Option<&Experiment> {
        self.experiments.get(id)
    }

    /// The experiment a name names.
    #[must_use]
    pub fn experiment_by_name(&self, name: &str) -> Option<&Experiment> {
        self.by_name
            .get(name)
            .and_then(|id| self.experiments.get(id))
    }

    /// The stable id of an experiment name. `Default` is MLflow's `0`; every other name is a digest of
    /// itself, so an id survives a restart instead of being reassigned.
    #[must_use]
    pub fn experiment_id(name: &str) -> String {
        if name == "Default" {
            return "0".to_string();
        }
        format!("x{}", &sha256_hex(name.as_bytes())[..12])
    }

    /// Rebuild the experiment documents from the `experiment` annotations in the log.
    fn rebuild_experiments(&mut self) -> MlflowResult<()> {
        let records = self.writer.records_with_rev().map_err(MlflowError::io)?;
        let mut owners: BTreeMap<String, Vec<AnnotationRecord>> = BTreeMap::new();
        for (_, record) in records {
            if let Record::Annotation(a) = record {
                if a.annotation == "experiment" {
                    owners.entry(a.owner_id.clone()).or_default().push(a);
                }
            }
        }
        for (owner, annotations) in owners {
            let Some(id) = owner.strip_prefix("experiment:") else {
                continue;
            };
            let mut scalars: BTreeMap<String, String> = BTreeMap::new();
            let mut tags: BTreeMap<String, String> = BTreeMap::new();
            for a in annotations {
                if let Some(key) = a.key.strip_prefix("tag:") {
                    tags.insert(key.to_string(), a.value);
                } else {
                    scalars.insert(a.key, a.value);
                }
            }
            let Some(name) = scalars.get("name").cloned() else {
                continue;
            };
            let doc = Experiment {
                experiment_id: id.to_string(),
                name: name.clone(),
                artifact_location: scalars
                    .get("artifact_location")
                    .cloned()
                    .unwrap_or_else(|| format!("{}/{id}", self.artifact_root)),
                lifecycle_stage: scalars
                    .get("lifecycle_stage")
                    .cloned()
                    .unwrap_or_else(|| "active".to_string()),
                tags: tags
                    .into_iter()
                    .map(|(key, value)| ExperimentTag { key, value })
                    .collect(),
                creation_time: scalars.get("creation_time").and_then(|t| t.parse().ok()),
                last_update_time: scalars.get("last_update_time").and_then(|t| t.parse().ok()),
            };
            self.by_name.insert(name, id.to_string());
            self.experiments.insert(id.to_string(), doc);
        }
        Ok(())
    }

    /// Create an experiment and make its metadata durable in the log.
    ///
    /// # Errors
    /// The name is taken, or the log cannot be written.
    pub fn create_experiment(
        &mut self,
        request: CreateExperimentRequest,
    ) -> MlflowResult<CreateExperimentResponse> {
        if request.name.trim().is_empty() {
            return Err(MlflowError::invalid("experiment name must not be empty"));
        }
        if self.by_name.contains_key(&request.name) {
            return Err(MlflowError::already_exists(format!(
                "experiment `{}` already exists",
                request.name
            )));
        }
        let id = Self::experiment_id(&request.name);
        let now = now_ms();
        let artifact_location = request
            .artifact_location
            .unwrap_or_else(|| format!("{}/{id}", self.artifact_root));
        let doc = Experiment {
            experiment_id: id.clone(),
            name: request.name.clone(),
            artifact_location: artifact_location.clone(),
            lifecycle_stage: "active".to_string(),
            tags: request.tags.clone(),
            creation_time: Some(now),
            last_update_time: Some(now),
        };
        let owner = format!("experiment:{id}");
        let mut records = vec![
            Record::Annotation(AnnotationRecord::new(
                &owner,
                "experiment",
                "name",
                &request.name,
            )),
            Record::Annotation(AnnotationRecord::new(
                &owner,
                "experiment",
                "artifact_location",
                &artifact_location,
            )),
            Record::Annotation(AnnotationRecord::new(
                &owner,
                "experiment",
                "lifecycle_stage",
                "active",
            )),
            Record::Annotation(AnnotationRecord::new(
                &owner,
                "experiment",
                "creation_time",
                &now.to_string(),
            )),
        ];
        for tag in &request.tags {
            records.push(Record::Annotation(AnnotationRecord::new(
                &owner,
                "experiment",
                &format!("tag:{}", tag.key),
                &tag.value,
            )));
        }
        self.writer
            .append_records("experiment", &records)
            .map_err(MlflowError::io)?;
        self.by_name.insert(request.name, id.clone());
        self.experiments.insert(id.clone(), doc);
        Ok(CreateExperimentResponse { experiment_id: id })
    }

    /// The experiment document by name.
    ///
    /// # Errors
    /// No experiment has that name.
    pub fn get_experiment_by_name(&self, name: &str) -> MlflowResult<GetExperimentByNameResponse> {
        self.experiment_by_name(name)
            .map(|experiment| GetExperimentByNameResponse {
                experiment: experiment.clone(),
            })
            .ok_or_else(|| MlflowError::not_found(format!("experiment `{name}` does not exist")))
    }

    /// Create a run, its record, and (for a nested run) its attempt on the parent.
    ///
    /// # Errors
    /// The experiment does not exist, or the log cannot be written.
    pub fn create_run(&mut self, request: CreateRunRequest) -> MlflowResult<CreateRunResponse> {
        let experiment = self
            .experiments
            .get(&request.experiment_id)
            .cloned()
            .ok_or_else(|| {
                MlflowError::not_found(format!(
                    "experiment `{}` does not exist",
                    request.experiment_id
                ))
            })?;
        let start_ms = request.start_time.unwrap_or_else(now_ms);
        let mut tags: BTreeMap<String, String> = request
            .tags
            .iter()
            .map(|t| (t.key.clone(), t.value.clone()))
            .collect();
        if !request.user_id.is_empty() {
            tags.entry("mlflow.user".to_string())
                .or_insert_with(|| request.user_id.clone());
        }
        if let Some(name) = &request.run_name {
            tags.insert("mlflow.runName".to_string(), name.clone());
        }
        self.seq += 1;
        let seed = format!("{}\0{start_ms}\0{}\0{:?}", experiment.name, self.seq, tags);
        let mlflow_run_id = sha256_hex(seed.as_bytes())[..32].to_string();
        let run_id = run_key(&mlflow_run_id);
        let params: BTreeMap<String, String> = BTreeMap::new();
        let fingerprint = fingerprint::Identity {
            experiment: &experiment.name,
            tags: &tags,
            params: &params,
            dataset_input: None,
        }
        .fingerprint();
        let mut run = RunRecord::new(
            run_id.clone(),
            &fingerprint,
            "mlflow",
            &format!("mlflow:{}", experiment.name),
        );
        run.started_at = Some((start_ms.max(0) as u64) / 1000);
        run.status = status::RUNNING.to_lowercase();
        run.identity.mode = Some("mlflow".to_string());
        let started_at = run.started_at;
        self.writer
            .record(NormalizedRun {
                run,
                attempts: Vec::new(),
                shards: Vec::new(),
                artifacts: Vec::new(),
                metrics: Vec::new(),
                annotations: Vec::new(),
                timeline: vec![(start_ms.max(0) as u64) / 1000],
            })
            .map_err(MlflowError::io)?;

        let mut annotations = vec![Record::Annotation(AnnotationRecord::new(
            &run_id,
            "info",
            "status",
            status::RUNNING,
        ))];
        if let Some(name) = &request.run_name {
            annotations.push(Record::Annotation(AnnotationRecord::new(
                &run_id, "info", "run_name", name,
            )));
        }
        for (key, value) in &tags {
            annotations.push(Record::Annotation(AnnotationRecord::new(
                &run_id, "tag", key, value,
            )));
        }
        self.writer
            .append_records(&run_stream(&run_id), &annotations)
            .map_err(MlflowError::io)?;

        // A nested run is an attempt of its parent, numbered in start-time order.
        if let Some(parent) = tags.get("mlflow.parentRunId").cloned() {
            let parent_key = run_key(&parent);
            let index = self.attempt_count(&parent_key)?;
            let mut attempt = AttemptRecord::new(
                &parent_key,
                index,
                request.run_name.as_deref().unwrap_or(&mlflow_run_id),
            );
            attempt.terminal = status::RUNNING.to_lowercase();
            attempt.started_at = started_at;
            self.writer
                .append_records(&run_stream(&parent_key), &[Record::Attempt(attempt)])
                .map_err(MlflowError::io)?;
        }

        let view = self
            .run_view(&mlflow_run_id)
            .ok_or_else(|| MlflowError::internal("the run just written is not readable"))?;
        Ok(CreateRunResponse { run: view })
    }

    /// How many attempts a run already has, from the record.
    fn attempt_count(&self, owner: &str) -> MlflowResult<u32> {
        let records = self.writer.records_with_rev().map_err(MlflowError::io)?;
        Ok(records
            .into_iter()
            .filter(|(_, r)| matches!(r, Record::Attempt(a) if a.run_id == owner))
            .count() as u32)
    }

    /// Log one metric value.
    ///
    /// # Errors
    /// The run does not exist, or the log cannot be written.
    pub fn log_metric(&mut self, request: LogMetricRequest) -> MlflowResult<()> {
        self.require_run(&request.run_id)?;
        let metric = metric_record(
            &run_key(&request.run_id),
            &request.key,
            request.value,
            request.step,
            request.timestamp,
        );
        self.writer
            .append_records(
                &run_stream(&run_key(&request.run_id)),
                &[Record::Metric(metric)],
            )
            .map_err(MlflowError::io)?;
        Ok(())
    }

    /// Log one parameter. MLflow refuses a second value for an existing key.
    ///
    /// # Errors
    /// The run does not exist, the key already holds a different value, or the log cannot be written.
    pub fn log_param(&mut self, request: LogParamRequest) -> MlflowResult<()> {
        self.require_run(&request.run_id)?;
        self.refuse_param_change(&request.run_id, &request.key, &request.value)?;
        let owner = run_key(&request.run_id);
        let annotation = AnnotationRecord::new(&owner, "param", &request.key, &request.value);
        self.writer
            .append_records(&run_stream(&owner), &[Record::Annotation(annotation)])
            .map_err(MlflowError::io)?;
        Ok(())
    }

    /// Set a tag. The last value for a key wins.
    ///
    /// # Errors
    /// The run does not exist, or the log cannot be written.
    pub fn set_tag(&mut self, request: SetTagRequest) -> MlflowResult<()> {
        self.require_run(&request.run_id)?;
        let owner = run_key(&request.run_id);
        let annotation = AnnotationRecord::new(&owner, "tag", &request.key, &request.value);
        self.writer
            .append_records(&run_stream(&owner), &[Record::Annotation(annotation)])
            .map_err(MlflowError::io)?;
        Ok(())
    }

    /// Metrics, params and tags in one append.
    ///
    /// # Errors
    /// The run does not exist, a param changes, or the log cannot be written.
    pub fn log_batch(&mut self, request: LogBatchRequest) -> MlflowResult<()> {
        self.require_run(&request.run_id)?;
        let owner = run_key(&request.run_id);
        let mut records = Vec::new();
        for param in &request.params {
            self.refuse_param_change(&request.run_id, &param.key, &param.value)?;
            records.push(Record::Annotation(AnnotationRecord::new(
                &owner,
                "param",
                &param.key,
                &param.value,
            )));
        }
        for tag in &request.tags {
            records.push(Record::Annotation(AnnotationRecord::new(
                &owner, "tag", &tag.key, &tag.value,
            )));
        }
        for metric in &request.metrics {
            records.push(Record::Metric(metric_record(
                &owner,
                &metric.key,
                metric.value,
                metric.step,
                metric.timestamp,
            )));
        }
        self.writer
            .append_records(&run_stream(&owner), &records)
            .map_err(MlflowError::io)?;
        Ok(())
    }

    /// Update a run's status, end time or name.
    ///
    /// # Errors
    /// The run does not exist, the status is not one of MLflow's, or the log cannot be written.
    pub fn update_run(&mut self, request: UpdateRunRequest) -> MlflowResult<UpdateRunResponse> {
        self.require_run(&request.run_id)?;
        let mut records = Vec::new();
        if let Some(status) = &request.status {
            if !is_status(status) {
                return Err(MlflowError::invalid(format!(
                    "`{status}` is not a run status"
                )));
            }
            records.push(Record::Annotation(AnnotationRecord::new(
                &run_key(&request.run_id),
                "info",
                "status",
                status,
            )));
        }
        if let Some(end) = request.end_time {
            records.push(Record::Annotation(AnnotationRecord::new(
                &run_key(&request.run_id),
                "info",
                "end_time",
                &end.to_string(),
            )));
        }
        if let Some(name) = &request.run_name {
            records.push(Record::Annotation(AnnotationRecord::new(
                &run_key(&request.run_id),
                "info",
                "run_name",
                name,
            )));
        }
        self.writer
            .append_records(&run_stream(&run_key(&request.run_id)), &records)
            .map_err(MlflowError::io)?;
        let view = self
            .run_view(&request.run_id)
            .ok_or_else(|| MlflowError::not_found("run does not exist"))?;
        Ok(UpdateRunResponse {
            run_info: view.info,
        })
    }

    /// Store an artifact: its bytes in the content-addressed lake, its record in the log.
    ///
    /// # Errors
    /// The run does not exist, or the lake/log cannot be written.
    pub fn log_artifact(
        &mut self,
        run_id: &str,
        path: &str,
        bytes: &[u8],
    ) -> MlflowResult<LogArtifactResponse> {
        self.require_run(run_id)?;
        if path.trim().is_empty() {
            return Err(MlflowError::invalid("artifact path must not be empty"));
        }
        let owner = run_key(run_id);
        let chunk_hash = self.writer.put_artifact_bytes(bytes);
        let digest = sha256_hex(bytes);
        let mut artifact = ArtifactRecord::new(&owner, path, bytes.len() as u64, digest.clone());
        artifact.chunk_hash = Some(chunk_hash);
        artifact.source_path = Some(path.to_string());
        artifact.media_type = media_type(path).to_string();
        self.writer
            .append_records(&run_stream(&owner), &[Record::Artifact(artifact)])
            .map_err(MlflowError::io)?;
        Ok(LogArtifactResponse {
            artifact_uri: format!("{}/{}/{}", self.artifact_root, run_id, path),
            digest,
            bytes: bytes.len() as u64,
        })
    }

    /// The run document, rebuilt from its records.
    #[must_use]
    pub fn run_view(&self, mlflow_run_id: &str) -> Option<Run> {
        self.run_view_of(&run_key(mlflow_run_id), mlflow_run_id)
    }

    /// The run document for a record owner id, shown under `display`.
    fn run_view_of(&self, owner: &str, display: &str) -> Option<Run> {
        let records = self.writer.records_with_rev().ok()?;
        let run = records.iter().find_map(|(_, r)| match r {
            Record::Run(run) if run.run_id == owner => Some(run.clone()),
            _ => None,
        })?;
        let annotations = latest_annotations(&records, owner);
        let info_ = |key: &str| {
            annotations
                .get(&("info".to_string(), key.to_string()))
                .cloned()
        };
        let params: Vec<Param> = annotations
            .iter()
            .filter(|((kind, _), _)| kind == "param")
            .map(|((_, key), value)| Param {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        let tags: Vec<RunTag> = annotations
            .iter()
            .filter(|((kind, _), _)| kind == "tag")
            .map(|((_, key), value)| RunTag {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        let metrics = latest_metrics(&records, owner);
        let experiment_id = self
            .by_name
            .get(&run.suite)
            .cloned()
            .unwrap_or_else(|| MlflowService::experiment_id(&run.suite));
        let run_name = info_("run_name")
            .or_else(|| {
                tags.iter()
                    .find(|t| t.key == "mlflow.runName")
                    .map(|t| t.value.clone())
            })
            .unwrap_or_else(|| display[..8.min(display.len())].to_string());
        let status = info_("status").unwrap_or_else(|| status_of(&run.status));
        let end_time = info_("end_time")
            .and_then(|e| e.parse().ok())
            .or_else(|| run.finished_at.map(|s| s as i64 * 1000))
            .unwrap_or(0);
        Some(Run {
            info: RunInfo {
                run_id: display.to_string(),
                run_uuid: Some(display.to_string()),
                experiment_id,
                run_name,
                user_id: tags
                    .iter()
                    .find(|t| t.key == "mlflow.user")
                    .map(|t| t.value.clone())
                    .unwrap_or_default(),
                status,
                start_time: run.started_at.map(|s| s as i64 * 1000).unwrap_or(0),
                end_time,
                lifecycle_stage: "active".to_string(),
                artifact_uri: format!("{}/{display}/artifacts", self.artifact_root),
            },
            data: RunData {
                metrics,
                params,
                tags,
            },
            inputs: None,
        })
    }

    /// Every run in the record, once each, in start-time order.
    #[must_use]
    pub fn all_runs(&self) -> Vec<Run> {
        let Ok(records) = self.writer.records_with_rev() else {
            return Vec::new();
        };
        let ids: BTreeSet<String> = records
            .iter()
            .filter_map(|(_, r)| match r {
                Record::Run(run) => Some(run.run_id.clone()),
                _ => None,
            })
            .collect();
        let mut runs: Vec<Run> = ids
            .iter()
            .filter_map(|owner| self.run_view_of(owner, display_run_id(owner)))
            .collect();
        runs.sort_by_key(|r| (r.info.start_time, r.info.run_id.clone()));
        runs
    }

    /// The metric history of one run and key, in logging order.
    #[must_use]
    pub fn metric_history(&self, mlflow_run_id: &str, key: &str) -> Vec<Metric> {
        let owner = run_key(mlflow_run_id);
        let Ok(records) = self.writer.records_with_rev() else {
            return Vec::new();
        };
        let mut out: Vec<(u64, Metric)> = records
            .into_iter()
            .filter_map(|(rev, r)| match r {
                Record::Metric(m) if m.owner_id == owner && m.name == key => Some((
                    rev,
                    Metric {
                        key: m.name,
                        value: m.value,
                        timestamp: m.timestamp_ms.unwrap_or(0) as i64,
                        step: m.step.unwrap_or(0),
                    },
                )),
                _ => None,
            })
            .collect();
        out.sort_by_key(|(rev, m)| (m.step, m.timestamp, *rev));
        out.into_iter().map(|(_, m)| m).collect()
    }

    /// The artifact files of a run under `path`.
    #[must_use]
    pub fn artifacts(&self, mlflow_run_id: &str, path: &str) -> ListArtifactsResponse {
        let owner = run_key(mlflow_run_id);
        let Ok(records) = self.writer.records_with_rev() else {
            return ListArtifactsResponse::default();
        };
        let mut files: BTreeMap<String, FileInfo> = BTreeMap::new();
        for (_, record) in records {
            let Record::Artifact(a) = record else {
                continue;
            };
            if a.owner_id != owner {
                continue;
            }
            let role = a.source_path.clone().unwrap_or_else(|| a.role.clone());
            if !role.starts_with(path) {
                continue;
            }
            files.insert(
                role.clone(),
                FileInfo {
                    path: role,
                    is_dir: false,
                    file_size: a.bytes,
                },
            );
        }
        ListArtifactsResponse {
            root_uri: format!("{}/{mlflow_run_id}/artifacts", self.artifact_root),
            files: files.into_values().collect(),
        }
    }

    /// The canonical fingerprint of a run, recomputed from its current annotations.
    #[must_use]
    pub fn fingerprint_of(&self, mlflow_run_id: &str) -> Option<Fingerprint> {
        self.fingerprint_of_owner(&run_key(mlflow_run_id))
    }

    /// The canonical fingerprint of a record owner.
    ///
    /// A tracking run stores the fingerprint it had at creation, so it is recomputed from the
    /// params and tags logged since. A run written by an adapter has no annotations and a final
    /// stored fingerprint, which is returned as it stands.
    ///
    /// Both paths carry the run's stored `source_digest`: the MLflow identity carries no code
    /// digest of its own, so a rebuild that dropped the column would answer `already_ran` with a
    /// five-field key and a query made **without** a code digest would match a run that was
    /// recorded **with** one — a false "yes, we already ran this" across different code.
    fn fingerprint_of_owner(&self, owner: &str) -> Option<Fingerprint> {
        let records = self.writer.records_with_rev().ok()?;
        let run = records.iter().find_map(|(_, r)| match r {
            Record::Run(run) if run.run_id == owner => Some(run.clone()),
            _ => None,
        })?;
        let annotations = latest_annotations(&records, owner);
        if annotations.is_empty() {
            return Some(
                Fingerprint::new(
                    &run.suite,
                    &run.target,
                    &run.model,
                    &run.config_digest,
                    &run.dataset_digest,
                )
                .with_source_digest(&run.source_digest),
            );
        }
        let mut params = BTreeMap::new();
        let mut tags = BTreeMap::new();
        for ((kind, key), value) in &annotations {
            match kind.as_str() {
                "param" => {
                    params.insert(key.clone(), value.clone());
                }
                "tag" => {
                    tags.insert(key.clone(), value.clone());
                }
                _ => {}
            }
        }
        Some(
            fingerprint::Identity {
                experiment: &run.suite,
                tags: &tags,
                params: &params,
                dataset_input: None,
            }
            .fingerprint()
            .with_source_digest(&run.source_digest),
        )
    }

    /// **Did we already run this?** Matches the canonical fingerprint across every run in the record,
    /// whatever tool wrote it.
    ///
    /// Two paths, one answer: the writer's fingerprint index (where the file-store adapter's runs
    /// live, keyed by the final fingerprint at write time) and a recomputation over the runs a
    /// tracking client created before its params arrived. The union is deduplicated.
    #[must_use]
    pub fn already_ran(&self, fingerprint: &Fingerprint) -> Vec<String> {
        let key = fingerprint.key();
        let mut out: Vec<String> = Vec::new();
        if let Ok(prior) = self.writer.already_ran(fingerprint) {
            out.extend(
                prior
                    .into_iter()
                    .map(|p| display_run_id(&p.run_id).to_string()),
            );
        }
        if let Ok(records) = self.writer.records_with_rev() {
            let owners: BTreeSet<String> = records
                .iter()
                .filter_map(|(_, r)| match r {
                    Record::Run(run) => Some(run.run_id.clone()),
                    _ => None,
                })
                .collect();
            for owner in owners {
                if self.fingerprint_of_owner(&owner).map(|f| f.key()) == Some(key.clone()) {
                    out.push(display_run_id(&owner).to_string());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Search runs with a subset of MLflow's filter language.
    ///
    /// # Errors
    /// A filter or order-by clause this server does not implement is `INVALID_PARAMETER_VALUE`,
    /// never silently ignored.
    pub fn search_runs(&self, request: SearchRunsRequest) -> MlflowResult<SearchRunsResponse> {
        let filter = request.filter.as_deref().map(parse_filter).transpose()?;
        let order = request
            .order_by
            .iter()
            .map(|o| parse_order(o))
            .collect::<MlflowResult<Vec<_>>>()?;
        let mut runs: Vec<Run> = self
            .all_runs()
            .into_iter()
            .filter(|r| {
                request.experiment_ids.is_empty()
                    || request.experiment_ids.contains(&r.info.experiment_id)
            })
            .filter(|r| filter.as_ref().map(|f| f.matches(r)).unwrap_or(true))
            .collect();
        for clause in order.iter().rev() {
            runs.sort_by(|a, b| clause.compare(a, b));
        }
        let offset: usize = request
            .page_token
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| {
                t.parse()
                    .map_err(|_| MlflowError::invalid(format!("`{t}` is not a page token")))
            })
            .transpose()?
            .unwrap_or(0);
        let max = request.max_results.unwrap_or(1000) as usize;
        let page: Vec<Run> = runs.iter().skip(offset).take(max).cloned().collect();
        let next = if offset + page.len() < runs.len() {
            Some((offset + page.len()).to_string())
        } else {
            None
        };
        Ok(SearchRunsResponse {
            runs: page,
            next_page_token: next,
        })
    }

    /// Refuse a parameter that would change an existing value (MLflow's own rule).
    fn refuse_param_change(&self, mlflow_run_id: &str, key: &str, value: &str) -> MlflowResult<()> {
        let owner = run_key(mlflow_run_id);
        let Ok(records) = self.writer.records_with_rev() else {
            return Ok(());
        };
        let existing = latest_annotations(&records, &owner)
            .get(&("param".to_string(), key.to_string()))
            .cloned();
        match existing {
            Some(old) if old != value => Err(MlflowError::invalid(format!(
                "parameter `{key}` already exists with value `{old}`; MLflow does not allow a parameter to change"
            ))),
            _ => Ok(()),
        }
    }

    /// The run, or MLflow's `RESOURCE_DOES_NOT_EXIST`.
    fn require_run(&self, mlflow_run_id: &str) -> MlflowResult<()> {
        let owner = run_key(mlflow_run_id);
        let records = self.writer.records_with_rev().map_err(MlflowError::io)?;
        if records
            .iter()
            .any(|(_, r)| matches!(r, Record::Run(run) if run.run_id == owner))
        {
            Ok(())
        } else {
            Err(MlflowError::not_found(format!(
                "run `{mlflow_run_id}` does not exist"
            )))
        }
    }
}

/// `mlflow:<run id>`: the record id of a run.
#[must_use]
pub fn run_key(mlflow_run_id: &str) -> String {
    format!("mlflow:{mlflow_run_id}")
}

/// The id a record owner is shown under: the bare MLflow id for a tracking run, the record id
/// itself for a run another adapter wrote.
fn display_run_id(owner: &str) -> &str {
    owner.strip_prefix("mlflow:").unwrap_or(owner)
}

/// The event stream a run's non-run records are appended to.
#[must_use]
pub fn run_stream(owner: &str) -> String {
    format!("run:{owner}")
}

/// A metric record with MLflow's step and timestamp, under an id that keeps every logged value.
fn metric_record(owner: &str, key: &str, value: f64, step: i64, timestamp: i64) -> MetricRecord {
    let timestamp = timestamp.max(0) as u64;
    let mut metric =
        MetricRecord::new(owner, RecordKind::Run, key, value).with_step(step, Some(timestamp));
    metric.metric_id = format!(
        "{owner}|{key}|{step}|{timestamp}|{}",
        &sha256_hex(value.to_string().as_bytes())[..8]
    );
    metric
}

/// The latest annotation for every `(kind, key)`, by revision.
fn latest_annotations(
    records: &[(u64, Record)],
    owner: &str,
) -> BTreeMap<(String, String), String> {
    let mut out: BTreeMap<(String, String), (u64, String)> = BTreeMap::new();
    for (rev, record) in records {
        let Record::Annotation(a) = record else {
            continue;
        };
        if a.owner_id != owner {
            continue;
        }
        let slot = out
            .entry((a.annotation.clone(), a.key.clone()))
            .or_insert((0, String::new()));
        if *rev >= slot.0 {
            *slot = (*rev, a.value.clone());
        }
    }
    out.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// The latest value of every metric, by `(step, timestamp, rev)`.
fn latest_metrics(records: &[(u64, Record)], owner: &str) -> Vec<Metric> {
    let mut latest: BTreeMap<String, ((i64, u64, u64), Metric)> = BTreeMap::new();
    for (rev, record) in records {
        let Record::Metric(m) = record else { continue };
        if m.owner_id != owner {
            continue;
        }
        let order = (m.step.unwrap_or(0), m.timestamp_ms.unwrap_or(0), *rev);
        let metric = Metric {
            key: m.name.clone(),
            value: m.value,
            timestamp: m.timestamp_ms.unwrap_or(0) as i64,
            step: m.step.unwrap_or(0),
        };
        match latest.get(&m.name) {
            Some((existing, _)) if *existing >= order => {}
            _ => {
                latest.insert(m.name.clone(), (order, metric));
            }
        }
    }
    latest.into_values().map(|(_, m)| m).collect()
}

/// MLflow's status for a stored run status.
fn status_of(stored: &str) -> String {
    match stored.to_ascii_uppercase().as_str() {
        "SCHEDULED" | "PENDING" => status::SCHEDULED,
        "RUNNING" => status::RUNNING,
        "FINISHED" | "COMPLETED" => status::FINISHED,
        "FAILED" => status::FAILED,
        "KILLED" => status::KILLED,
        _ => status::RUNNING,
    }
    .to_string()
}

/// Whether `status` is one MLflow defines.
fn is_status(status: &str) -> bool {
    matches!(
        status,
        status::SCHEDULED | status::RUNNING | status::FINISHED | status::FAILED | status::KILLED
    )
}

/// Now, in unix milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A media type from a path's extension.
fn media_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "json" => "application/json",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

// ── the filter language (a subset) ─────────────────────────────────────────

/// One parsed filter clause.
enum Clause {
    /// `params.<key> = '<value>'`
    Param(String, String),
    /// `tags.<key> = '<value>'`
    Tag(String, String),
    /// `metrics.<key> <op> <number>`
    Metric(String, String, f64),
}

impl Clause {
    fn matches(&self, run: &Run) -> bool {
        match self {
            Clause::Param(key, value) => run
                .data
                .params
                .iter()
                .any(|p| &p.key == key && &p.value == value),
            Clause::Tag(key, value) => run
                .data
                .tags
                .iter()
                .any(|t| &t.key == key && &t.value == value),
            Clause::Metric(key, op, number) => run
                .data
                .metrics
                .iter()
                .find(|m| &m.key == key)
                .map(|m| match op.as_str() {
                    "=" | "==" => m.value == *number,
                    "!=" => m.value != *number,
                    ">" => m.value > *number,
                    ">=" => m.value >= *number,
                    "<" => m.value < *number,
                    "<=" => m.value <= *number,
                    _ => false,
                })
                .unwrap_or(false),
        }
    }
}

/// A conjunction of clauses.
struct Filter(Vec<Clause>);

impl Filter {
    fn matches(&self, run: &Run) -> bool {
        self.0.iter().all(|c| c.matches(run))
    }
}

/// Parse `clause [and clause]*`.
fn parse_filter(text: &str) -> MlflowResult<Filter> {
    let mut clauses = Vec::new();
    for part in text.split(" and ") {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        clauses.push(parse_clause(part)?);
    }
    Ok(Filter(clauses))
}

/// Parse one clause.
fn parse_clause(text: &str) -> MlflowResult<Clause> {
    let at = text
        .find(['=', '<', '>', '!'])
        .ok_or_else(|| MlflowError::invalid(format!("`{text}` is not a filter clause")))?;
    let field = text[..at].trim();
    let rest = &text[at..];
    let op_len = rest
        .chars()
        .take_while(|c| matches!(c, '=' | '<' | '>' | '!'))
        .count();
    let op = &rest[..op_len];
    let value = rest[op_len..].trim();
    let (namespace, key) = field
        .split_once('.')
        .ok_or_else(|| MlflowError::invalid(format!("`{field}` is not a namespaced field")))?;
    let unquote = |v: &str| v.trim().trim_matches(['\'', '"']).to_string();
    match namespace {
        "params" => Ok(Clause::Param(key.to_string(), unquote(value))),
        "tags" => Ok(Clause::Tag(key.to_string(), unquote(value))),
        "metrics" => {
            let number: f64 = value
                .parse()
                .map_err(|_| MlflowError::invalid(format!("`{value}` is not a number")))?;
            let op = if op.is_empty() { "=" } else { op };
            if !matches!(op, "=" | "==" | "!=" | ">" | ">=" | "<" | "<=") {
                return Err(MlflowError::invalid(format!("`{op}` is not a comparison")));
            }
            Ok(Clause::Metric(key.to_string(), op.to_string(), number))
        }
        other => Err(MlflowError::invalid(format!(
            "filtering on `{other}` is not implemented"
        ))),
    }
}

/// One order-by clause.
enum Order {
    Metric(String, bool),
    Param(String, bool),
    Tag(String, bool),
}

impl Order {
    fn compare(&self, a: &Run, b: &Run) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let key = |run: &Run| -> Option<String> {
            match self {
                Order::Metric(k, _) => run
                    .data
                    .metrics
                    .iter()
                    .find(|m| &m.key == k)
                    .map(|m| m.value.to_string()),
                Order::Param(k, _) => run
                    .data
                    .params
                    .iter()
                    .find(|p| &p.key == k)
                    .map(|p| p.value.clone()),
                Order::Tag(k, _) => run
                    .data
                    .tags
                    .iter()
                    .find(|t| &t.key == k)
                    .map(|t| t.value.clone()),
            }
        };
        let desc = match self {
            Order::Metric(_, d) | Order::Param(_, d) | Order::Tag(_, d) => *d,
        };
        let ord = match (key(a), key(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        if desc {
            ord.reverse()
        } else {
            ord
        }
    }
}

/// Parse `metric.<key> DESC` / `params.<key>` / `tags.<key>`.
fn parse_order(text: &str) -> MlflowResult<Order> {
    let mut parts = text.split_whitespace();
    let field = parts.next().unwrap_or("");
    let desc = parts
        .next()
        .map(|d| d.eq_ignore_ascii_case("desc"))
        .unwrap_or(false);
    let (namespace, key) = field
        .split_once('.')
        .ok_or_else(|| MlflowError::invalid(format!("`{field}` is not a namespaced field")))?;
    match namespace {
        "metrics" | "metric" => Ok(Order::Metric(key.to_string(), desc)),
        "params" | "param" => Ok(Order::Param(key.to_string(), desc)),
        "tags" | "tag" => Ok(Order::Tag(key.to_string(), desc)),
        other => Err(MlflowError::invalid(format!(
            "ordering by `{other}` is not implemented"
        ))),
    }
}

// ── the router ─────────────────────────────────────────────────────────────

/// The shared state a handler reads: the service, and the policy.
#[derive(Clone)]
pub struct MlflowState {
    /// The service (one writer, so one lock).
    pub service: Arc<Mutex<MlflowService>>,
    /// The edge face.
    pub auth: MlflowAuth,
}

impl MlflowState {
    /// State over an open service with an explicit policy.
    #[must_use]
    pub fn new(service: MlflowService, auth: MlflowAuth) -> Self {
        MlflowState {
            service: Arc::new(Mutex::new(service)),
            auth,
        }
    }
}

impl std::fmt::Debug for MlflowState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MlflowState")
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// The MLflow tracking router, mounted at [`API_BASE`].
pub fn mlflow_router(state: MlflowState) -> Router {
    let routes = Router::new()
        .route(
            Method::POST,
            format!("{API_BASE}/experiments/create"),
            experiments_create,
        )
        .route(
            Method::GET,
            format!("{API_BASE}/experiments/get-by-name"),
            experiments_get_by_name,
        )
        .route(Method::POST, format!("{API_BASE}/runs/create"), runs_create)
        .route(
            Method::POST,
            format!("{API_BASE}/runs/log-metric"),
            runs_log_metric,
        )
        .route(
            Method::POST,
            format!("{API_BASE}/runs/log-parameter"),
            runs_log_parameter,
        )
        .route(
            Method::POST,
            format!("{API_BASE}/runs/log-batch"),
            runs_log_batch,
        )
        .route(
            Method::POST,
            format!("{API_BASE}/runs/set-tag"),
            runs_set_tag,
        )
        .route(Method::POST, format!("{API_BASE}/runs/update"), runs_update)
        .route(
            Method::POST,
            format!("{API_BASE}/runs/update-info"),
            runs_update_info,
        )
        .route(
            Method::POST,
            format!("{API_BASE}/runs/log-artifact"),
            runs_log_artifact,
        )
        .route(Method::GET, format!("{API_BASE}/runs/get"), runs_get)
        .route(Method::POST, format!("{API_BASE}/runs/search"), runs_search)
        .route(
            Method::GET,
            format!("{API_BASE}/metrics/get-history"),
            metrics_get_history,
        )
        .route(
            Method::GET,
            format!("{API_BASE}/artifacts/list"),
            artifacts_list,
        )
        .fallback(not_found);
    routes.with_state(state).layer(auth_layer())
}

fn state(req: &Request) -> &MlflowState {
    req.app_data::<MlflowState>()
        .expect("the MLflow router injects MlflowState")
}

fn json<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => Response::new(status, bytes).with_header(
            "content-type",
            crate::http_stack::header_value("application/json"),
        ),
        Err(e) => Response::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{{\"error_code\":\"INTERNAL_ERROR\",\"message\":\"{e}\"}}"),
        ),
    }
}

fn ok<T: serde::Serialize>(body: &T) -> Response {
    json(StatusCode::OK, body)
}

fn error_response(error: &MlflowError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let response = json(status, &error.body());
    if error.status == 401 {
        response.with_header(
            "www-authenticate",
            crate::http_stack::header_value("Bearer"),
        )
    } else {
        response
    }
}

fn body<T: serde::de::DeserializeOwned>(req: &Request) -> MlflowResult<T> {
    if req.body().is_empty() {
        return Err(MlflowError::invalid("a JSON body is required"));
    }
    serde_json::from_slice(req.body())
        .map_err(|e| MlflowError::invalid(format!("the request body is not this document: {e}")))
}

fn query(req: &Request, name: &str) -> Option<String> {
    let raw = req.uri().path_and_query();
    let (_, query) = raw.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if let Ok(k) = percent_decode(k) {
            if k == name {
                return percent_decode(v).ok();
            }
        }
    }
    None
}

/// Decode `%XX` and `+` in query values.
fn percent_decode(text: &str) -> Result<String, std::str::Utf8Error> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|e| e.utf8_error())
}

/// What a route needs: the object and relation its request is checked against.
///
/// One place for the whole route table, so a new route cannot be added without a requirement.
fn route_requirement(req: &Request) -> (String, &'static str) {
    let path = req.uri().path_and_query().split('?').next().unwrap_or("");
    let route = path.strip_prefix(API_BASE).unwrap_or(path);
    match route {
        "/experiments/create" => ("mlflow".to_string(), "write"),
        "/experiments/get-by-name" => (
            format!(
                "experiment:{}",
                query(req, "experiment_name").unwrap_or_default()
            ),
            "read",
        ),
        "/runs/create" => ("mlflow".to_string(), "write"),
        "/runs/search" => ("mlflow".to_string(), "read"),
        "/runs/get" | "/metrics/get-history" | "/artifacts/list" => (
            format!("run:{}", run_id_of(req).unwrap_or_default()),
            "read",
        ),
        "/runs/log-metric"
        | "/runs/log-parameter"
        | "/runs/log-batch"
        | "/runs/set-tag"
        | "/runs/update"
        | "/runs/update-info"
        | "/runs/log-artifact" => (
            format!("run:{}", run_id_of(req).unwrap_or_default()),
            "write",
        ),
        // The fallback (an unimplemented MLflow endpoint) is still a read of the face.
        _ => ("mlflow".to_string(), "read"),
    }
}

/// The run a request names: the `run_id` query, else the JSON body, else the multipart field.
fn run_id_of(req: &Request) -> Option<String> {
    if let Some(id) = query(req, "run_id") {
        return Some(id);
    }
    let content_type = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if content_type.starts_with("multipart/form-data") {
        return parse_multipart(content_type, req.body())
            .ok()?
            .into_iter()
            .find(|p| p.name == "run_id")
            .and_then(|p| String::from_utf8(p.data).ok());
    }
    serde_json::from_slice::<serde_json::Value>(req.body())
        .ok()?
        .get("run_id")?
        .as_str()
        .map(str::to_string)
}

/// The guard over every route: a credential is required (401 without one), and the relation the
/// route names is checked on the edge face (403 when it is missing).
///
/// `AllowAll` is the explicit unauthenticated mode and passes everything; the fixture replay runs
/// under it. Anything else goes through one `DurableRel::check` per request.
fn auth_layer() -> impl Fn(BoxHandler) -> BoxHandler + Send + Sync + 'static {
    move |inner: BoxHandler| {
        let gated: BoxHandler = std::sync::Arc::new(move |req: Request| {
            let refusal = {
                let st = state(&req);
                match &st.auth {
                    MlflowAuth::AllowAll => None,
                    MlflowAuth::Edge { .. } => match principal(&req) {
                        None => Some(MlflowError::unauthorized(
                            "no principal: send `Authorization: Bearer <subject>` or `X-MLflow-Principal`",
                        )),
                        Some(who) => {
                            let (object, relation) = route_requirement(&req);
                            st.auth.require(Some(&who), &object, relation).err()
                        }
                    },
                }
            };
            match refusal {
                Some(error) => {
                    let response = error_response(&error);
                    Box::pin(std::future::ready(response))
                }
                None => inner(req),
            }
        });
        gated
    }
}

/// Run one operation against the locked service and answer in MLflow's envelope.
fn with_service<T: serde::Serialize>(
    req: &Request,
    f: impl FnOnce(&mut MlflowService) -> MlflowResult<T>,
) -> Response {
    let st = state(req);
    let mut service = st.service.lock().unwrap_or_else(|e| e.into_inner());
    match f(&mut service) {
        Ok(value) => ok(&value),
        Err(e) => error_response(&e),
    }
}

async fn experiments_create(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: CreateExperimentRequest = body(&req)?;
        svc.create_experiment(request)
    })
}

async fn experiments_get_by_name(req: Request) -> Response {
    let Some(name) = query(&req, "experiment_name") else {
        return error_response(&MlflowError::invalid("`experiment_name` is required"));
    };
    with_service(&req, |svc| svc.get_experiment_by_name(&name))
}

async fn runs_create(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: CreateRunRequest = body(&req)?;
        svc.create_run(request)
    })
}

async fn runs_log_metric(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: LogMetricRequest = body(&req)?;
        svc.log_metric(request)?;
        Ok(serde_json::json!({}))
    })
}

async fn runs_log_parameter(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: LogParamRequest = body(&req)?;
        svc.log_param(request)?;
        Ok(serde_json::json!({}))
    })
}

async fn runs_log_batch(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: LogBatchRequest = body(&req)?;
        svc.log_batch(request)?;
        Ok(serde_json::json!({}))
    })
}

async fn runs_set_tag(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: SetTagRequest = body(&req)?;
        svc.set_tag(request)?;
        Ok(serde_json::json!({}))
    })
}

async fn runs_update(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: UpdateRunRequest = body(&req)?;
        svc.update_run(request)
    })
}

async fn runs_update_info(req: Request) -> Response {
    runs_update(req).await
}

async fn runs_get(req: Request) -> Response {
    let Some(run_id) = query(&req, "run_id") else {
        return error_response(&MlflowError::invalid("`run_id` is required"));
    };
    let st = state(&req);
    let service = st.service.lock().unwrap_or_else(|e| e.into_inner());
    match service.run_view(&run_id) {
        Some(run) => ok(&GetRunResponse { run }),
        None => error_response(&MlflowError::not_found(format!(
            "run `{run_id}` does not exist"
        ))),
    }
}

async fn runs_search(req: Request) -> Response {
    with_service(&req, |svc| {
        let request: SearchRunsRequest = body(&req)?;
        svc.search_runs(request)
    })
}

async fn metrics_get_history(req: Request) -> Response {
    let (Some(run_id), Some(key)) = (query(&req, "run_id"), query(&req, "metric_key")) else {
        return error_response(&MlflowError::invalid(
            "`run_id` and `metric_key` are required",
        ));
    };
    let st = state(&req);
    let service = st.service.lock().unwrap_or_else(|e| e.into_inner());
    ok(&MetricHistoryResponse {
        metrics: service.metric_history(&run_id, &key),
    })
}

async fn artifacts_list(req: Request) -> Response {
    let Some(run_id) = query(&req, "run_id") else {
        return error_response(&MlflowError::invalid("`run_id` is required"));
    };
    let path = query(&req, "path").unwrap_or_default();
    let st = state(&req);
    let service = st.service.lock().unwrap_or_else(|e| e.into_inner());
    ok(&service.artifacts(&run_id, &path))
}

async fn runs_log_artifact(req: Request) -> Response {
    let content_type = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let parts = match parse_multipart(&content_type, req.body()) {
        Ok(p) => p,
        Err(e) => return error_response(&e),
    };
    let run_id = parts
        .iter()
        .find(|p| p.name == "run_id")
        .and_then(|p| String::from_utf8(p.data.clone()).ok());
    let Some(run_id) = run_id else {
        return error_response(&MlflowError::invalid(
            "the multipart body needs a `run_id` field",
        ));
    };
    let artifact_path = parts
        .iter()
        .find(|p| p.name == "artifact_path")
        .and_then(|p| String::from_utf8(p.data.clone()).ok())
        .unwrap_or_default();
    let Some(file) = parts.iter().find(|p| p.name == "file") else {
        return error_response(&MlflowError::invalid(
            "the multipart body needs a `file` field",
        ));
    };
    let name = file
        .filename
        .clone()
        .unwrap_or_else(|| "artifact".to_string());
    let path = if artifact_path.is_empty() {
        name
    } else {
        format!("{}/{}", artifact_path.trim_end_matches('/'), name)
    };
    with_service(&req, |svc| svc.log_artifact(&run_id, &path, &file.data))
}

async fn not_found(req: Request) -> Response {
    error_response(&MlflowError {
        status: 404,
        code: error_code::ENDPOINT_NOT_FOUND.to_string(),
        message: format!(
            "no route registered for {} {}",
            req.method(),
            req.uri().path()
        ),
    })
}

// ── multipart ──────────────────────────────────────────────────────────────

/// One part of a multipart body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    /// The form field name.
    pub name: String,
    /// The uploaded file name, for a file part.
    pub filename: Option<String>,
    /// The part's bytes.
    pub data: Vec<u8>,
}

/// Parse `multipart/form-data`.
///
/// # Errors
/// The content type is not multipart, or the boundary is missing from the body.
pub fn parse_multipart(content_type: &str, body: &[u8]) -> MlflowResult<Vec<Part>> {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("boundary="))
        .map(|b| b.trim_matches('"').to_string())
        .ok_or_else(|| {
            MlflowError::invalid("content-type is not multipart/form-data with a boundary")
        })?;
    let delimiter = format!("--{boundary}");
    let text = body;
    let mut parts = Vec::new();
    let mut start = 0usize;
    while let Some(found) = find(text, delimiter.as_bytes(), start) {
        if found > start {
            let chunk = &text[start..found];
            let chunk = chunk.strip_suffix(b"\r\n").unwrap_or(chunk);
            let chunk = chunk.strip_prefix(b"\r\n").unwrap_or(chunk);
            if !chunk.is_empty() {
                parts.push(parse_part(chunk)?);
            }
        }
        start = found + delimiter.len();
        if text[start..].starts_with(b"--") {
            break;
        }
    }
    Ok(parts)
}

/// One part: headers, a blank line, then the bytes.
fn parse_part(chunk: &[u8]) -> MlflowResult<Part> {
    let split = find(chunk, b"\r\n\r\n", 0)
        .ok_or_else(|| MlflowError::invalid("a multipart part has no header terminator"))?;
    let headers = std::str::from_utf8(&chunk[..split])
        .map_err(|_| MlflowError::invalid("multipart headers are not UTF-8"))?;
    let mut data = &chunk[split + 4..];
    if data.ends_with(b"\r\n") {
        data = &data[..data.len() - 2];
    }
    let disposition = headers
        .lines()
        .find_map(|l| {
            l.strip_prefix("Content-Disposition:")
                .or_else(|| l.strip_prefix("content-disposition:"))
        })
        .unwrap_or("");
    let field = |name: &str| {
        disposition
            .split(';')
            .map(str::trim)
            .find_map(|p| p.strip_prefix(&format!("{name}=")))
            .map(|v| v.trim_matches('"').to_string())
    };
    let name =
        field("name").ok_or_else(|| MlflowError::invalid("a multipart part has no `name`"))?;
    Ok(Part {
        name,
        filename: field("filename"),
        data: data.to_vec(),
    })
}

/// The byte offset of `needle` in `haystack` at or after `from`.
fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}
