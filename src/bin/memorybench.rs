//! Held-out memory retrieval benchmark.
//!
//! Usage: `cargo run -p memoryfold --bin memorybench -- --dataset /path/to/longmemeval.json`.
//! The printed support metric is explicitly a retrieval-support proxy; this binary does not run
//! a generative QA model.

use iotadb::memory::{
    evaluate, evaluate_memops, evaluate_pyramid, load_cases, study, FusionModel, Weights,
};
use std::env;
use std::time::Instant;

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let dataset = value_after(&args, "--dataset").unwrap_or_else(|| {
        eprintln!("usage: memorybench --dataset PATH [--k N] [--limit N]");
        std::process::exit(2);
    });
    let k = value_after(&args, "--k")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10);
    let limit = value_after(&args, "--limit").and_then(|value| value.parse::<usize>().ok());
    let sweep = args.iter().any(|arg| arg == "--sweep");
    let pyramid = args.iter().any(|arg| arg == "--pyramid");
    let memops_sweep = args.iter().any(|arg| arg == "--memops-sweep");
    let qa = args.iter().any(|arg| arg == "--qa");
    let stream = args.iter().any(|arg| arg == "--stream");

    if stream {
        use iotadb::memory::{acc_evaluate, for_each_group, EvalAcc, FusionModel};
        let fixed = FusionModel::default();
        let mut acc = EvalAcc::default();
        for_each_group(&dataset, |group, group_cases| {
            if let Some(limit) = limit {
                if group as usize >= limit {
                    return;
                }
            }
            let _ = group;
            acc_evaluate(&mut acc, group_cases, k, &fixed);
        })
        .unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(1);
        });
        let result = acc.finish();
        println!("dataset={dataset}");
        println!("mode=streaming (one group resident)");
        println!("cases={}", result.cases);
        println!("memories={}", result.memories);
        println!("k={k}");
        println!("retrieval_support_at_k={:.6}", result.support_at_k);
        println!("evidence_recall_at_k={:.6}", result.evidence_recall_at_k);
        println!("evidence_cases={}", result.evidence_cases);
        println!("mrr={:.6}", result.mrr);
        println!(
            "query_cpu_us={:.3}",
            result.search_time.as_secs_f64() * 1_000_000.0
        );
        println!("metric_note=proxy retrieval support, not end-to-end QA accuracy");
        return;
    }

    let parse_started = Instant::now();
    let mut cases = load_cases(&dataset).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1);
    });
    if let Some(limit) = limit {
        cases.truncate(limit);
    }
    let parse_time = parse_started.elapsed();
    let diagnostic = study(&cases, k);
    if qa {
        use iotadb::memory::qa::evaluate_qa;
        let fixed = FusionModel::default();
        let result = evaluate_qa(&cases, k, &fixed);
        println!("dataset={dataset}");
        println!("cases={}", result.cases);
        println!("k={k}");
        println!("qa_supported_rate={:.6}", result.supported_rate);
        println!("qa_mean_f1={:.6}", result.mean_f1);
        println!("qa_support_at_k={:.6}", result.support_at_k);
        println!("qa_abstain_rate={:.6}", result.abstain_rate);
        println!(
            "qa_retrieve_extract_cpu_us={:.3}",
            result.search_time.as_secs_f64() * 1_000_000.0
        );
        println!("qa_note=closed-form extractive answerer + string-law judge, zero model calls; floor pipeline, not generative");
        return;
    }
    if memops_sweep {
        use iotadb::memory::{evaluate_memops, MemOpsPolicy};
        let fixed = FusionModel::default();
        let baseline = evaluate(&cases, k, &fixed);
        let arms: [(&str, MemOpsPolicy); 4] = [
            (
                "dedup",
                MemOpsPolicy {
                    allow_supersede: false,
                    ..MemOpsPolicy::default()
                },
            ),
            ("supersede", MemOpsPolicy::default()),
            (
                "supersede-soft",
                MemOpsPolicy {
                    superseded_searchable: true,
                    ..MemOpsPolicy::default()
                },
            ),
            (
                "supersede-loose",
                MemOpsPolicy {
                    lexical_new: 0.1,
                    ..MemOpsPolicy::default()
                },
            ),
        ];
        println!("dataset={dataset}");
        println!("cases={}", baseline.cases);
        println!("k={k}");
        println!(
            "baseline_off_memories={} baseline_off_evidence_recall_at_k={:.6} baseline_off_mrr={:.6} baseline_off_query_cpu_us={:.3} baseline_off_index_cpu_us={:.3}",
            baseline.memories,
            baseline.evidence_recall_at_k,
            baseline.mrr,
            baseline.search_time.as_secs_f64() * 1_000_000.0,
            baseline.index_time.as_secs_f64() * 1_000_000.0
        );
        for (name, policy) in arms {
            let result = evaluate_memops(&cases, k, &fixed, &policy);
            println!(
                "arm={name} memories={} evidence_recall_at_k={:.6} support_at_k={:.6} mrr={:.6} evidence_cases={} query_cpu_us={:.3} write_cpu_us={:.3}",
                result.memories,
                result.evidence_recall_at_k,
                result.support_at_k,
                result.mrr,
                result.evidence_cases,
                result.search_time.as_secs_f64() * 1_000_000.0,
                result.index_time.as_secs_f64() * 1_000_000.0
            );
        }
        println!("metric_note=proxy retrieval support, not end-to-end QA accuracy");
        return;
    }
    if sweep {
        let lexical_weights = Weights::default();
        for &k1 in &[0.6_f32, 1.2, 2.0] {
            for &b in &[0.0_f32, 0.5, 0.75, 1.0] {
                let model = FusionModel::with_bm25(lexical_weights, k1, b);
                let result = evaluate(&cases, k, &model);
                println!(
                    "bm25_k1={k1:.2},b={b:.2},recall={:.6},mrr={:.6},query_us={:.3}",
                    result.evidence_recall_at_k,
                    result.mrr,
                    result.search_time.as_secs_f64() * 1_000_000.0
                );
            }
        }
        return;
    }
    let fixed = FusionModel::default();
    let lexical = FusionModel::with_weights(Weights {
        lexical: 1.0,
        semantic: 0.0,
        entity: 0.0,
        temporal: 0.0,
    });
    if pyramid {
        let survey_candidates = value_after(&args, "--pyramid-candidates")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(50);
        let baseline = evaluate(&cases, k, &lexical);
        let pyramid_result = evaluate_pyramid(&cases, k, survey_candidates, &fixed);
        println!("dataset={dataset}");
        println!("cases={}", pyramid_result.cases);
        println!("memories={}", pyramid_result.memories);
        println!("k={k}");
        println!("pyramid_survey_candidates={survey_candidates}");
        println!(
            "pyramid_evidence_recall_at_k={:.6}",
            pyramid_result.evidence_recall_at_k
        );
        println!("pyramid_support_at_k={:.6}", pyramid_result.support_at_k);
        println!("pyramid_mrr={:.6}", pyramid_result.mrr);
        println!("pyramid_evidence_cases={}", pyramid_result.evidence_cases);
        println!(
            "pyramid_index_cpu_us={:.3}",
            pyramid_result.index_time.as_secs_f64() * 1_000_000.0
        );
        println!(
            "pyramid_query_cpu_us={:.3}",
            pyramid_result.search_time.as_secs_f64() * 1_000_000.0
        );
        println!("baseline=lexical BM25 production arm");
        println!(
            "lexical_baseline_evidence_recall_at_k={:.6}",
            baseline.evidence_recall_at_k
        );
        println!("lexical_baseline_mrr={:.6}", baseline.mrr);
        println!(
            "lexical_baseline_query_cpu_us={:.3}",
            baseline.search_time.as_secs_f64() * 1_000_000.0
        );
        println!("metric_note=proxy retrieval support, not end-to-end QA accuracy");
        return;
    }
    let hybrid = FusionModel::with_weights(Weights::hybrid_control());
    let semantic = FusionModel::with_weights(Weights {
        lexical: 0.0,
        semantic: 1.0,
        entity: 0.0,
        temporal: 0.0,
    });
    let entity = FusionModel::with_weights(Weights {
        lexical: 0.0,
        semantic: 0.0,
        entity: 1.0,
        temporal: 0.0,
    });
    let temporal = FusionModel::with_weights(Weights {
        lexical: 0.0,
        semantic: 0.0,
        entity: 0.0,
        temporal: 1.0,
    });
    let result = evaluate(&cases, k, &fixed);
    let baseline = evaluate(&cases, k, &lexical);
    let hybrid_result = evaluate(&cases, k, &hybrid);
    let semantic_result = evaluate(&cases, k, &semantic);
    let entity_result = evaluate(&cases, k, &entity);
    let temporal_result = evaluate(&cases, k, &temporal);

    println!("dataset={dataset}");
    println!("cases={}", result.cases);
    println!("memories={}", result.memories);
    println!("k={k}");
    println!("retrieval_support_at_k={:.6}", result.support_at_k);
    println!("evidence_recall_at_k={:.6}", result.evidence_recall_at_k);
    println!("evidence_cases={}", result.evidence_cases);
    println!("mrr={:.6}", result.mrr);
    println!(
        "parse_and_index_ms={:.3}",
        parse_time.as_secs_f64() * 1000.0
    );
    println!(
        "case_index_cpu_us={:.3}",
        result.index_time.as_secs_f64() * 1_000_000.0
    );
    println!(
        "query_cpu_us={:.3}",
        result.search_time.as_secs_f64() * 1_000_000.0
    );
    println!("baseline=lexical BM25 production arm");
    println!(
        "weights=lexical:{:.2},semantic:{:.2},entity:{:.2},temporal:{:.2}",
        Weights::default().lexical,
        Weights::default().semantic,
        Weights::default().entity,
        Weights::default().temporal
    );
    println!("lexical_baseline_support_at_k={:.6}", baseline.support_at_k);
    println!("lexical_baseline_mrr={:.6}", baseline.mrr);
    println!(
        "lexical_baseline_query_cpu_us={:.3}",
        baseline.search_time.as_secs_f64() * 1_000_000.0
    );
    println!(
        "hybrid_control_evidence_recall_at_k={:.6}",
        hybrid_result.evidence_recall_at_k
    );
    println!("hybrid_control_mrr={:.6}", hybrid_result.mrr);
    println!(
        "semantic_ablation_evidence_recall_at_k={:.6}",
        semantic_result.evidence_recall_at_k
    );
    println!("semantic_ablation_mrr={:.6}", semantic_result.mrr);
    println!(
        "entity_ablation_evidence_recall_at_k={:.6}",
        entity_result.evidence_recall_at_k
    );
    println!("entity_ablation_mrr={:.6}", entity_result.mrr);
    println!(
        "temporal_ablation_evidence_recall_at_k={:.6}",
        temporal_result.evidence_recall_at_k
    );
    println!("temporal_ablation_mrr={:.6}", temporal_result.mrr);
    println!("study_ground_truth_cases={}", diagnostic.ground_truth_cases);
    println!("study_candidate_recall={:.6}", diagnostic.candidate_recall);
    println!("study_candidate_misses={}", diagnostic.candidate_misses);
    println!(
        "study_lexical_recall_at_k={:.6}",
        diagnostic.lexical_recall_at_k
    );
    println!("study_mean_candidates={:.3}", diagnostic.mean_candidates);
    println!("study_mean_store_size={:.3}", diagnostic.mean_store_size);
    println!(
        "study_mean_memory_tokens={:.3}",
        diagnostic.mean_memory_tokens
    );
    println!("metric_note=proxy retrieval support, not end-to-end QA accuracy");
}

fn value_after(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|window| window[0] == flag)
        .map(|window| window[1].clone())
}
