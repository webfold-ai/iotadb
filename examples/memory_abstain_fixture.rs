//! One-shot generator of the committed E2 abstention fixture (Orca item 577).
//!
//! It draws the benchmark ONCE with a fixed seed, scores it through the same
//! `MemoryStore` ranking `memory_recall` serves, calibrates the threshold, and
//! writes `fixture.json`, `scores.jsonl` and `calibration.json`. The test
//! (`memoryfold_mcp::tests::the_committed_fixture_calibrates_the_abstain`) reads
//! those files and never regenerates them; this example exists so the record is
//! auditable, not so the set can be redrawn:
//!
//! ```text
//! cargo run --example memory_abstain_fixture -- tests/fixtures/memory-abstain-577
//! ```
//!
//! The corpus is a fictional ops log; the unknown queries are the
//! recipe-question form of Neuro's benchmark (a question about cooking against a
//! store of operations logs), so an unknown query is off-domain BY CONSTRUCTION,
//! never by a hand-picked string that happens to miss.

use iotadb::memory::abstain::{
    mean_interval95, quantile_interval95, threshold_for_precision, CALIBRATION_SEED,
    KNOWN_RECALL_TOLERANCE, TARGET_ABSTAIN_PRECISION,
};
use iotadb::memory::{FusionModel, MemoryRecord, MemoryStore};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

/// SplitMix64: the whole generator's only randomness, so the draw is exactly
/// reproducible from the seed with no dependency on a crate version.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const SERVICES: &[&str] = &[
    "auth",
    "billing",
    "search",
    "ingest",
    "gateway",
    "scheduler",
    "catalog",
    "storage",
    "notify",
    "export",
    "vector",
    "session",
];
const EVENTS: &[&str] = &[
    "p99 latency",
    "error rate",
    "queue depth",
    "disk usage",
    "restart count",
    "cache hit rate",
    "connection pool",
    "replication lag",
    "deploy duration",
    "checkpoint age",
];
const PLACES: &[&str] = &["edge-1", "edge-2", "core-a", "core-b", "batch-1"];
const CAUSES: &[&str] = &[
    "after the schema migration",
    "after the certificate rotation",
    "during the nightly compaction",
    "after the config rollout",
    "while the replica caught up",
    "after the canary promotion",
];
const UNITS: &[&str] = &["ms", "%", "GB", "jobs", "seconds"];
const TIMES: &[&str] = &[
    "00:15", "01:30", "02:45", "03:12", "04:05", "05:20", "06:35", "07:45", "08:10", "09:25",
    "10:40", "11:55", "12:05", "13:20", "14:35", "15:50", "16:15", "17:30", "18:45", "19:05",
    "20:20", "21:35", "22:50", "23:40",
];

const KNOWN_TEMPLATES: usize = 4;

fn known_query(template: usize, service: &str, event: &str, time: &str, place: &str) -> String {
    match template {
        0 => format!("What was {service}'s {event} at {time}?"),
        1 => format!("{service} {event} at {time}: what did the log say?"),
        2 => format!("Which record shows {event} for {service} at {time} on {place}?"),
        _ => format!("At {time}, what happened to {service}'s {event} on {place}?"),
    }
}

const COOK: &[&str] = &[
    "bake", "roast", "simmer", "steam", "grill", "fry", "boil", "proof", "chill", "knead",
];
const DISHES: &[&str] = &[
    "sourdough",
    "rye loaf",
    "shortbread",
    "tomato sauce",
    "mushroom soup",
    "rice pilaf",
    "lentil stew",
    "roast chicken",
    "apple tart",
    "potato gratin",
    "corn bread",
    "fish pie",
];
const INGREDIENTS: &[&str] = &[
    "butter",
    "buttermilk",
    "yeast",
    "honey",
    "salt",
    "olive oil",
    "cream",
    "flour",
    "stock",
    "vinegar",
    "mustard",
    "yogurt",
];
const STATES: &[&str] = &[
    "ready",
    "done",
    "golden",
    "tender",
    "risen",
    "thickened",
    "caramelised",
    "crisp",
];
const MEASURES: &[&str] = &[
    "temperature",
    "time",
    "salt",
    "sugar",
    "liquid",
    "heat",
    "rest",
    "flour",
];

fn unknown_query(template: usize, rng: &mut Rng) -> String {
    let pick = |list: &[&'static str], rng: &mut Rng| list[rng.below(list.len())];
    match template {
        0 => format!(
            "How long should I {} the {} before it is {}?",
            pick(COOK, rng),
            pick(DISHES, rng),
            pick(STATES, rng)
        ),
        1 => format!(
            "What {} does {} need when I {} it?",
            pick(MEASURES, rng),
            pick(INGREDIENTS, rng),
            pick(COOK, rng)
        ),
        2 => format!(
            "Can I use {} instead of {} in the {}?",
            pick(INGREDIENTS, rng),
            pick(INGREDIENTS, rng),
            pick(DISHES, rng)
        ),
        3 => format!(
            "How do I know the {} is {}?",
            pick(DISHES, rng),
            pick(STATES, rng)
        ),
        _ => format!(
            "How much {} goes into a {} when I {} it?",
            pick(INGREDIENTS, rng),
            pick(DISHES, rng),
            pick(COOK, rng)
        ),
    }
}

struct Drawn {
    corpus: Vec<String>,
    known: Vec<(String, usize)>,
    unknown: Vec<String>,
}

fn draw() -> Drawn {
    let mut rng = Rng::new(CALIBRATION_SEED);
    let mut corpus: Vec<String> = Vec::new();
    let mut fields: Vec<(String, String, String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    while corpus.len() < 120 {
        let service = SERVICES[rng.below(SERVICES.len())];
        let event = EVENTS[rng.below(EVENTS.len())];
        let time = TIMES[rng.below(TIMES.len())];
        let place = PLACES[rng.below(PLACES.len())];
        let cause = CAUSES[rng.below(CAUSES.len())];
        let value = 10 + rng.below(990);
        let unit = UNITS[rng.below(UNITS.len())];
        let text = format!("{service} {event} at {time} on {place} was {value} {unit} {cause}.");
        if !seen.insert(text.clone()) {
            continue;
        }
        corpus.push(text);
        fields.push((
            service.to_string(),
            event.to_string(),
            time.to_string(),
            place.to_string(),
        ));
    }

    let mut known: Vec<(String, usize)> = Vec::new();
    let mut combos: HashSet<(usize, usize)> = HashSet::new();
    while known.len() < 200 {
        let target = rng.below(fields.len());
        let template = rng.below(KNOWN_TEMPLATES);
        if !combos.insert((target, template)) {
            continue;
        }
        let (service, event, time, place) = &fields[target];
        known.push((known_query(template, service, event, time, place), target));
    }

    let mut unknown: Vec<String> = Vec::new();
    let mut recipes: HashSet<String> = HashSet::new();
    while unknown.len() < 200 {
        let template = rng.below(5);
        let query = unknown_query(template, &mut rng);
        if recipes.insert(query.clone()) {
            unknown.push(query);
        }
    }
    Drawn {
        corpus,
        known,
        unknown,
    }
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: memory_abstain_fixture <out-dir>");
        std::process::exit(2);
    });
    let out = Path::new(&out);
    fs::create_dir_all(out).expect("create the output directory");

    let drawn = draw();
    let records: Vec<MemoryRecord> = drawn
        .corpus
        .iter()
        .enumerate()
        .map(|(i, text)| MemoryRecord::from_text(i, 0, i, None, false, text.as_str()))
        .collect();
    let store = MemoryStore::from_records(records);
    let fusion = FusionModel::default();

    let mut known_rows: Vec<Value> = Vec::new();
    let mut known_scores: Vec<f32> = Vec::new();
    let mut known_hit: Vec<bool> = Vec::new();
    for (query, target) in &drawn.known {
        let hits = store.search(
            &iotadb::memory::access::QueryContext::from_launch_env(),
            query,
            0,
            5,
            &fusion,
        );
        let top = hits.first().map(|h| h.score).unwrap_or(0.0);
        let hit = hits.iter().any(|h| h.id == *target);
        known_scores.push(top);
        known_hit.push(hit);
        known_rows.push(json!({
            "kind": "known", "query": query, "evidence": [target],
            "top_score": top, "hit_at_5": hit,
        }));
    }

    let mut unknown_rows: Vec<Value> = Vec::new();
    let mut unknown_scores: Vec<f32> = Vec::new();
    for query in &drawn.unknown {
        let hits = store.search(
            &iotadb::memory::access::QueryContext::from_launch_env(),
            query,
            0,
            5,
            &fusion,
        );
        let top = hits.first().map(|h| h.score).unwrap_or(0.0);
        unknown_scores.push(top);
        unknown_rows.push(json!({"kind": "unknown", "query": query, "top_score": top}));
    }

    let n = known_scores.len();
    let baseline_recall = known_hit.iter().filter(|hit| **hit).count() as f64 / n as f64;
    let threshold = threshold_for_precision(&unknown_scores, TARGET_ABSTAIN_PRECISION)
        .expect("the unknown set fixes a threshold");
    let unknown_flags: Vec<f64> = unknown_scores
        .iter()
        .map(|&score| f64::from(u8::from(score < threshold)))
        .collect();
    let abstain_precision = unknown_flags.iter().sum::<f64>() / unknown_flags.len() as f64;
    let answered_known: Vec<f64> = known_scores
        .iter()
        .zip(&known_hit)
        .map(|(&score, &hit)| f64::from(u8::from(score >= threshold && hit)))
        .collect();
    let recall = answered_known.iter().sum::<f64>() / n as f64;

    let calibration = json!({
        "seed": CALIBRATION_SEED,
        "target_abstain_precision": TARGET_ABSTAIN_PRECISION,
        "known_recall_tolerance": KNOWN_RECALL_TOLERANCE,
        "unknown_total": unknown_scores.len(),
        "unknown_abstained": unknown_flags.iter().filter(|f| **f == 1.0).count(),
        "abstain_precision": abstain_precision,
        "abstain_precision_interval95": mean_interval95(&unknown_flags),
        "threshold": threshold,
        "threshold_interval95": quantile_interval95(&unknown_scores, TARGET_ABSTAIN_PRECISION),
        "baseline_recall_at_5": baseline_recall,
        "recall_at_5": recall,
        "recall_interval95": mean_interval95(&answered_known),
        "recall_loss_points": (baseline_recall - recall) * 100.0,
        "thresholds_met": abstain_precision >= TARGET_ABSTAIN_PRECISION
            && baseline_recall - recall <= KNOWN_RECALL_TOLERANCE,
    });

    let fixture = json!({
        "seed": CALIBRATION_SEED,
        "drawn_once": "The benchmark is frozen: the test reads this file and never regenerates it.",
        "generator": "cargo run --example memory_abstain_fixture -- tests/fixtures/memory-abstain-577",
        "corpus": drawn.corpus,
        "known": drawn.known.iter().map(|(query, target)| json!({"query": query, "evidence": [target]})).collect::<Vec<_>>(),
        "unknown": drawn.unknown,
    });

    let mut score_lines = String::new();
    for row in known_rows.iter().chain(&unknown_rows) {
        score_lines.push_str(&row.to_string());
        score_lines.push('\n');
    }
    fs::write(
        out.join("fixture.json"),
        serde_json::to_string_pretty(&fixture).unwrap(),
    )
    .expect("write fixture.json");
    fs::write(out.join("scores.jsonl"), score_lines).expect("write scores.jsonl");
    fs::write(
        out.join("calibration.json"),
        serde_json::to_string_pretty(&calibration).unwrap(),
    )
    .expect("write calibration.json");
    println!("{}", serde_json::to_string_pretty(&calibration).unwrap());
}
