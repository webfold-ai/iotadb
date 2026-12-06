//! Shared by the blob test binaries (`mod common;`).
//!
//! `free_port()` used to bind port 0 and drop the socket: the number it returned was "free" only until the next caller (another
//! test in the same process, another copy of the binary, or the kernel choosing a source port for somebody's client connection)
//! got the same one. The server needs hundreds of milliseconds to bind it, so under parallel load two tests ended up on the same
//! port: one server exited at start (`exit status: 101`), or a client talked to the wrong server and saw resets and refusals.
//!
//! Now: ports come from a window BELOW the kernel's ephemeral range (so no client connection can take one), the window is chosen
//! by process id (so two test processes use different numbers), numbers inside a window are handed out in sequence (so two
//! tests in one process never get the same one), and each candidate is probe-bound before it is returned (so a port that some
//! other program really holds is skipped).

use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering};

const BASE: u32 = 20_000;
/// More than the ports any one test binary here asks for.
const WINDOW: u32 = 128;
/// 20 000 .. 31 520, under the default ephemeral range (32 768 and up).
const WINDOWS: u32 = 90;

static NEXT: AtomicU32 = AtomicU32::new(0);

pub fn free_port() -> u16 {
    let start = BASE + (std::process::id() % WINDOWS) * WINDOW;
    loop {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        // After a window is used up, carry on into the next one rather than reuse a port a live server may still hold.
        let port = u16::try_from(start + n).expect("port in range");
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}
