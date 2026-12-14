//! Event log benchmark. `#[ignore]`d: run with
//! `cargo test -p iotadb-server --test event_log_bench -- --ignored --nocapture --test-threads=1`.
//!
//! Three columns, one machine, one data directory on the same disk, all with fsync before the reply (`EveryRecord`):
//!
//! - quality: the workload's own correctness check (counts, gap-free revs, replay returns what was written);
//! - speed: appends/s, replay (server start to first answer) and read events/s;
//! - baseline: the SAME payloads through (a) the event log in this process (the floor: no HTTP, fsync per request) and
//!   (b) the existing RESP face `RPUSH` of the same bytes onto one list, which is what a caller would
//!   otherwise do today. RESP durable lists write the WHOLE list on every push (see resp_durable.rs: the record is the
//!   key's resulting state), so it is O(n) per push and the table shows how it scales, not just one point.
//!
//! The numbers are for the machine they ran on while other agents were building (load is printed before and after);
//! they are a relative comparison, not a capacity claim.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::event_log::{EventLog, NewEvent};
use iotadb::http_stack::{Client, StatusCode};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("events-bench-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

struct Server {
    child: Child,
    base: String,
    resp: u16,
}

impl Server {
    async fn start(dir: &Path) -> (Server, Duration) {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let t0 = Instant::now();
        let mut child = Command::new(env!("CARGO_BIN_EXE_iotadb-server"))
            .env(
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            )
            .args([http.to_string(), resp.to_string(), pg.to_string()])
            .env("IOTADB_DATA_DIR", dir)
            .env_remove("IOTADB_EPHEMERAL")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let base = format!("http://127.0.0.1:{http}");
        let client = Client::new();
        loop {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("server exited: {s}");
            }
            if let Ok(r) = client.get(format!("{base}/")).send().await {
                if r.status() == StatusCode::OK {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        (Server { child, base, resp }, t0.elapsed())
    }
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// A test that panics before `kill` must not leave a server running (a leaked one held the cargo lane lock open).
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ev_line(i: usize, payload: &str) -> String {
    format!(
        "{{\"stream\":\"s{}\",\"id\":\"e{i}\",\"data\":\"{payload}\"}}\n",
        i % 8
    )
}

fn payload() -> String {
    // ~240 bytes: the size of a small agent transcript event
    "x".repeat(240)
}

fn rate(n: usize, d: Duration) -> f64 {
    n as f64 / d.as_secs_f64()
}

async fn http_appends(base: &str, n: usize, batch: usize) -> Duration {
    let client = Client::new();
    let p = payload();
    let t0 = Instant::now();
    let mut i = 0;
    while i < n {
        let body: String = (i..(i + batch).min(n)).map(|k| ev_line(k, &p)).collect();
        let r = client
            .post(format!("{base}/bench/events/append"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.text().await.unwrap();
        i += batch;
    }
    t0.elapsed()
}

fn resp_cmd(s: &mut TcpStream, r: &mut BufReader<TcpStream>, parts: &[&[u8]]) -> String {
    let mut out = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        out.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
    s.write_all(&out).unwrap();
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(
        line.starts_with(':') || line.starts_with('+'),
        "unexpected RESP reply {line:?}"
    );
    line
}

fn resp_rpush(resp_port: u16, n: usize) -> Duration {
    let mut s = TcpStream::connect(("127.0.0.1", resp_port)).unwrap();
    s.set_nodelay(true).unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let p = payload();
    let t0 = Instant::now();
    for i in 0..n {
        let v = format!(
            "{{\"stream\":\"s{}\",\"id\":\"e{i}\",\"data\":\"{p}\"}}",
            i % 8
        );
        resp_cmd(&mut s, &mut r, &[b"RPUSH", b"bench-list", v.as_bytes()]);
    }
    t0.elapsed()
}

fn inproc_event_log(dir: &Path, n: usize, batch: usize) -> Duration {
    let mut l = EventLog::open(&dir.join("inproc.log")).unwrap();
    let p = payload();
    let t0 = Instant::now();
    let mut i = 0;
    while i < n {
        let evs: Vec<NewEvent> = (i..(i + batch).min(n))
            .map(|k| NewEvent {
                stream: format!("s{}", k % 8),
                id: format!("e{k}"),
                data: p.clone().into_bytes(),
            })
            .collect();
        l.append(evs).unwrap();
        i += batch;
    }
    t0.elapsed()
}

#[tokio::test]
#[ignore]
async fn bench() {
    let dir = scratch("run");
    println!("\nevent log benchmark; load before: {}", load());
    println!("payload ~240 bytes/event; every append fsyncs before it is acknowledged\n");
    println!(
        "{:<46} {:>9} {:>12} {:>12}",
        "workload", "events", "seconds", "events/s"
    );

    // Floor: the event log in this process (the iotadb-log journal plus the rev/idempotency index), no HTTP.
    let d = inproc_event_log(&dir, 2000, 1);
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "FLOOR EventLog in-process, batch 1",
        2000,
        d.as_secs_f64(),
        rate(2000, d)
    );
    let d = inproc_event_log(&dir, 20_000, 100);
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "EventLog in-process, batch 100",
        20_000,
        d.as_secs_f64(),
        rate(20_000, d)
    );

    let (server, _) = Server::start(&dir).await;
    // Same single-client sequential workload against the existing RESP list face, at two sizes to show its O(n) push.
    for n in [500usize, 2000] {
        let rd = scratch(&format!("resp{n}"));
        let (rs, _) = Server::start(&rd).await;
        let d = resp_rpush(rs.resp, n);
        println!(
            "{:<46} {:>9} {:>12.3} {:>12.0}",
            format!("BASELINE RESP RPUSH one list, via server (n={n})"),
            n,
            d.as_secs_f64(),
            rate(n, d)
        );
        rs.kill();
    }
    let d = http_appends(&server.base, 2000, 1).await;
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "event log via HTTP, 1 event/request",
        2000,
        d.as_secs_f64(),
        rate(2000, d)
    );
    let d = http_appends(&server.base, 20_000, 100).await;
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "event log via HTTP, 100 events/request",
        20_000,
        d.as_secs_f64(),
        rate(20_000, d)
    );
    server.kill();

    // Replay and read at 100k events: write once in 1000-event batches, then crash and restart.
    let rd = scratch("replay");
    let (s1, _) = Server::start(&rd).await;
    let n = 100_000usize;
    let client = Client::new();
    let p = payload();
    let t0 = Instant::now();
    let mut i = 0;
    while i < n {
        let body: String = (i..(i + 1000).min(n)).map(|k| ev_line(k, &p)).collect();
        let r = client
            .post(format!("{}/bench/events/append", s1.base))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.text().await.unwrap();
        i += 1000;
    }
    let d = t0.elapsed();
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "event log via HTTP, 1000 events/request",
        n,
        d.as_secs_f64(),
        rate(n, d)
    );
    let size = std::fs::metadata(rd.join("events").join("bench.log"))
        .unwrap()
        .len();
    s1.kill();
    let (s2, boot) = Server::start(&rd).await;
    println!(
        "{:<46} {:>9} {:>12.3} {:>12}",
        "REPLAY: restart after kill -9, time to ready",
        n,
        boot.as_secs_f64(),
        format!("{:.0}/s", rate(n, boot))
    );
    let t0 = Instant::now();
    let mut since = 0u64;
    let mut got = 0usize;
    loop {
        let r = client
            .get(format!(
                "{}/bench/events?since={since}&limit=10000",
                s2.base
            ))
            .send()
            .await
            .unwrap();
        let text = r.text().await.unwrap();
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            break;
        }
        for (k, l) in lines.iter().enumerate() {
            let rev: u64 = l[l.find("\"rev\":").unwrap() + 6..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap();
            assert_eq!(rev, since + k as u64 + 1, "gap in the read-back");
        }
        got += lines.len();
        since += lines.len() as u64;
    }
    let d = t0.elapsed();
    assert_eq!(got, n, "every event is read back after the restart");
    println!(
        "{:<46} {:>9} {:>12.3} {:>12.0}",
        "READ ALL after restart (10000/page, gap-checked)",
        got,
        d.as_secs_f64(),
        rate(got, d)
    );
    println!(
        "\nlog file {:.1} MiB for {n} events ({:.0} bytes/event); load after: {}",
        size as f64 / 1_048_576.0,
        size as f64 / n as f64,
        load()
    );
    s2.kill();
}
