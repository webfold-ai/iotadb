//! Authenticated operational endpoints and process-local telemetry. No lake IO on a scrape.
use iotadb::http_stack::{BoxHandler, Method, Request, Response, Router, StatusCode};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    Arc, Mutex, OnceLock,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const BOUNDS: [f64; 9] = [0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0];
#[derive(Default)]
struct Searches {
    statuses: std::collections::BTreeMap<u16, u64>,
    buckets: [u64; 9],
    count: u64,
    sum: f64,
}
#[derive(Default)]
pub struct Metrics {
    pub draining: AtomicBool,
    manifests: AtomicU64,
    refs: AtomicU64,
    chunks: AtomicU64,
    reloads: AtomicU64,
    last_reload: AtomicU64,
    refused: AtomicU64,
    searches: Mutex<Searches>,
}
pub fn metrics() -> &'static Arc<Metrics> {
    static METRICS: OnceLock<Arc<Metrics>> = OnceLock::new();
    METRICS.get_or_init(|| Arc::new(Metrics::default()))
}
impl Metrics {
    pub fn snapshot(&self, lake: &iotadb::Lorelake, dir: Option<&std::path::Path>) {
        use std::io::BufRead;
        let (manifests, refs, chunks) = lake.storage_counts();
        let lines = dir
            .and_then(|d| std::fs::File::open(d.join("manifests")).ok())
            .map(|f| std::io::BufReader::new(f).lines().count())
            .unwrap_or(manifests);
        self.manifests.store(lines as u64, Relaxed);
        self.refs.store(refs as u64, Relaxed);
        self.chunks.store(chunks as u64, Relaxed);
    }
    pub fn reloaded(&self) {
        self.reloads.fetch_add(1, Relaxed);
        self.last_reload.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            Relaxed,
        );
    }
    fn observe(&self, status: u16, seconds: f64) {
        let mut s = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        *s.statuses.entry(status).or_default() += 1;
        for (i, bound) in BOUNDS.iter().enumerate() {
            if seconds <= *bound {
                s.buckets[i] += 1;
            }
        }
        s.count += 1;
        s.sum += seconds;
    }
    pub fn render(&self, role: &str) -> String {
        use std::fmt::Write;
        let mut out = format!("# TYPE iotadb_build_info gauge\niotadb_build_info{{git_sha=\"{}\",node_role=\"{}\"}} 1\n", env!("IOTADB_BUILD_GIT_SHA"), role);
        for (name, value, kind) in [
            ("draining", u64::from(self.draining.load(Relaxed)), "gauge"),
            ("lake_manifest_lines", self.manifests.load(Relaxed), "gauge"),
            ("lake_refs_count", self.refs.load(Relaxed), "gauge"),
            ("lake_chunks_count", self.chunks.load(Relaxed), "gauge"),
            ("lake_reload_total", self.reloads.load(Relaxed), "counter"),
            (
                "lake_last_reload_timestamp_seconds",
                self.last_reload.load(Relaxed),
                "gauge",
            ),
            ("http_refused_total", self.refused.load(Relaxed), "counter"),
            ("process_resident_memory_bytes", resident_memory(), "gauge"),
        ] {
            let _ = writeln!(out, "# TYPE iotadb_{name} {kind}\niotadb_{name} {value}");
        }
        let s = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        out.push_str("# TYPE iotadb_search_requests_total counter\n");
        if s.statuses.is_empty() {
            out.push_str("iotadb_search_requests_total{status=\"200\"} 0\n");
        }
        for (status, count) in &s.statuses {
            let _ = writeln!(
                out,
                "iotadb_search_requests_total{{status=\"{status}\"}} {count}"
            );
        }
        out.push_str("# TYPE iotadb_search_duration_seconds histogram\n");
        for (i, bound) in BOUNDS.iter().enumerate() {
            let _ = writeln!(
                out,
                "iotadb_search_duration_seconds_bucket{{le=\"{bound}\"}} {}",
                s.buckets[i]
            );
        }
        let _ = writeln!(out, "iotadb_search_duration_seconds_bucket{{le=\"+Inf\"}} {}\niotadb_search_duration_seconds_sum {}\niotadb_search_duration_seconds_count {}", s.count, s.sum, s.count);
        out
    }
}
fn resident_memory() -> u64 {
    // Linux reports resident pages; sysconf is obtained without unsafe FFI. Other platforms return 0.
    static PAGE: OnceLock<u64> = OnceLock::new();
    let page = PAGE.get_or_init(|| {
        std::process::Command::new("getconf")
            .arg("PAGESIZE")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(4096)
    });
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0)
        * page
}
/// Applied outside auth so refusals are counted, never so auth is bypassed.
pub fn layer(m: Arc<Metrics>) -> impl Fn(BoxHandler) -> BoxHandler + Send + Sync + 'static {
    move |inner| {
        let m = m.clone();
        Arc::new(move |req: Request| {
            let inner = inner.clone();
            let m = m.clone();
            Box::pin(async move {
                let path = req.uri().path_and_query().split('?').next().unwrap_or("");
                let search = path == "/lake/search"
                    || (path.starts_with("/lake/") && path.ends_with("/search"));
                let start = Instant::now();
                let response = inner(req).await;
                let status = response.status().as_u16();
                if matches!(status, 401 | 403 | 429 | 503) {
                    m.refused.fetch_add(1, Relaxed);
                }
                if search {
                    m.observe(status, start.elapsed().as_secs_f64());
                }
                response
            })
        })
    }
}
/// Inside the auth gate: a drain cannot turn an unauthenticated 401 into a 503.
pub fn admission(m: Arc<Metrics>) -> impl Fn(BoxHandler) -> BoxHandler + Send + Sync + 'static {
    move |inner| {
        let m = m.clone();
        Arc::new(move |req: Request| {
            let path = req.uri().path_and_query().split('?').next().unwrap_or("");
            if m.draining.load(Relaxed) && !matches!(path, "/metrics" | "/readyz" | "/version") {
                Box::pin(async {
                    Response::new(StatusCode::SERVICE_UNAVAILABLE, b"draining\n".to_vec())
                })
            } else {
                inner(req)
            }
        })
    }
}
pub fn router(m: Arc<Metrics>, role: &'static str) -> Router {
    let (version, ready) = (m.clone(), m.clone());
    Router::new().route(Method::GET, "/metrics", move |_| { let m = m.clone(); async move {
        Response::new(StatusCode::OK, m.render(role).into_bytes()).with_header("content-type", "text/plain; version=0.0.4; charset=utf-8")
    }}).route(Method::GET, "/version", move |_| { let m = version.clone(); async move {
        Response::new(StatusCode::OK, serde_json::to_vec(&serde_json::json!({
            "git_sha": env!("IOTADB_BUILD_GIT_SHA"), "build_timestamp": env!("IOTADB_BUILD_TIMESTAMP"),
            "node_role": role, "draining": m.draining.load(Relaxed)
        })).unwrap()).with_header("content-type", "application/json")
    }}).route(Method::GET, "/readyz", move |_| { let m = ready.clone(); async move {
        if m.draining.load(Relaxed) { Response::new(StatusCode::SERVICE_UNAVAILABLE, b"draining\n".to_vec()) }
        else { Response::new(StatusCode::OK, b"ready\n".to_vec()) }
    }})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn endpoints_and_histogram() {
        let m = Arc::new(Metrics::default());
        m.observe(200, 0.004);
        m.observe(400, 0.2);
        let text = m.render("query");
        assert!(text.contains("iotadb_search_duration_seconds_bucket{le=\"0.005\"} 1"));
        assert!(text.contains("iotadb_search_duration_seconds_bucket{le=\"+Inf\"} 2"));
        let r = router(m.clone(), "query")
            .route(Method::POST, "/lake/reload", |_| async {
                Response::new(StatusCode::OK, Vec::new())
            })
            .layer(admission(m.clone()));
        assert_eq!(
            r.handle(Request::new(Method::GET, "/readyz".parse().unwrap()))
                .await
                .status(),
            StatusCode::OK
        );
        m.draining.store(true, Relaxed);
        assert_eq!(
            r.handle(Request::new(Method::GET, "/readyz".parse().unwrap()))
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            r.handle(Request::new(Method::POST, "/lake/reload".parse().unwrap()))
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let v = r
            .handle(Request::new(Method::GET, "/version".parse().unwrap()))
            .await;
        let v: serde_json::Value = serde_json::from_slice(&v.body).unwrap();
        assert_eq!(v["draining"], true);
        assert_eq!(v["node_role"], "query");
    }
}
