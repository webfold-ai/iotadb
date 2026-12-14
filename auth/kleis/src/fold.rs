//! The `fold` face — the ratelimit/lease accumulator over `.kvlog`. [`CredentialStore::ratelimit`]
//! exposes this over its own `rl` collection; this free function is the identical primitive over
//! any [`Kvlog`], for a caller that keeps its own kv collections rather than a full
//! [`CredentialStore`] (e.g. sauthy's `kleis_store` entity-storage adapter, which owns its own
//! `Kvlog`s directly rather than standing up a whole `CredentialStore`).
//!
//! Extracted from `CredentialStore::ratelimit` verbatim — same algorithm, same key shape, so a
//! caller on either side of that split observes identical behavior.

use crate::kvlog::Kvlog;

/// Fixed-window rate limit: the B/U accumulator over `{id}:{window}`. Returns `true` (allowed) and
/// increments when the window's count is below `limit`; `false` once the limit is reached. The
/// window is the time coordinate the caller picks (e.g. `now_secs / window_secs`, a fresh bucket
/// every `window_secs`) — a new window starts a fresh count, never re-scanning history. A window
/// key that is never revisited is simply dead weight in the `.kvlog`, not a correctness problem —
/// there is no expiry *sweep*, but there is also no need for one: an old window's count is never
/// consulted again once `window` has advanced past it.
///
/// # Errors
/// Any `Kvlog` I/O failure.
pub fn ratelimit(kv: &mut Kvlog, id: &str, window: u64, limit: u32) -> std::io::Result<bool> {
    let k = format!("{id}:{window}");
    let cur: u32 = kv.get(&k).and_then(|s| s.parse().ok()).unwrap_or(0);
    if cur >= limit {
        return Ok(false);
    }
    kv.set(&k, &(cur + 1).to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_limit_then_blocks_within_a_window() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".scratch/fold_window");
        let _ = std::fs::remove_dir_all(&dir);
        let mut kv = Kvlog::open(&dir, "rl").unwrap();
        assert!(ratelimit(&mut kv, "ip:1.2.3.4", 100, 3).unwrap());
        assert!(ratelimit(&mut kv, "ip:1.2.3.4", 100, 3).unwrap());
        assert!(ratelimit(&mut kv, "ip:1.2.3.4", 100, 3).unwrap());
        assert!(
            !ratelimit(&mut kv, "ip:1.2.3.4", 100, 3).unwrap(),
            "4th hit in the same window must be blocked"
        );
        assert!(
            ratelimit(&mut kv, "ip:1.2.3.4", 101, 3).unwrap(),
            "a new window resets the count"
        );
    }
}
