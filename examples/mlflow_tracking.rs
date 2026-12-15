//! Serve the MLflow tracking face on a TCP port over an experiment data directory.
//!
//! This is the endpoint a tracking client (MLflow's own Python client, or
//! `scripts/mlflow-client-roundtrip.py`) talks to; the library's tests drive the router
//! in process, and this example gives it a real listener without adding a bin target.
//!
//! ```sh
//! cargo run --example mlflow_tracking -- /var/lib/iotadb/experiments 5000
//! ```
//!
//! The face runs unauthenticated here (`MlflowAuth::AllowAll`) and binds loopback only: the
//! production face is mounted behind iotadb's edge check (`MlflowAuth::Edge`), and this
//! example exists to exercise the protocol, not to be a deployment.

use std::env;
use std::process::ExitCode;

use iotadb::experiment::mlflow::{mlflow_router, MlflowAuth, MlflowService, MlflowState};
use iotadb::http_stack;

#[tokio::main]
async fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let (Some(dir), Some(port)) = (args.next(), args.next()) else {
        eprintln!("usage: mlflow_tracking <data-dir> <port>");
        return ExitCode::from(2);
    };
    let Ok(port) = port.parse::<u16>() else {
        eprintln!("mlflow_tracking: `{port}` is not a port");
        return ExitCode::from(2);
    };
    let service = match MlflowService::open(std::path::Path::new(&dir)) {
        Ok(service) => service,
        Err(error) => {
            eprintln!("mlflow_tracking: open {dir}: {error}");
            return ExitCode::from(1);
        }
    };
    let router = mlflow_router(MlflowState::new(service, MlflowAuth::AllowAll));
    println!("mlflow tracking on http://127.0.0.1:{port} (data dir {dir})");
    match http_stack::serve(("127.0.0.1", port), router).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mlflow_tracking: {error}");
            ExitCode::from(1)
        }
    }
}
