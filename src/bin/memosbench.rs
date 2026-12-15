//! Rust-native HaluMem operation benchmark for the MemOS-isomorphic path.
//!
//! This binary consumes HaluMem's raw per-user JSONL directly. No Python conversion is involved:
//! sessions, roles, timestamps, reference memory-point ids, update links, and questions remain
//! nested in the source record while the MemCube receives sessions incrementally.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::memos::{MemCube, MemCubeConfig, MemoryKind, SessionTurn};
use iotadb::memory::{qa::judge, FusionModel, MemOpsPolicy};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    users: usize,
    sessions: usize,
    turns: usize,
    reference_points: usize,
    matched_reference_points: usize,
    extracted_units: usize,
    matched_extracted_units: usize,
    updates: usize,
    correct_updates: usize,
    update_omissions: usize,
    questions: usize,
    qa_supported: usize,
    qa_f1: f64,
    rejected: usize,
}

fn main() {
    let path = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: memosbench --dataset HaluMem-Medium.jsonl [--limit-users N]");
        std::process::exit(2);
    });
    let limit_users = arg_value("--limit-users").and_then(|value| value.parse::<usize>().ok());
    let reader = BufReader::new(File::open(&path).unwrap_or_else(|error| fail(&path, error)));
    let mut metrics = Metrics::default();
    let mut started = Instant::now();
    let policy = MemOpsPolicy::default();
    let fusion = FusionModel::default();

    for line in reader.lines() {
        let line = line.unwrap_or_else(|error| fail(&path, error));
        if line.trim().is_empty() {
            continue;
        }
        if limit_users.is_some_and(|limit| metrics.users >= limit) {
            break;
        }
        let user: Value = parse_json(&line).unwrap_or_else(|error| fail(&path, error));
        process_user(&user, &policy, &fusion, &mut metrics);
    }

    let elapsed = started.elapsed().as_secs_f64();
    let ref_total = metrics.reference_points.max(1) as f64;
    let extracted_total = metrics.extracted_units.max(1) as f64;
    let update_total = metrics.updates.max(1) as f64;
    let question_total = metrics.questions.max(1) as f64;
    let extraction_recall = metrics.matched_reference_points as f64 / ref_total;
    let extraction_precision = metrics.matched_extracted_units as f64 / extracted_total;
    println!("dataset={path}");
    println!("implementation=Rust MemOS-isomorphic MemCube; raw HaluMem JSONL; no Python");
    println!(
        "users={} sessions={} turns={}",
        metrics.users, metrics.sessions, metrics.turns
    );
    println!(
        "reference_points={} extracted_units={}",
        metrics.reference_points, metrics.extracted_units
    );
    println!("extraction_recall={extraction_recall:.6}");
    println!("extraction_precision={extraction_precision:.6}");
    println!(
        "extraction_f1={:.6}",
        f1(extraction_recall, extraction_precision)
    );
    println!(
        "updates={} update_accuracy={:.6} update_omission={:.6}",
        metrics.updates,
        metrics.correct_updates as f64 / update_total,
        metrics.update_omissions as f64 / update_total
    );
    println!(
        "qa_questions={} qa_supported_rate={:.6} qa_mean_f1={:.6}",
        metrics.questions,
        metrics.qa_supported as f64 / question_total,
        metrics.qa_f1 / question_total
    );
    println!("rejected={}", metrics.rejected);
    println!("elapsed_s={elapsed:.3}");
    println!("model_calls=0");
    let _ = &mut started;
}

fn process_user(user: &Value, policy: &MemOpsPolicy, fusion: &FusionModel, metrics: &mut Metrics) {
    let user_id = user
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    // The benchmark corpus is synthetic dialogue; its redactor is deliberately the identity.
    let mut cube = MemCube::new(
        MemCubeConfig {
            cube_id: user_id.to_string(),
            owner_id: "benchmark".to_string(),
            classification: "benchmark".to_string(),
        },
        std::sync::Arc::new(|text: &str| text.to_string()),
    );
    cube.grant_reader("benchmark");
    let mut questions: Vec<Value> = Vec::new();
    let Some(sessions) = user.get("sessions").and_then(Value::as_array) else {
        return;
    };
    for (session_id, session) in sessions.iter().enumerate() {
        metrics.sessions += 1;
        let turns = parse_turns(session, session_id, metrics);
        let before = cube.len();
        let kind = session
            .get("memory_points")
            .and_then(Value::as_array)
            .and_then(|points| points.first())
            .and_then(|point| point.get("memory_type"))
            .and_then(Value::as_str)
            .map(memory_kind)
            .unwrap_or(MemoryKind::Text);
        let stats = cube.ingest_session(&turns, kind, policy);
        metrics.extracted_units += stats.added;
        let references = session
            .get("memory_points")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let all_texts = cube.memory_texts(true);
        let active_texts = cube.memory_texts(false);
        for reference in &references {
            let Some(gold) = reference.get("memory_content").and_then(Value::as_str) else {
                continue;
            };
            metrics.reference_points += 1;
            if all_texts
                .iter()
                .any(|candidate| judge(candidate, gold).f1 >= 0.5)
            {
                metrics.matched_reference_points += 1;
            }
            if is_true(reference.get("is_update")) {
                metrics.updates += 1;
                if active_texts
                    .iter()
                    .any(|candidate| judge(candidate, gold).f1 >= 0.5)
                {
                    metrics.correct_updates += 1;
                } else {
                    metrics.update_omissions += 1;
                }
            }
        }
        // Precision is over the actual newly emitted sentence units, not the whole history.
        for id in before..cube.len() {
            let Some(candidate) = cube.memory_text(id) else {
                continue;
            };
            if references.iter().any(|reference| {
                reference
                    .get("memory_content")
                    .and_then(Value::as_str)
                    .is_some_and(|gold| judge(candidate, gold).f1 >= 0.5)
            }) {
                metrics.matched_extracted_units += 1;
            }
        }
        if let Some(session_questions) = session.get("questions").and_then(Value::as_array) {
            questions.extend(session_questions.iter().cloned());
        }
    }
    for question in questions {
        let Some(text) = question.get("question").and_then(Value::as_str) else {
            continue;
        };
        let answer = question.get("answer").and_then(Value::as_str).unwrap_or("");
        metrics.questions += 1;
        if let Ok(Some(produced)) = cube.answer("benchmark", text, 0, 10, fusion) {
            let verdict = judge(&produced, answer);
            metrics.qa_supported += usize::from(verdict.supported);
            metrics.qa_f1 += verdict.f1;
        }
    }
    metrics.users += 1;
}

fn parse_turns(session: &Value, session_id: usize, metrics: &mut Metrics) -> Vec<SessionTurn> {
    let mut turns = Vec::new();
    if let Some(dialogue) = session.get("dialogue").and_then(Value::as_array) {
        for (index, turn) in dialogue.iter().enumerate() {
            let content = turn.get("content").and_then(Value::as_str).unwrap_or("");
            if content.is_empty() {
                continue;
            }
            metrics.turns += 1;
            turns.push(SessionTurn {
                session: session_id,
                turn: turn
                    .get("dialogue_turn")
                    .and_then(Value::as_u64)
                    .unwrap_or(index as u64) as usize,
                role: turn
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                content: content.to_string(),
                timestamp: turn
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        session
                            .get("start_time")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    }),
            });
        }
    }
    turns
}

fn memory_kind(kind: &str) -> MemoryKind {
    let lower = kind.to_ascii_lowercase();
    if lower.contains("persona") {
        MemoryKind::Persona
    } else if lower.contains("event") {
        MemoryKind::Event
    } else if lower.contains("relationship") {
        MemoryKind::Relationship
    } else {
        MemoryKind::Text
    }
}

fn is_true(value: Option<&Value>) -> bool {
    value.and_then(|value| value.as_bool()).unwrap_or_else(|| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| text.eq_ignore_ascii_case("true"))
    })
}

fn f1(precision: f64, recall: f64) -> f64 {
    if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    }
}

fn arg_value(flag: &str) -> Option<String> {
    env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

fn fail<T>(path: &str, error: impl std::fmt::Display) -> T {
    eprintln!("{path}: {error}");
    std::process::exit(1)
}
