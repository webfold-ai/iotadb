//! The event log face through the REAL server process: what a client can rely on across a crash, a wipe, concurrent
//! writers and two writer processes. Every durable assertion has a control that shows it can fail.
//!
//! - SIGKILL while six writers are mid-append: after the restart the revs are 1..=H with no hole and no repeat, every
//!   acknowledged event is there under the rev it was acknowledged with, and the next append is rev H+1.
//! - Wipe control: the same server on an emptied data directory is at rev 0 (the log is not conjured from nowhere).
//! - Two writer PROCESSES hammer one server, some events with ids both of them send: exactly one wins each shared id,
//!   the other is told `duplicate` with the same rev, and the log ends gap-free with every event once.
//! - Idempotent append, `since` catch-up returns exactly the missing suffix, a long poll answers when an event arrives.
//! - A damaged log stops the server instead of starting empty.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        .join(format!("events-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    async fn start(data_dir: Option<&Path>) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        );
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match data_dir {
            Some(d) => cmd.env("IOTADB_DATA_DIR", d).env_remove("IOTADB_EPHEMERAL"),
            None => cmd
                .env("IOTADB_EPHEMERAL", "1")
                .env_remove("IOTADB_DATA_DIR"),
        };
        let mut child = cmd.spawn().expect("spawn iotadb-server");
        let base = format!("http://127.0.0.1:{http}");
        let client = Client::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("iotadb-server exited early: {status}");
            }
            if let Ok(r) = client.get(format!("{base}/")).send().await {
                if r.status() == StatusCode::OK {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "iotadb-server did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Server { child, base }
    }

    /// SIGKILL: no clean shutdown, no flush hook, exactly a crash.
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

fn line(stream: &str, id: &str, data: &str) -> String {
    format!("{{\"stream\":\"{stream}\",\"id\":\"{id}\",\"data\":\"{data}\"}}\n")
}

fn num(line: &str, key: &str) -> u64 {
    let pat = format!("\"{key}\":");
    let at = line
        .find(&pat)
        .unwrap_or_else(|| panic!("no {key} in {line}"))
        + pat.len();
    line[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

fn text_field(line: &str, key: &str) -> String {
    let pat = format!("\"{key}\":\"");
    let at = line
        .find(&pat)
        .unwrap_or_else(|| panic!("no {key} in {line}"))
        + pat.len();
    line[at..].split('"').next().unwrap().to_string()
}

/// `(rev, duplicate)` per input line of an append answer.
fn appended(answer: &str) -> Vec<(u64, bool)> {
    answer
        .lines()
        .map(|l| (num(l, "rev"), l.contains("\"duplicate\":true")))
        .collect()
}

async fn append(client: &Client, base: &str, table: &str, body: String) -> (StatusCode, String) {
    let r = client
        .post(format!("{base}/{table}/events/append"))
        .body(body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    (status, r.text().await.unwrap())
}

/// Every event in the table, paginated, as `(rev, stream, id, data)`.
async fn read_all(client: &Client, base: &str, table: &str) -> Vec<(u64, String, String, String)> {
    let mut out = Vec::new();
    let mut since = 0u64;
    loop {
        let r = client
            .get(format!("{base}/{table}/events?since={since}&limit=500"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let text = r.text().await.unwrap();
        let rows: Vec<_> = text
            .lines()
            .map(|l| {
                (
                    num(l, "rev"),
                    text_field(l, "stream"),
                    text_field(l, "id"),
                    text_field(l, "data"),
                )
            })
            .collect();
        let n = rows.len();
        if let Some(last) = rows.last() {
            since = last.0;
        }
        out.extend(rows);
        if n < 500 {
            return out;
        }
    }
}

fn assert_gap_free(events: &[(u64, String, String, String)]) {
    for (i, e) in events.iter().enumerate() {
        assert_eq!(
            e.0,
            i as u64 + 1,
            "revs must be exactly 1..=H: position {i} holds rev {}",
            e.0
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for e in events {
        assert!(
            seen.insert((e.1.clone(), e.2.clone())),
            "event {:?}/{:?} appears twice",
            e.1,
            e.2
        );
    }
}

#[tokio::test]
async fn sigkill_during_concurrent_appends_leaves_a_gap_free_prefix_holding_every_acknowledged_event(
) {
    let dir = scratch("kill9");
    let a = Server::start(Some(&dir)).await;
    let acked: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut tasks = Vec::new();
    for w in 0..6 {
        let (base, acked, stop) = (a.base.clone(), acked.clone(), stop.clone());
        tasks.push(tokio::spawn(async move {
            let client = Client::new();
            let mut i = 0u64;
            while !stop.load(Ordering::SeqCst) {
                let id = format!("w{w}-{i}");
                let r = client
                    .post(format!("{base}/ten/events/append"))
                    .body(line(&format!("s{}", w % 3), &id, "payload"))
                    .send()
                    .await;
                let Ok(r) = r else { break };
                if r.status() != StatusCode::OK {
                    break;
                }
                let Ok(text) = r.text().await else { break };
                let got = appended(&text);
                if got.len() != 1 {
                    break;
                }
                acked.lock().unwrap().push((id, got[0].0));
                i += 1;
            }
        }));
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    a.kill(); // the crash, with requests in flight
    stop.store(true, Ordering::SeqCst);
    for t in tasks {
        let _ = t.await;
    }
    let acked = acked.lock().unwrap().clone();
    assert!(
        acked.len() >= 100,
        "the crash must interrupt real concurrent load; only {} events were acknowledged",
        acked.len()
    );

    let b = Server::start(Some(&dir)).await;
    let client = Client::new();
    let events = read_all(&client, &b.base, "ten").await;
    assert_gap_free(&events);
    let by_id: BTreeMap<&str, u64> = events.iter().map(|e| (e.2.as_str(), e.0)).collect();
    for (id, rev) in &acked {
        assert_eq!(
            by_id.get(id.as_str()),
            Some(rev),
            "acknowledged event {id} must survive under the rev it was acknowledged with"
        );
    }
    let h = events.len() as u64;
    assert!(h >= acked.len() as u64 && h <= acked.len() as u64 + 6, "H={h}, acknowledged={}: at most one in-flight, unacknowledged event per writer may also have landed", acked.len());
    // the log continues exactly where the surviving prefix ends
    let (status, answer) = append(&client, &b.base, "ten", line("s0", "after-crash", "x")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(appended(&answer), vec![(h + 1, false)]);
    b.kill();
    let _ = std::fs::remove_dir_all(dir);
}

/// The control for the test above and for every durable claim here: wipe the directory and the log is gone.
#[tokio::test]
async fn control_a_wiped_data_directory_is_a_log_at_rev_zero() {
    let dir = scratch("wipe");
    let client = Client::new();
    let a = Server::start(Some(&dir)).await;
    let (_, answer) = append(
        &client,
        &a.base,
        "ten",
        line("s", "e1", "x") + &line("s", "e2", "y"),
    )
    .await;
    assert_eq!(appended(&answer), vec![(1, false), (2, false)]);
    a.kill();
    std::fs::remove_dir_all(&dir).unwrap();
    let b = Server::start(Some(&dir)).await;
    let head = client
        .get(format!("{}/ten/events/head", b.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(num(&head, "head"), 0, "{head}");
    assert!(read_all(&client, &b.base, "ten").await.is_empty());
    let (_, answer) = append(&client, &b.base, "ten", line("s", "e1", "x")).await;
    assert_eq!(
        appended(&answer),
        vec![(1, false)],
        "the old event id is new again after a wipe"
    );
    b.kill();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_ram_only_server_offers_no_event_log_at_all() {
    let a = Server::start(None).await;
    let client = Client::new();
    let (status, body) = append(&client, &a.base, "ten", line("s", "e1", "x")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let r = client
        .get(format!("{}/ten/events", a.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    a.kill();
}

#[tokio::test]
async fn appends_are_idempotent_by_event_id_and_since_returns_exactly_the_missing_suffix_across_a_restart(
) {
    let dir = scratch("idem");
    let client = Client::new();
    let a = Server::start(Some(&dir)).await;
    let (status, answer) = append(
        &client,
        &a.base,
        "ten",
        line("s", "e1", "one \\u00e9 \\\"quoted\\\"") + &line("s", "e2", "two"),
    )
    .await;
    assert_eq!(
        (status, appended(&answer)),
        (StatusCode::OK, vec![(1, false), (2, false)])
    );
    // a retry of e1 (with different data) is the same event: same rev, nothing written
    let (_, answer) = append(
        &client,
        &a.base,
        "ten",
        line("s", "e1", "DIFFERENT") + &line("s", "e3", "three") + &line("s", "e3", "three"),
    )
    .await;
    assert_eq!(appended(&answer), vec![(1, true), (3, false), (3, true)]);
    let head = client
        .get(format!("{}/ten/events/head", a.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(num(&head, "head"), 3);
    // bad input is refused whole
    let (status, _) = append(
        &client,
        &a.base,
        "ten",
        line("s", "ok", "x") + "{\"stream\":\"s\"}\n",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = append(&client, &a.base, "Bad_Table", line("s", "ok", "x")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let head = client
        .get(format!("{}/ten/events/head", a.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(num(&head, "head"), 3, "a refused request writes nothing");
    a.kill();

    let b = Server::start(Some(&dir)).await;
    let all = read_all(&client, &b.base, "ten").await;
    assert_eq!(
        all.iter().map(|e| (e.0, e.2.as_str())).collect::<Vec<_>>(),
        vec![(1, "e1"), (2, "e2"), (3, "e3")]
    );
    // the request carried JSON escapes (é and \"); they are stored decoded and re-escaped on the way out
    let raw = client
        .get(format!("{}/ten/events?since=0&limit=1", b.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        raw.contains("\"data\":\"one é \\\"quoted\\\"\""),
        "escaped data round-trips through a restart: {raw}"
    );
    for since in 0..=4u64 {
        let r = client
            .get(format!("{}/ten/events?since={since}", b.base))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let revs: Vec<u64> = r.lines().map(|l| num(l, "rev")).collect();
        let want: Vec<u64> = (since + 1..=3).collect();
        assert_eq!(revs, want, "since={since}");
    }
    let (_, answer) = append(
        &client,
        &b.base,
        "ten",
        line("s", "e2", "again") + &line("s", "e4", "four"),
    )
    .await;
    assert_eq!(
        appended(&answer),
        vec![(2, true), (4, false)],
        "idempotency survives the restart"
    );
    // a long poll: nothing past rev 4 yet, an event arrives 200 ms in
    let base = b.base.clone();
    let poller = tokio::spawn(async move {
        let started = Instant::now();
        let r = Client::new()
            .get(format!("{base}/ten/events?since=4&wait_ms=5000"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        (r, started.elapsed())
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    append(&client, &b.base, "ten", line("s", "e5", "five")).await;
    let (got, waited) = poller.await.unwrap();
    assert_eq!(
        got.lines().map(|l| num(l, "rev")).collect::<Vec<_>>(),
        vec![5]
    );
    assert!(
        waited >= Duration::from_millis(150) && waited < Duration::from_secs(3),
        "the long poll answered when the event arrived, after {waited:?}"
    );
    // and with nothing arriving it ends at the deadline with an empty answer, not an error
    let started = Instant::now();
    let r = client
        .get(format!("{}/ten/events?since=5&wait_ms=300", b.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.text().await.unwrap(), "");
    assert!(started.elapsed() >= Duration::from_millis(250));
    b.kill();
    let _ = std::fs::remove_dir_all(dir);
}

/// The child half of the two-process test: when launched by the parent with the environment set it appends its own
/// unique events and then ids the other child also sends, printing every answer. Run on its own it does nothing.
#[tokio::test]
async fn hammer_child() {
    let (Ok(base), Ok(who)) = (
        std::env::var("EVENT_HAMMER_BASE"),
        std::env::var("EVENT_HAMMER_WHO"),
    ) else {
        return;
    };
    let client = Client::new();
    let mut ids: Vec<String> = Vec::new();
    for i in 0..150 {
        ids.push(format!("u-{who}-{i}"));
        if i % 3 == 0 {
            ids.push(format!("shared-{}", i / 3)); // both children send shared-0..shared-49
        }
    }
    for chunk in ids.chunks(3) {
        let body: String = chunk.iter().map(|id| line("s", id, "x")).collect();
        let (status, answer) = append(&client, &base, "ten", body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        for (id, (rev, dup)) in chunk.iter().zip(appended(&answer)) {
            println!("ACK {id} {rev} {dup}");
        }
    }
}

#[tokio::test]
async fn two_writer_processes_never_duplicate_or_skip_a_rev() {
    let dir = scratch("two");
    let a = Server::start(Some(&dir)).await;
    let exe = std::env::current_exe().unwrap();
    let spawn = |who: &str| {
        Command::new(&exe)
            .args(["hammer_child", "--exact", "--nocapture", "--test-threads=1"])
            .env("EVENT_HAMMER_BASE", &a.base)
            .env("EVENT_HAMMER_WHO", who)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap()
    };
    let (p1, p2) = (spawn("a"), spawn("b"));
    let (o1, o2) = (
        p1.wait_with_output().unwrap(),
        p2.wait_with_output().unwrap(),
    );
    assert!(
        o1.status.success() && o2.status.success(),
        "a writer process failed"
    );
    let parse = |o: &std::process::Output| -> Vec<(String, u64, bool)> {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.find("ACK ").map(|at| &l[at + 4..]))
            .map(|l| {
                let p: Vec<&str> = l.split(' ').collect();
                (p[0].to_string(), p[1].parse().unwrap(), p[2] == "true")
            })
            .collect()
    };
    let (acks1, acks2) = (parse(&o1), parse(&o2));
    assert_eq!(
        acks1.len(),
        200,
        "child a acknowledged every one of its events"
    );
    assert_eq!(acks2.len(), 200);
    // each process saw its own unique events as new, in increasing rev order
    for acks in [&acks1, &acks2] {
        let own: Vec<u64> = acks
            .iter()
            .filter(|a| a.0.starts_with("u-"))
            .map(|a| {
                assert!(!a.2, "a unique event was reported as a duplicate: {a:?}");
                a.1
            })
            .collect();
        assert!(
            own.windows(2).all(|w| w[0] < w[1]),
            "one writer's revs must increase"
        );
    }
    // every shared id: exactly one winner, the other told `duplicate` with the SAME rev
    for i in 0..50 {
        let id = format!("shared-{i}");
        let x = acks1
            .iter()
            .find(|a| a.0 == id)
            .unwrap_or_else(|| panic!("{id} missing from a"));
        let y = acks2
            .iter()
            .find(|a| a.0 == id)
            .unwrap_or_else(|| panic!("{id} missing from b"));
        assert_eq!(x.1, y.1, "both writers must be told the same rev for {id}");
        assert!(x.2 != y.2, "exactly one writer creates {id}: {x:?} {y:?}");
    }
    let client = Client::new();
    let events = read_all(&client, &a.base, "ten").await;
    assert_eq!(
        events.len(),
        150 + 150 + 50,
        "150 unique each, plus the 50 shared ids once"
    );
    assert_gap_free(&events);
    a.kill();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_damaged_event_log_stops_the_server_instead_of_starting_empty() {
    let dir = scratch("damaged");
    let client = Client::new();
    {
        let a = Server::start(Some(&dir)).await;
        for i in 0..5 {
            let (status, _) = append(
                &client,
                &a.base,
                "ten",
                line("s", &format!("e{i}"), "some payload to damage"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        a.kill();
    }
    let path = dir.join("events").join("ten.log");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[30] ^= 0xFF; // inside the first record: a mid-file CRC failure, not a torn write
    std::fs::write(&path, &bytes).unwrap();
    let before = std::fs::read(&path).unwrap();

    let (http, resp, pg) = (free_port(), free_port(), free_port());
    let mut child = Command::new(env!("CARGO_BIN_EXE_iotadb-server"))
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .env("IOTADB_DATA_DIR", &dir)
        .env_remove("IOTADB_EPHEMERAL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        assert!(
            Instant::now() < deadline,
            "the server must refuse to start on a damaged event log, not keep running"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(code, Some(2), "refused with the startup-error exit code");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "refusing must not truncate the log"
    );
    let _ = std::fs::remove_dir_all(dir);
}
