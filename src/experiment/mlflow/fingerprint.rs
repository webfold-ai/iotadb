//! The MLflow identity → [`Fingerprint`] derivation, shared by the file-store adapter and the
//! tracking HTTP face.
//!
//! MLflow identifies a run by an experiment, an entry point, a model tag, a bag of parameters and
//! a dataset. [`Fingerprint`] wants exactly five of those, so the mapping is stated once here and
//! both readers use it:
//!
//! | Fingerprint field | MLflow source |
//! |---|---|
//! | `suite` | the experiment's name |
//! | `target` | `mlflow.project.entryPoint`, else the basename of `mlflow.source.name` |
//! | `model` | the `model` tag, else the `model` parameter |
//! | `config_digest` | `sha256` over the parameters sorted by key, each as `key=value` + NUL |
//! | `dataset_digest` | the dataset input's `dataset.digest`, else a `dataset`/`mlflow.dataset.digest` tag |
//!
//! The same five fields produce the same key whichever tool recorded the run, which is the whole
//! point of the fingerprint being format-blind.
//!
//! The sixth field, `source_digest`, is **not** derived here: MLflow's identity says nothing about
//! the code a run was built from, so the caller carries the stored run's own column onto the
//! derived fingerprint with [`Fingerprint::with_source_digest`]. A rebuild that dropped it would
//! answer a six-field question with a five-field key.

use std::collections::BTreeMap;

use crate::experiment::schema::{sha256_hex, Fingerprint, UNKNOWN};

/// The parameter digest: `sha256` over the parameters sorted by key, each `key=value` NUL-terminated.
///
/// NUL-terminated so no key or value can forge a different pair set by containing the separator.
/// No parameters is [`UNKNOWN`], not the digest of the empty string: a run that logged nothing
/// must not match a run that logged an empty parameter.
#[must_use]
pub fn config_digest(params: &BTreeMap<String, String>) -> String {
    if params.is_empty() {
        return UNKNOWN.to_string();
    }
    let mut buf = Vec::new();
    for (key, value) in params {
        buf.extend_from_slice(key.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(value.as_bytes());
        buf.push(0);
    }
    sha256_hex(&buf)
}

/// The dataset digest from whatever the run said about its data.
///
/// A value that already looks like a digest (hex, or `sha256:`-prefixed) is used as it stands; a
/// path or a name is digested, so it is still a stable identity rather than a collision on the
/// string "train.jsonl". Nothing said is [`UNKNOWN`].
#[must_use]
pub fn dataset_digest(dataset: Option<&str>) -> String {
    let Some(dataset) = dataset.map(str::trim).filter(|d| !d.is_empty()) else {
        return UNKNOWN.to_string();
    };
    if let Some(rest) = dataset.strip_prefix("sha256:") {
        return rest.to_string();
    }
    let is_hex = dataset.len() >= 16 && dataset.chars().all(|c| c.is_ascii_hexdigit());
    if is_hex {
        return dataset.to_ascii_lowercase();
    }
    sha256_hex(dataset.as_bytes())
}

/// The entry point / target: the project entry point, else the source's basename.
#[must_use]
pub fn target(entry_point: Option<&str>, source_name: Option<&str>) -> String {
    if let Some(entry) = entry_point.map(str::trim).filter(|e| !e.is_empty()) {
        return entry.to_string();
    }
    let Some(source) = source_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return UNKNOWN.to_string();
    };
    let base = source.rsplit(['/', '\\']).next().unwrap_or(source);
    base.strip_prefix("file:").unwrap_or(base).to_string()
}

/// Build the five-field key.
#[must_use]
pub fn derive(
    suite: &str,
    target: &str,
    model_tag: &str,
    params: &BTreeMap<String, String>,
    dataset: Option<&str>,
) -> Fingerprint {
    Fingerprint::new(
        suite,
        target,
        model_tag,
        config_digest(params),
        dataset_digest(dataset),
    )
}

/// The model under test: the `model` tag, else the `model` parameter.
///
/// Both faces call this, so a run whose model is a logged parameter (the normal MLflow path) and
/// the same run absorbed from `mlruns/` resolve the field identically.
#[must_use]
pub fn model(tags: &BTreeMap<String, String>, params: &BTreeMap<String, String>) -> String {
    tags.get("model")
        .or_else(|| params.get("model"))
        .cloned()
        .unwrap_or_default()
}

/// The dataset digest: the dataset input when the face read one, else the `dataset` /
/// `mlflow.dataset.digest` tag.
#[must_use]
pub fn dataset(tags: &BTreeMap<String, String>, input: Option<&str>) -> Option<String> {
    input.map(str::to_string).or_else(|| {
        tags.get("dataset")
            .or_else(|| tags.get("mlflow.dataset.digest"))
            .cloned()
    })
}

/// One MLflow run's identity, as either face can see it.
///
/// The file-store adapter fills `dataset_input` from `inputs/<id>/dataset.json`; the tracking
/// face fills it from nothing (there is no `runs/log-inputs` route yet) and the tag fallback in
/// [`dataset`] applies. Everything else comes from the run's tags and parameters on both faces.
#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    /// The experiment's name (the fingerprint's `suite`).
    pub experiment: &'a str,
    /// The run's tags.
    pub tags: &'a BTreeMap<String, String>,
    /// The run's parameters.
    pub params: &'a BTreeMap<String, String>,
    /// A dataset digest read from MLflow's inputs directory, when the face has one.
    pub dataset_input: Option<&'a str>,
}

impl Identity<'_> {
    /// The canonical fingerprint of this identity.
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        let dataset = dataset(self.tags, self.dataset_input);
        derive(
            self.experiment,
            &target(
                self.tags
                    .get("mlflow.project.entryPoint")
                    .map(String::as_str),
                self.tags.get("mlflow.source.name").map(String::as_str),
            ),
            &model(self.tags, self.params),
            self.params,
            dataset.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn the_parameter_digest_is_order_independent_and_nul_separated() {
        let a = params(&[("lr", "0.1"), ("epochs", "3")]);
        let b = params(&[("epochs", "3"), ("lr", "0.1")]);
        assert_eq!(config_digest(&a), config_digest(&b));
        // A boundary cannot be forged: moving a character across the separator changes the digest.
        assert_ne!(
            config_digest(&params(&[("a", "bc")])),
            config_digest(&params(&[("ab", "c")]))
        );
        assert_eq!(config_digest(&BTreeMap::new()), UNKNOWN);
    }

    #[test]
    fn a_dataset_is_a_digest_whether_it_arrives_as_one_or_as_a_path() {
        assert_eq!(dataset_digest(Some("sha256:abc123")), "abc123");
        assert_eq!(dataset_digest(Some("0123456789abcdef")), "0123456789abcdef");
        assert_eq!(
            dataset_digest(Some("train.jsonl")),
            sha256_hex(b"train.jsonl")
        );
        assert_eq!(dataset_digest(None), UNKNOWN);
        assert_eq!(dataset_digest(Some("  ")), UNKNOWN);
    }

    #[test]
    fn the_target_prefers_the_entry_point_then_the_source_basename() {
        assert_eq!(target(Some("main"), Some("/a/b/train.py")), "main");
        assert_eq!(target(None, Some("/a/b/train.py")), "train.py");
        assert_eq!(target(None, None), UNKNOWN);
    }

    #[test]
    fn the_model_is_the_tag_then_the_parameter() {
        let mut tags = BTreeMap::new();
        let mut params = params(&[("model", "ridge")]);
        assert_eq!(
            model(&tags, &params),
            "ridge",
            "a model logged as a parameter is still the model"
        );
        tags.insert("model".to_string(), "tagged".to_string());
        assert_eq!(
            model(&tags, &params),
            "tagged",
            "the tag wins over the parameter"
        );
        params.remove("model");
        tags.remove("model");
        assert_eq!(
            model(&tags, &params),
            "",
            "nothing said is UNKNOWN after Fingerprint::new"
        );
    }

    #[test]
    fn the_dataset_prefers_a_read_input_over_a_tag() {
        let mut tags = BTreeMap::new();
        tags.insert("dataset".to_string(), "sha256:tagged".to_string());
        assert_eq!(
            dataset(&tags, Some("sha256:input")).as_deref(),
            Some("sha256:input")
        );
        assert_eq!(dataset(&tags, None).as_deref(), Some("sha256:tagged"));
        tags.clear();
        tags.insert(
            "mlflow.dataset.digest".to_string(),
            "sha256:other".to_string(),
        );
        assert_eq!(dataset(&tags, None).as_deref(), Some("sha256:other"));
        assert_eq!(dataset(&BTreeMap::new(), None), None);
    }
}
