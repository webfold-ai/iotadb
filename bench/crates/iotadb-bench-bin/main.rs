//! src/main.rs — the eval runner. Driven by `scripts/run-evals.sh`
//! which passes the spec path and base URL as argv. Stdin/stdout are
//! the protocol — the script captures stdout to results/evals/<date>/.

use iotadb_bench_eval::{read_spec, run_spec};
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let spec_path = match args.next() {
        Some(p) => p,
        None => { eprintln!("usage: eval-runner <spec.yaml> [base_url]"); return ExitCode::from(2); }
    };
    let spec = match read_spec(std::path::Path::new(&spec_path)) {
        Ok(s) => s,
        Err(e) => { eprintln!("spec error: {e}"); return ExitCode::from(2); }
    };
    let _ = args.next(); // base_url, ignored (read from spec)

    let report = match run_spec(&spec) {
        Ok(r) => r,
        Err(e) => { eprintln!("run error: {e}"); return ExitCode::from(2); }
    };
    println!("spec={}", report.spec_name);
    println!("pass={}", report.n_pass);
    println!("fail={}", report.n_fail);
    for (lbl, why) in &report.failed_steps {
        println!("FAIL {lbl}: {why}");
    }
    if report.n_fail == 0 { ExitCode::from(0) } else { ExitCode::from(1) }
}
