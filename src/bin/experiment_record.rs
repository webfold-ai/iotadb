//! The experiment record's command line: ingest a source, ask the record what it already holds.
//!
//! ```sh
//! experiment_record ingest --data-dir /var/lib/iotadb/experiments \
//!     --format peregrine-agent --path ~/projects/peregrine-agent/crates/intent/artifacts/m1-demo
//!
//! experiment_record already-ran --data-dir /var/lib/iotadb/experiments \
//!     --suite domains/tiny --target base --model script/recorded
//!
//! experiment_record runs --data-dir /var/lib/iotadb/experiments
//! experiment_record window --data-dir /var/lib/iotadb/experiments --from 1750000000 --to 1800000000
//! ```

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use iotadb::experiment::{
    source_digest::source_digest, ExperimentRecordWriter, Fingerprint, SourceFormat, UNKNOWN,
};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(command) = args.first() else {
        usage();
        return ExitCode::from(2);
    };
    match command.as_str() {
        "ingest" => ingest(&args),
        "already-ran" => already_ran(&args),
        "runs" => runs(&args),
        "window" => window(&args),
        "--help" | "-h" | "help" => {
            usage();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown command: {other}");
            usage();
            ExitCode::from(2)
        }
    }
}

fn usage() {
    let formats = SourceFormat::all()
        .iter()
        .map(|f| f.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("usage: experiment_record <ingest|already-ran|runs|window> [options]");
    eprintln!("  ingest      --data-dir D --format F --path P [--source PATH]...");
    eprintln!("  already-ran --data-dir D --suite S --target T --model M [--config C] [--dataset DS] [--source PATH]...");
    eprintln!("  runs        --data-dir D");
    eprintln!("  window      --data-dir D --from UNIX --to UNIX");
    eprintln!("  formats:    {formats}");
}

/// The value of `--name`, if given.
fn arg_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            return Some(args[i + 1].clone());
        }
        i += 1;
    }
    None
}

fn data_dir(args: &[String]) -> Option<PathBuf> {
    arg_value(args, "--data-dir").map(PathBuf::from)
}

/// Every value of a repeatable `--name` option, in the order given.
fn arg_values(args: &[String], name: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            values.push(args[i + 1].clone());
            i += 1;
        }
        i += 1;
    }
    values
}

fn ingest(args: &[String]) -> ExitCode {
    let (Some(dir), Some(format), Some(path)) = (
        data_dir(args),
        arg_value(args, "--format"),
        arg_value(args, "--path"),
    ) else {
        eprintln!("ingest needs --data-dir, --format and --path");
        return ExitCode::from(2);
    };
    let Some(format) = SourceFormat::parse(&format) else {
        eprintln!("unknown format: {format}");
        eprintln!(
            "formats: {}",
            SourceFormat::all()
                .iter()
                .map(|f| f.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return ExitCode::from(2);
    };
    let mut writer = match ExperimentRecordWriter::open(&dir) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot open the record at {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };
    let sources: Vec<PathBuf> = arg_values(args, "--source")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    match writer.absorb_with_sources(format, std::path::Path::new(&path), &sources) {
        Ok(report) => {
            println!(
                "ingested {} run(s) from {format}: {} record(s), {} duplicate(s)",
                report.runs, report.records, report.duplicates
            );
            for (run_id, fingerprint) in report.run_ids.iter().zip(report.fingerprints.iter()) {
                println!("  run {run_id}  fingerprint {fingerprint}");
            }
            if let Err(e) = writer.seal() {
                eprintln!("seal failed: {e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ingest failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn already_ran(args: &[String]) -> ExitCode {
    let Some(dir) = data_dir(args) else {
        eprintln!("already-ran needs --data-dir");
        return ExitCode::from(2);
    };
    let mut fingerprint = Fingerprint::new(
        arg_value(args, "--suite").unwrap_or_else(|| UNKNOWN.to_string()),
        arg_value(args, "--target").unwrap_or_else(|| UNKNOWN.to_string()),
        arg_value(args, "--model").unwrap_or_else(|| UNKNOWN.to_string()),
        arg_value(args, "--config").unwrap_or_else(|| UNKNOWN.to_string()),
        arg_value(args, "--dataset").unwrap_or_else(|| UNKNOWN.to_string()),
    );
    let sources: Vec<PathBuf> = arg_values(args, "--source")
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if !sources.is_empty() {
        match source_digest(&sources) {
            Ok(digest) => fingerprint = fingerprint.with_source_digest(digest),
            Err(e) => {
                eprintln!("cannot digest the source paths: {e}");
                return ExitCode::from(2);
            }
        }
    }
    let writer = match ExperimentRecordWriter::open(&dir) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot open the record at {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };
    match writer.already_ran(&fingerprint) {
        Ok(prior) => {
            println!(
                "fingerprint {} — {} prior run(s)",
                fingerprint.key(),
                prior.len()
            );
            for run in prior {
                println!(
                    "  {}  rev {}  {}  score {}  {}",
                    run.run_id,
                    run.rev,
                    run.source_format,
                    run.score
                        .map(|s| format!("{s:.6}"))
                        .unwrap_or_else(|| "-".to_string()),
                    run.source_ref
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("query failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn runs(args: &[String]) -> ExitCode {
    let Some(dir) = data_dir(args) else {
        eprintln!("runs needs --data-dir");
        return ExitCode::from(2);
    };
    let writer = match ExperimentRecordWriter::open(&dir) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot open the record at {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };
    match writer.all_runs() {
        Ok(all) => {
            println!("{} run(s)", all.len());
            for run in all {
                println!(
                    "  {}  rev {}  {}  {}  score {}",
                    run.run_id,
                    run.rev,
                    run.source_format,
                    run.started_at
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    run.score
                        .map(|s| format!("{s:.6}"))
                        .unwrap_or_else(|| "-".to_string())
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("query failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn window(args: &[String]) -> ExitCode {
    let (Some(dir), Some(from), Some(to)) = (
        data_dir(args),
        arg_value(args, "--from"),
        arg_value(args, "--to"),
    ) else {
        eprintln!("window needs --data-dir, --from and --to");
        return ExitCode::from(2);
    };
    let (Ok(from), Ok(to)) = (from.parse::<u64>(), to.parse::<u64>()) else {
        eprintln!("--from and --to are unix seconds");
        return ExitCode::from(2);
    };
    let writer = match ExperimentRecordWriter::open(&dir) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot open the record at {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };
    match writer.runs_in_window(from, to) {
        Ok(ids) => {
            println!("{} run(s) in [{from}, {to}]", ids.len());
            for id in ids {
                println!("  {id}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("query failed: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_formats_include_atif_v2() {
        let names: Vec<&str> = SourceFormat::all().iter().map(|f| f.as_str()).collect();
        assert!(names.contains(&"atif-v2"));
    }

    #[test]
    fn ingest_accepts_atif_v2_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("record");
        let src = dir.path().join("run.atif.jsonl");
        std::fs::write(
            &src,
            concat!(
                r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}"#,
                "\n",
                r#"{"type":"trajectory","session_id":"cli-s1","trajectory_id":"cli-t1","trajectory":{"status":"completed","agent":{"name":"runner","model":{"name":"model-cli"}},"final_metrics":{"total_input_tokens":10,"total_output_tokens":5,"total_steps":1}}}"#,
                "\n",
                r#"{"type":"step","session_id":"cli-s1","trajectory_id":"cli-t1","step":{"step_id":1,"source":"agent","stop_reason":"completed"}}"#,
                "\n"
            ),
        )
        .unwrap();

        let args = vec![
            "ingest".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
            "--format".to_string(),
            "atif-v2".to_string(),
            "--path".to_string(),
            src.display().to_string(),
        ];
        assert_eq!(ingest(&args), ExitCode::SUCCESS);
        let first_count = ExperimentRecordWriter::open(&data_dir)
            .unwrap()
            .count_records()
            .unwrap();
        assert!(first_count > 0);
        assert_eq!(ingest(&args), ExitCode::SUCCESS);
        assert_eq!(
            ExperimentRecordWriter::open(&data_dir)
                .unwrap()
                .count_records()
                .unwrap(),
            first_count
        );

        let query_args = vec![
            "already-ran".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
            "--model".to_string(),
            "model-cli".to_string(),
        ];
        assert_eq!(already_ran(&query_args), ExitCode::SUCCESS);
    }
}
