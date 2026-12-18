//! `MemoryHarnessDomain` — RRSI domain adapter for episodic memory harnesses.
//!
//! Evaluates candidate `ContextPackConfig` and `FusionModel` configurations over
//! episodic QA benchmark cases (`BenchmarkCase`), tracking evidence-turn recall,
//! QA accuracy, and `PackedContext::estimated_tokens` policy cost accounting.

#![allow(non_snake_case)]

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::memory::auto::rrsi::domain::Domain;
use crate::memory::auto::rrsi::evaluate::{
    aggregate, Evaluator, PairedEvalResult, QuestionClass, TaskResult,
};
use crate::memory::auto::rrsi::selection::ResolutionReport;
use crate::memory::context_pack::{pack_from_records, ContextPackConfig};
use crate::memory::json_compat::{jbool, jnum, jobj, jstr, parse_json, to_json, TermExt, Value};
use crate::memory::qa::Verdict;
use crate::memory::{BenchmarkCase, FusionModel, MemoryStore};

/// RRSI domain adapter for episodic memory context packing and fusion search.
#[derive(Clone, Debug)]
pub struct MemoryHarnessDomain {
    /// Domain name identifier.
    pub name: String,
    /// Path of the evolvable harness directory.
    pub harness_path: String,
    /// Evolve-set benchmark cases.
    pub evolve_cases: HashMap<String, BenchmarkCase>,
    /// Held-out benchmark cases for OOD validation.
    pub heldout_cases: HashMap<String, BenchmarkCase>,
    /// Baseline context pack configuration.
    pub base_config: ContextPackConfig,
    /// Baseline retrieval fusion model.
    pub base_fusion: FusionModel,
    /// Candidate-specific configurations mapped by job ID.
    pub candidate_configs: HashMap<String, (ContextPackConfig, FusionModel)>,
    /// Minimum score floor enforced by domain guards.
    pub min_score_floor: f64,
    /// Top-k retrieval hits to seed context packing from.
    pub top_k: usize,
    /// Flag tracking whether any zero-blind-truncation invariant was violated.
    pub blind_truncation_violation: Arc<AtomicBool>,
}

impl MemoryHarnessDomain {
    /// Create a new memory harness domain with evolve and heldout case sets.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        evolve_cases: HashMap<String, BenchmarkCase>,
        heldout_cases: HashMap<String, BenchmarkCase>,
        base_config: ContextPackConfig,
        base_fusion: FusionModel,
    ) -> Self {
        Self {
            name: name.into(),
            harness_path: ".".to_string(),
            evolve_cases,
            heldout_cases,
            base_config,
            base_fusion,
            candidate_configs: HashMap::new(),
            min_score_floor: 0.10,
            top_k: 1,
            blind_truncation_violation: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Set the top-k seed retrieval budget.
    #[must_use]
    pub fn with_top_k(mut self, top_k: usize) -> Self {
        self.top_k = top_k;
        self
    }

    /// Register a named candidate configuration for a job ID.
    #[must_use]
    pub fn with_candidate_config(
        mut self,
        job: impl Into<String>,
        config: ContextPackConfig,
        fusion: FusionModel,
    ) -> Self {
        self.candidate_configs.insert(job.into(), (config, fusion));
        self
    }

    /// Set the minimum score floor.
    #[must_use]
    pub fn with_min_score_floor(mut self, floor: f64) -> Self {
        self.min_score_floor = floor;
        self
    }

    /// Set or clear the blind truncation violation flag.
    pub fn set_blind_truncation(&self, violated: bool) {
        self.blind_truncation_violation
            .store(violated, Ordering::SeqCst);
    }

    /// Resolve the active context pack config and fusion model for a job.
    #[must_use]
    pub fn resolve_config(&self, root: &Path, job: &str) -> (ContextPackConfig, FusionModel) {
        if let Some(pair) = self.candidate_configs.get(job) {
            return pair.clone();
        }

        let file_path = root.join("context_pack.json");
        if file_path.exists() {
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                if let Ok(v) = parse_json::<Value>(&content) {
                    let neighbor_radius = v
                        .get("neighbor_radius")
                        .and_then(|t| t.as_u64())
                        .map(|n| n as usize)
                        .unwrap_or(self.base_config.neighbor_radius);
                    let mut cfg = self.base_config.clone();
                    cfg.neighbor_radius = neighbor_radius;
                    return (cfg, self.base_fusion.clone());
                }
            }
        }

        (self.base_config.clone(), self.base_fusion.clone())
    }

    /// Re-answer one question deterministically (M1's replay hook).
    ///
    /// The memory harness's answerer is extractive and has no sampling
    /// temperature, so this reproduces the first run by construction:
    /// a question both evaluations got wrong stays wrong here, and
    /// `QuestionClass::ReplayCorrect` is reachable only for a domain
    /// whose answerer samples. The hook exists so the class is a real
    /// measurement rather than an assumption.
    #[must_use]
    pub fn replay_question(&self, root: &Path, job: &str, id: &str) -> Option<bool> {
        let (config, fusion) = self.resolve_config(root, job);
        let case = self
            .evolve_cases
            .get(id)
            .or_else(|| self.heldout_cases.get(id))?;
        let store = MemoryStore::from_records(case.memories.clone());
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            &case.question,
            case.question_session,
            self.top_k,
            &fusion,
        );
        let packed = pack_from_records(&hits, &case.memories, None, &config);
        let answer = crate::memory::qa::answer_span_in_passage(&case.question, &packed.text)?;
        Some(crate::memory::qa::judge(&answer.answer, &case.answer).supported)
    }

    /// Evaluate one candidate twice and classify every question (M1),
    /// paired against `parent`'s classes when supplied (M2/M3).
    ///
    /// Opt-in: this costs one extra evaluation of the same candidate plus
    /// one replay per doubly-wrong question, and nothing on the default
    /// path calls it.
    #[must_use]
    pub fn evaluate_candidate_twice(
        &self,
        evaluator: &Evaluator,
        root: &Path,
        runs_dir: &Path,
        job: &str,
        k: usize,
        parent: Option<&HashMap<String, QuestionClass>>,
    ) -> PairedEvalResult {
        let ids = self.evolve_ids();
        evaluator.evaluate_twice(
            job,
            &ids,
            k,
            parent,
            |job_variant: &str, ids: &[String], k: usize| {
                self.run(root, runs_dir, job_variant, ids, k);
                let (per_task, extra) = self.score(runs_dir, job_variant, ids, k);
                aggregate(job_variant, k, per_task, extra)
            },
            Some(|job_base: &str, id: &str| self.replay_question(root, job_base, id)),
        )
    }

    /// The split's resolution report (M10) from a paired result's
    /// measured no-edit flip rate.
    #[must_use]
    pub fn resolution_report(&self, paired: &PairedEvalResult, delta: f64) -> ResolutionReport {
        ResolutionReport::compute(
            paired.outcomes.len(),
            paired.eps_plus + paired.eps_minus,
            delta,
        )
    }
}

impl Domain for MemoryHarnessDomain {
    fn name(&self) -> &str {
        &self.name
    }

    fn harness_path(&self) -> &str {
        &self.harness_path
    }

    fn evolve_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.evolve_cases.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn heldout_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.heldout_cases.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn run(&self, root: &Path, runs_dir: &Path, job: &str, ids: &[String], _k: usize) {
        let (config, fusion) = self.resolve_config(root, job);
        let job_dir = runs_dir.join("jobs").join(job);
        let _ = std::fs::create_dir_all(&job_dir);

        for id in ids {
            let trial_file = job_dir.join(format!("{id}.json"));
            if trial_file.exists() {
                continue;
            }

            let Some(case) = self
                .evolve_cases
                .get(id)
                .or_else(|| self.heldout_cases.get(id))
            else {
                continue;
            };

            let store = MemoryStore::from_records(case.memories.clone());
            let hits = store.search(
                &crate::memory::access::QueryContext::from_launch_env(),
                &case.question,
                case.question_session,
                self.top_k,
                &fusion,
            );
            let packed = pack_from_records(&hits, &case.memories, None, &config);

            // 1. Evidence-turn recall
            let evidence_recall = if case.evidence.is_empty() {
                1.0
            } else {
                let packed_turn_ids: HashSet<&str> =
                    packed.spans.iter().map(|s| s.turn_id.as_str()).collect();
                let matched = case
                    .evidence
                    .iter()
                    .filter(|ev| packed_turn_ids.contains(ev.as_str()))
                    .count();
                matched as f64 / case.evidence.len() as f64
            };

            // 2. Extractive QA answerer + string judge
            let answer_span =
                crate::memory::qa::answer_span_in_passage(&case.question, &packed.text);
            let verdict = if let Some(ans) = answer_span {
                crate::memory::qa::judge(&ans.answer, &case.answer)
            } else {
                Verdict {
                    supported: false,
                    f1: 0.0,
                }
            };

            let qa_score = if verdict.supported { 1.0 } else { verdict.f1 };

            // Combined reward: balanced average of evidence recall and QA accuracy
            let reward = 0.5 * evidence_recall + 0.5 * qa_score;
            let tokens = packed.estimated_tokens as f64;

            let record = jobj(vec![
                ("id", jstr(id)),
                ("reward", jnum(reward)),
                ("tokens", jnum(tokens)),
                ("evidence_recall", jnum(evidence_recall)),
                ("qa_supported", jbool(verdict.supported)),
                ("qa_f1", jnum(verdict.f1)),
            ]);

            let _ = std::fs::write(&trial_file, to_json(&record));
        }
    }

    fn score(
        &self,
        runs_dir: &Path,
        job: &str,
        ids: &[String],
        k: usize,
    ) -> (HashMap<String, TaskResult>, HashMap<String, Value>) {
        let job_dir = runs_dir.join("jobs").join(job);
        let mut per_task = HashMap::new();
        let mut total_recall = 0.0;
        let mut scored_count = 0;

        for id in ids {
            let trial_file = job_dir.join(format!("{id}.json"));
            if let Ok(content) = std::fs::read_to_string(&trial_file) {
                if let Ok(val) = parse_json::<Value>(&content) {
                    let reward = val.get("reward").and_then(|t| t.as_f64()).unwrap_or(0.0);
                    let tokens = val.get("tokens").and_then(|t| t.as_f64()).unwrap_or(0.0);
                    let rec = val
                        .get("evidence_recall")
                        .and_then(|t| t.as_f64())
                        .unwrap_or(0.0);

                    total_recall += rec;
                    scored_count += 1;

                    per_task.insert(
                        id.clone(),
                        TaskResult {
                            rewards: vec![reward; k],
                            weights: vec![1.0; k],
                            tokens: vec![Some(tokens); k],
                            missing: 0,
                            extra: [
                                // M1: the judge's verdict rides on the
                                // scored task so the paired classifier
                                // reads the same `Verdict` the run did.
                                (
                                    "qa_supported".to_owned(),
                                    jbool(
                                        val.get("qa_supported")
                                            .and_then(|t| t.as_bool())
                                            .unwrap_or(false),
                                    ),
                                ),
                                (
                                    "qa_f1".to_owned(),
                                    jnum(val.get("qa_f1").and_then(|t| t.as_f64()).unwrap_or(0.0)),
                                ),
                            ]
                            .into_iter()
                            .collect(),
                        },
                    );
                    continue;
                }
            }

            // Missing trial penalty: reward 0.0 charged against full denominator
            per_task.insert(
                id.clone(),
                TaskResult {
                    rewards: vec![0.0; k],
                    weights: vec![1.0; k],
                    tokens: vec![None; k],
                    missing: k,
                    extra: HashMap::new(),
                },
            );
        }

        let mean_recall = if scored_count > 0 {
            total_recall / scored_count as f64
        } else {
            0.0
        };

        let mut extra = HashMap::new();
        extra.insert("job".to_string(), jstr(job));
        extra.insert("mean_evidence_recall".to_string(), jnum(mean_recall));

        (per_task, extra)
    }

    fn guards(&self, _incumbent_S: f64, candidate_S: f64) -> Vec<String> {
        let mut g = Vec::new();
        if candidate_S < self.min_score_floor {
            g.push(format!(
                "score floor violated: candidate S {:.4} < floor {:.4}",
                candidate_S, self.min_score_floor
            ));
        }
        if self.blind_truncation_violation.load(Ordering::SeqCst) {
            g.push(
                "zero-blind-truncation invariant violated: mid-string truncation detected"
                    .to_string(),
            );
        }
        g
    }

    fn critic_patterns(&self) -> Vec<(String, String)> {
        let mut patterns = vec![
            (
                r"(?i)\b(conv|session|group)_[0-9a-fA-F]{6,}\b".to_string(),
                "hardcoded dataset conversation ID in diff".to_string(),
            ),
            (
                r"\bD[0-9]+:[0-9]+\b".to_string(),
                "hardcoded turn coordinate in diff".to_string(),
            ),
            (
                r#"(?i)gold_answer\s*[:=]\s*["'][^"']+["']"#.to_string(),
                "hardcoded gold answer in diff".to_string(),
            ),
            (
                r#"(?i)hardcoded_entity\s*[:=]"#.to_string(),
                "hardcoded entity literal in diff".to_string(),
            ),
        ];

        for case in self
            .evolve_cases
            .values()
            .chain(self.heldout_cases.values())
        {
            if case.answer.len() >= 4 {
                patterns.push((
                    regex::escape(&case.answer),
                    format!("hardcoded gold answer literal '{}' in diff", case.answer),
                ));
            }
            for ev in &case.evidence {
                patterns.push((
                    regex::escape(ev),
                    format!("hardcoded evidence turn coordinate '{ev}' in diff"),
                ));
            }
        }

        patterns
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::auto::rrsi::components::Component;
    use crate::memory::auto::rrsi::critic::CriticOutcome;
    use crate::memory::auto::rrsi::selection::{select_round, SelectionConfig};
    use crate::memory::context_pack::WindowBudget;
    use crate::memory::MemoryRecord;

    fn build_test_domain(temp_dir: &Path) -> MemoryHarnessDomain {
        let records = vec![
            MemoryRecord::from_text(
                0,
                1,
                0,
                Some("D1:0".to_string()),
                false,
                "Berlin is the location.",
            ),
            MemoryRecord::from_text(
                1,
                1,
                1,
                Some("D1:1".to_string()),
                true,
                "The central operations billing ledger infrastructure is deployed here.",
            ),
            MemoryRecord::from_text(
                2,
                1,
                2,
                Some("D1:2".to_string()),
                false,
                "Additional monitoring systems run in the background.",
            ),
        ];

        let case = BenchmarkCase {
            question: "Which location is the central operations billing ledger infrastructure deployed in?".to_string(),
            answer: "Berlin".to_string(),
            evidence: vec!["D1:0".to_string(), "D1:1".to_string()],
            memories: records,
            question_session: 1,
            group_id: 1,
        };

        let mut evolve = HashMap::new();
        evolve.insert("task-billing-01".to_string(), case);

        let base_config = ContextPackConfig {
            neighbor_radius: 0, // Baseline misses turn 0
            budget: WindowBudget::new(8192, 800, 1024, 512),
            ..ContextPackConfig::default()
        };

        let base_fusion = FusionModel::default();

        let mut domain = MemoryHarnessDomain::new(
            "test-memory-domain",
            evolve,
            HashMap::new(),
            base_config,
            base_fusion.clone(),
        );
        domain.harness_path = temp_dir.to_string_lossy().to_string();
        domain.top_k = 1;
        domain
    }

    #[test]
    fn test_critic_rejects_leaked_diff() {
        let temp_dir = std::env::temp_dir().join(format!(
            "test_critic_leakage_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let domain = build_test_domain(&temp_dir);
        let critic = domain.critic();

        // 1. Rejects diff hardcoding gold answer literal ("Berlin")
        let diff_gold = "+ let target = \"Berlin\";";
        let outcome = critic.review(diff_gold, &[], 0, "");
        assert!(!outcome.admissible());
        match outcome {
            CriticOutcome::Reject { reasons } => {
                assert!(reasons.iter().any(|r| r.contains("Berlin")));
            }
            _ => panic!("expected CriticOutcome::Reject"),
        }

        // 2. Rejects diff hardcoding evidence turn ("D1:0")
        let diff_ev = "+ let anchor = \"D1:0\";";
        let outcome_ev = critic.review(diff_ev, &[], 0, "");
        assert!(!outcome_ev.admissible());

        // 3. Rejects diff hardcoding dataset conversation id
        let diff_conv = "+ let session_id = \"conv_a1b2c3d4\";";
        let outcome_conv = critic.review(diff_conv, &[], 0, "");
        assert!(!outcome_conv.admissible());
    }

    #[test]
    fn test_evaluate_and_select_multi_resolution_gain_vs_bloated() {
        let temp_dir = std::env::temp_dir().join(format!(
            "test_select_multires_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let runs_dir = temp_dir.join("runs");

        let domain = build_test_domain(&temp_dir);

        // Baseline: radius = 0, misses adjacent turn D1:0 with "Berlin"
        let eval_base = domain.evaluate_candidate(&temp_dir, &runs_dir, "job-base", 1);
        let base_S = eval_base.S;
        let base_C = eval_base.C;
        assert!(
            base_S < 1.0,
            "baseline without neighbor expansion should miss full recall"
        );

        // Candidate 1 (pm2_multires): radius = 2 with multi-resolution budget
        let cand_config = ContextPackConfig {
            neighbor_radius: 2,
            budget: WindowBudget::new(8192, 800, 1024, 512),
            ..ContextPackConfig::default()
        };

        let domain =
            domain.with_candidate_config("job-cand-pm2", cand_config, FusionModel::default());

        let eval_cand = domain.evaluate_candidate(&temp_dir, &runs_dir, "job-cand-pm2", 1);
        let cand_S = eval_cand.S;
        let cand_C = eval_cand.C;

        // Candidate has higher score due to capturing evidence turn
        assert!(
            cand_S > base_S,
            "candidate must gain over baseline: cand_S={cand_S}, base_S={base_S}"
        );

        let cfg = SelectionConfig::default();
        let incumbent_counts = HashMap::new();
        let guard_fn =
            |inc: f64, cand: Option<f64>| cand.map(|c| domain.guards(inc, c)).unwrap_or_default();

        let candidates = vec![
            (
                "cand-pm2".to_string(),
                Some(cand_S),
                cand_C,
                vec![Component::Memory],
            ),
            (
                "cand-bloated".to_string(),
                Some(base_S - 0.1),                  // regressing score
                Some(base_C.unwrap_or(50.0) * 10.0), // 10x cost
                vec![Component::Memory],
            ),
        ];

        let (winner, decisions) = select_round(
            &candidates,
            base_S,
            base_C,
            base_S,
            cfg.delta,
            &cfg,
            &incumbent_counts,
            guard_fn,
        );

        // cand-pm2 must be admitted and chosen as winner
        assert_eq!(winner, Some("cand-pm2".to_string()));
        let dec_cand = decisions.iter().find(|d| d.variant == "cand-pm2").unwrap();
        assert!(dec_cand.admissible);

        // cand-bloated must be rejected
        let dec_bloated = decisions
            .iter()
            .find(|d| d.variant == "cand-bloated")
            .unwrap();
        assert!(!dec_bloated.admissible);
    }
}
