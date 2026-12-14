//! Accept-loop resilience — one listener's `accept()` error must never end the process, and the
//! line it writes must never flood the log.
//!
//! Two defects, one module:
//!
//! 1. **A failing `accept()` used to end the whole server.** An accept error (EMFILE when the
//!    process is out of file descriptors, ENFILE, ECONNABORTED) belongs to the listener, not to the
//!    process. Every accept loop here logs it, backs off, and keeps the listener registered, so the
//!    other faces keep serving while this one refuses new connections until descriptors free up.
//! 2. **The log line used to be written ~10 times a second.** While descriptors stay exhausted an
//!    unthrottled loop fills a log volume during exactly the incident being diagnosed. [`AcceptGuard`]
//!    writes the first failure at once, then at most one line per [`LOG_INTERVAL`] carrying the
//!    count of failures suppressed since the last line, and one line when the state clears — which
//!    carries the suppressed count.
//!
//! The back-off starts at [`BACKOFF_MIN`] and doubles to [`BACKOFF_MAX`] while failing; the first
//! successful accept resets it. The rate-limit clock does **not** reset on success: a listener that
//! flaps between failure and success is one incident, and its recovery line is charged to the same
//! interval, so flapping cannot flood the log either.
//!
//! What it does not do: classify the error. A permanent `EBADF` or `EINVAL` on a listener is
//! retried forever at the [`BACKOFF_MAX`] ceiling, writing one line per [`LOG_INTERVAL`] that names
//! the error: visible, never a flood, never escalated. Escalation is the caller's policy; this
//! module owns the log rate and the back-off, not a metric system.
//!
//! [`Acceptor`] is the seam: an accept loop is written against the trait, so a test can hand it a
//! listener that yields injected errors ([`FaultyAcceptor`]) and prove the loop survives them.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};

/// At most one accept-failure line per listener per this interval (plus the first, and the one
/// written when the state clears).
pub const LOG_INTERVAL: Duration = Duration::from_secs(10);
/// The first back-off after a failed accept; it doubles while the listener keeps failing.
pub const BACKOFF_MIN: Duration = Duration::from_millis(100);
/// The back-off ceiling.
pub const BACKOFF_MAX: Duration = Duration::from_secs(1);

/// The seam around `accept()`: what a listener does between "bound" and "one connection in hand".
///
/// Implemented for [`TcpListener`]; [`FaultyAcceptor`] is the test seam that injects errors.
pub trait Acceptor {
    /// Accept one connection. An error here is the listener's trouble, never the process's.
    fn accept(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + Send;
}

impl Acceptor for TcpListener {
    fn accept(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + Send {
        TcpListener::accept(self)
    }
}

/// One listener's accept-error state: the rate-limited log and the back-off.
///
/// Feed it every accept outcome; it decides what is written and how long to wait. It never touches
/// the clock itself — the caller passes `now` — so the rate limit is unit-testable with an injected
/// clock.
pub struct AcceptGuard {
    label: &'static str,
    interval: Duration,
    backoff: Duration,
    failing: bool,
    last_line: Option<Instant>,
    suppressed: u64,
}

impl AcceptGuard {
    /// A guard for one listener (`label` names the face in every line it writes).
    pub fn new(label: &'static str) -> Self {
        Self::with_interval(label, LOG_INTERVAL)
    }

    /// A guard with a non-default log interval (the unit tests use a short one; production uses
    /// [`LOG_INTERVAL`]).
    pub fn with_interval(label: &'static str, interval: Duration) -> Self {
        AcceptGuard {
            label,
            interval,
            backoff: BACKOFF_MIN,
            failing: false,
            last_line: None,
            suppressed: 0,
        }
    }

    /// Record a failed accept. Writes at most one line through `sink` per [`LOG_INTERVAL`], counts
    /// what it did not write, and returns how long the loop should back off before trying again.
    pub fn on_error(
        &mut self,
        now: Instant,
        err: &io::Error,
        sink: &mut dyn FnMut(&str),
    ) -> Duration {
        let write = match self.last_line {
            None => true,
            Some(at) => now.duration_since(at) >= self.interval,
        };
        if write {
            let line = if self.suppressed == 0 {
                format!("iotadb-server: {} accept failed: {err}", self.label)
            } else {
                format!(
                    "iotadb-server: {} accept still failing: {} more failure(s) suppressed since the last line; last error: {err}",
                    self.label, self.suppressed
                )
            };
            sink(&line);
            self.last_line = Some(now);
            self.suppressed = 0;
        } else {
            self.suppressed += 1;
        }
        self.failing = true;
        let wait = self.backoff;
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        wait
    }

    /// Record a successful accept: the back-off resets and the failure episode ends. If the
    /// listener had been failing, a line says so carrying the count of failures suppressed since
    /// the last line -- but the line is charged to the same interval as a failure line, so a
    /// listener flapping every 100 ms writes at most one line per interval, not one per recovery.
    /// The suppressed count is reset either way, so a later, unrelated failure never reads
    /// "still failing: N" for failures from before the recovery.
    pub fn on_success(&mut self, now: Instant, sink: &mut dyn FnMut(&str)) {
        self.backoff = BACKOFF_MIN;
        if !self.failing {
            return;
        }
        self.failing = false;
        let suppressed = std::mem::take(&mut self.suppressed);
        let due = match self.last_line {
            None => true,
            Some(at) => now.duration_since(at) >= self.interval,
        };
        if due {
            let line = format!(
                "iotadb-server: {} accept recovered after {suppressed} suppressed failure(s)",
                self.label
            );
            sink(&line);
            self.last_line = Some(now);
        }
    }

    /// The back-off the next failure would return.
    pub fn backoff(&self) -> Duration {
        self.backoff
    }
}

/// The sink every face uses: one line per event on stderr.
pub fn stderr_sink() -> impl FnMut(&str) {
    |line: &str| eprintln!("{line}")
}

/// Wait out an accept back-off, but wake at once when the server is asked to stop.
///
/// Returns `true` when the stop watch changed (the caller breaks its loop) and `false` when the
/// back-off elapsed normally. Selecting on the stop keeps a shutdown prompt even at the
/// [`BACKOFF_MAX`] ceiling, instead of delaying it by up to a second per listener.
pub async fn backoff_or_stop(
    wait: Duration,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = tokio::time::sleep(wait) => false,
    }
}

/// The error an injected accept failure carries: EMFILE on unix, a plain error elsewhere.
#[cfg(test)]
fn injected_error() -> io::Error {
    #[cfg(unix)]
    {
        io::Error::from_raw_os_error(24) // EMFILE: too many open files
    }
    #[cfg(not(unix))]
    {
        io::Error::other("injected accept failure")
    }
}

/// A test seam around a real listener: while the shared budget is positive, every `accept()` fails
/// with an injected error instead of accepting; at zero it delegates to the real listener.
///
/// The budget is shared (`budget_handle`) so a test can arm the failures, assert the loop survives
/// them, and then let the listener serve again — the listener is never re-bound. It is
/// `cfg(test)`: this crate's own unit tests are the only callers, and it is not part of the
/// public API.
#[cfg(test)]
pub(crate) struct FaultyAcceptor {
    inner: TcpListener,
    budget: Arc<AtomicUsize>,
}

#[cfg(test)]
impl FaultyAcceptor {
    /// Wrap a bound listener.
    pub fn new(inner: TcpListener) -> Self {
        FaultyAcceptor {
            inner,
            budget: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The shared counter of accept errors still to inject. Set it to arm, set it to 0 to disarm.
    pub fn budget_handle(&self) -> Arc<AtomicUsize> {
        self.budget.clone()
    }

    /// The address the wrapped listener is bound to.
    #[allow(dead_code)] // the accessor a caller uses to report the bound port; no in-tree caller yet
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
impl Acceptor for FaultyAcceptor {
    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        let left = self.budget.load(Ordering::SeqCst);
        if left > 0 {
            self.budget.store(left - 1, Ordering::SeqCst);
            return Err(injected_error());
        }
        self.inner.accept().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// The written lines plus a sink that appends to them.
    fn collector() -> (Rc<RefCell<Vec<String>>>, impl FnMut(&str)) {
        let lines = Rc::new(RefCell::new(Vec::new()));
        let sink = {
            let lines = Rc::clone(&lines);
            move |line: &str| lines.borrow_mut().push(line.to_string())
        };
        (lines, sink)
    }

    /// 241: the flood. A listener that fails at 100 Hz for a second writes one line at once and
    /// counts the rest. The recovery is charged to the same interval (N1), so it is not written
    /// yet, and it resets the count: a later failure is a new episode, never "still failing: 99".
    #[test]
    fn one_hundred_failures_per_second_writes_one_line_and_the_recovery_waits() {
        let (lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("RESP");
        let mut now = Instant::now();
        for _ in 0..100 {
            guard.on_error(now, &injected_error(), &mut sink);
            now += Duration::from_millis(10);
        }
        assert_eq!(
            lines.borrow().len(),
            1,
            "the first failure is written at once, the rest are counted"
        );
        assert!(
            lines.borrow()[0].contains("accept failed"),
            "the first line names the failure"
        );
        guard.on_success(now, &mut sink);
        assert_eq!(
            lines.borrow().len(),
            1,
            "the recovery line is charged to the same interval"
        );
        now += LOG_INTERVAL;
        guard.on_error(now, &injected_error(), &mut sink);
        let written = lines.borrow();
        assert_eq!(
            written.len(),
            2,
            "after the interval one line is due: {written:?}"
        );
        assert!(
            written[1].contains("accept failed"),
            "the recovery reset the count, so this is a first failure, not a carried one: {}",
            written[1]
        );
        assert!(
            !written[1].contains("still failing"),
            "a failure after a recovery must not read as the same episode: {}",
            written[1]
        );
    }

    /// The recovery line still reports the count when it is due: a burst, then a success after the
    /// interval, says how many failures it never wrote.
    #[test]
    fn a_recovery_after_the_interval_reports_its_count() {
        let (lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("RESP");
        let mut now = Instant::now();
        for _ in 0..100 {
            guard.on_error(now, &injected_error(), &mut sink);
            now += Duration::from_millis(10);
        }
        guard.on_success(now + LOG_INTERVAL, &mut sink);
        let written = lines.borrow();
        assert_eq!(written.len(), 2, "{written:?}");
        assert!(
            written[1].contains("recovered after 99 suppressed"),
            "the recovery line carries the count: {}",
            written[1]
        );
    }

    /// N1: a listener that alternates failure and success every 100 ms for 10 s is ONE incident.
    /// The rate-limit clock survives each recovery, so the whole probe writes the first line plus
    /// at most one for the interval. The budget for 10 s is 2 lines; the assertion allows 4 as a
    /// margin. This probe has exactly one due line (the first at t=0; no event reaches t=10 s).
    #[test]
    fn a_flapping_listener_does_not_flood_across_recoveries() {
        let (lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("RESP");
        let mut now = Instant::now();
        for _ in 0..100 {
            guard.on_error(now, &injected_error(), &mut sink);
            now += Duration::from_millis(50);
            guard.on_success(now, &mut sink);
            now += Duration::from_millis(50);
        }
        let written = lines.borrow();
        assert!(
            written.len() <= 4,
            "10 s of 100 ms flapping must stay near the 10 s budget (2 lines, margin 4), got {}: {written:?}",
            written.len()
        );
    }

    /// The limiter is per interval, not per burst: 25 seconds at 100 Hz writes the first line plus
    /// one line per 10 s, never one per failure.
    #[test]
    fn a_sustained_failure_writes_one_line_per_interval() {
        let (lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("PG-wire");
        let mut now = Instant::now();
        for _ in 0..2500 {
            guard.on_error(now, &injected_error(), &mut sink);
            now += Duration::from_millis(10);
        }
        let written = lines.borrow();
        assert!(
            written.len() <= 3,
            "25 s of failure at 100 Hz is at most 3 lines, got {}",
            written.len()
        );
        assert!(
            written[1].contains("suppressed"),
            "a periodic line carries what it suppressed: {}",
            written[1]
        );
        assert!(
            written.iter().all(|l| l.contains("PG-wire")),
            "every line names its listener"
        );
    }

    /// The back-off doubles to the ceiling while failing and resets on the first success.
    #[test]
    fn the_backoff_grows_and_resets() {
        let (_lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("HTTP");
        let mut now = Instant::now();
        let waits: Vec<Duration> = (0..6)
            .map(|_| {
                let w = guard.on_error(now, &injected_error(), &mut sink);
                now += Duration::from_millis(10);
                w
            })
            .collect();
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1000),
                Duration::from_millis(1000),
            ],
            "100 ms doubling to a 1 s ceiling"
        );
        guard.on_success(now, &mut sink);
        assert_eq!(
            guard.backoff(),
            BACKOFF_MIN,
            "a successful accept resets the back-off"
        );
    }

    /// A listener that never failed writes nothing when it succeeds.
    #[test]
    fn a_healthy_listener_writes_nothing() {
        let (lines, mut sink) = collector();
        let mut guard = AcceptGuard::new("HTTP");
        guard.on_success(Instant::now(), &mut sink);
        assert!(lines.borrow().is_empty(), "no failure, no line");
    }

    /// N6: a stop during the back-off wins the select instead of waiting out the sleep. Time is
    /// paused, so the assertion is on the virtual clock and the stop event, not a wall-clock
    /// upper bound: a timeout would advance 30 s, the stop advances nothing.
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_backoff_returns_at_once() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let started = tokio::time::Instant::now();
        let wait = Duration::from_secs(30);
        let waiter = tokio::spawn(async move { backoff_or_stop(wait, &mut rx).await });
        tokio::task::yield_now().await;
        tx.send(true).unwrap();
        assert!(waiter.await.unwrap(), "the stop branch returned true");
        assert!(
            started.elapsed() < wait,
            "the stop waited out the back-off: {:?}",
            started.elapsed()
        );
    }

    /// N6: without a stop the helper times out and says so (`false`).
    #[tokio::test(start_paused = true)]
    async fn the_backoff_without_a_stop_elapses() {
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        assert!(!backoff_or_stop(Duration::from_millis(250), &mut rx).await);
    }

    /// The seam itself: an armed budget fails `accept()`, a disarmed one delegates to the listener.
    #[tokio::test]
    async fn the_faulty_acceptor_injects_then_serves() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut faulty = FaultyAcceptor::new(listener);
        let budget = faulty.budget_handle();
        budget.store(2, Ordering::SeqCst);
        assert!(
            faulty.accept().await.is_err(),
            "the armed budget injects an error"
        );
        assert!(faulty.accept().await.is_err(), "and the second one too");
        let client = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (_stream, peer) = faulty
            .accept()
            .await
            .expect("a disarmed budget delegates to the real listener");
        assert!(peer.ip().is_loopback());
        client.await.unwrap();
    }
}
