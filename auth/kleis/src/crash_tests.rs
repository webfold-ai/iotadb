//! Crash-injection tests: kill the "process" before EACH durable append of an operation (via
//! `kvlog::CRASH_AFTER`), reopen the directory strictly, and assert the invariants that make the
//! operation safe to interrupt. Unit tests because the injection point is `cfg(test)` inside `Kvlog`.

use crate::kvlog::CRASH_AFTER;
use crate::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    p.push(format!("crash_{name}"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), &to).unwrap();
        }
    }
}

fn crash_after(n: u32) {
    CRASH_AFTER.with(|c| c.set(Some(n)));
}
fn no_crash() {
    CRASH_AFTER.with(|c| c.set(None));
}

fn opts(anchor: &Arc<FileAnchor>) -> StoreOptions {
    StoreOptions::default().with_anchor(anchor.clone() as Arc<dyn HeadAnchor>)
}

/// Run `op` with a crash injected before its `k`-th append, for k = 0, 1, 2, ... until `op` completes
/// without crashing. Each iteration gets a fresh world from `setup`. `check` gets the world after the
/// "crash" with `completed == false` (it must reopen the directory itself) or after completion.
fn every_crash_point<W>(
    setup: impl Fn(u32) -> W,
    op: impl Fn(&mut W) -> std::io::Result<()>,
    mut check: impl FnMut(W, u32, bool),
) -> u32 {
    for k in 0..64 {
        let mut w = setup(k);
        crash_after(k);
        let r = op(&mut w);
        no_crash();
        let completed = r.is_ok();
        check(w, k, completed);
        if completed {
            return k;
        }
    }
    panic!("operation never completed within 64 appends");
}

// ── 1. revoke: the revocation can never be durable without its epoch + anchor ─────────────────────

struct RevokeWorld {
    dir: PathBuf,
    snap: PathBuf,
    anchor: Arc<FileAnchor>,
    anchor_dir: PathBuf,
    store: Option<CredentialStore>,
    key: String,
    id: String,
}

#[test]
fn revoke_is_never_durable_without_its_epoch_event_and_anchor() {
    let mut saw_event_without_mutation = false;
    let last = every_crash_point(
        |k| {
            let dir = scratch(&format!("revoke{k}/data"));
            let anchor_dir = scratch(&format!("revoke{k}/anchor"));
            let snap = scratch(&format!("revoke{k}/snap"));
            let anchor = Arc::new(FileAnchor::new(anchor_dir.join("anchor")));
            let mut s = CredentialStore::open_with(&dir, opts(&anchor)).unwrap();
            let nk = s.create("t", "o", "k", None, 0).unwrap();
            copy_dir(&dir, &snap); // the pre-revocation backup (epoch 0, anchor 0)
            RevokeWorld {
                dir,
                snap,
                anchor,
                anchor_dir,
                store: Some(s),
                key: nk.key,
                id: nk.id,
            }
        },
        |w| w.store.as_mut().unwrap().revoke("t", &w.id).map(|_| ()),
        |mut w, k, completed| {
            drop(w.store.take());
            let mut s = CredentialStore::open_with(&w.dir, opts(&w.anchor))
                .expect("strict reopen after the crash");
            let revoked = s.verify(&w.key, 0).is_none();
            match k {
                0 => assert!(!revoked && s.epoch() == 0, "k=0: nothing durable"),
                1 => {
                    // the event (with its replayable intent) is durable, the key record is not: the
                    // journaled revocation is recovered FORWARD at open
                    assert!(
                        revoked,
                        "k=1: the journaled revocation must be replayed at open"
                    );
                    saw_event_without_mutation = true;
                }
                _ => assert!(revoked, "k={k}"),
            }
            if revoked {
                assert!(
                    s.epoch() >= 1,
                    "k={k}: a durable revocation must have advanced the epoch"
                );
                assert!(
                    w.anchor.latest().unwrap().unwrap().0 >= 1,
                    "k={k}: and the anchor"
                );
                // …so restoring the pre-revocation snapshot is caught
                let restored = scratch(&format!("revoke{k}/restored"));
                copy_dir(&w.snap, &restored);
                let e = CredentialStore::open_with(&restored, opts(&w.anchor))
                    .err()
                    .expect("rollback detected");
                assert!(
                    matches!(e, StoreError::RollbackDetected { .. }),
                    "k={k}: {e}"
                );
            }
            // retry converges, from every crash point
            assert!(s.revoke("t", &w.id).unwrap());
            assert!(s.verify(&w.key, 0).is_none());
            assert!(w.anchor.latest().unwrap().unwrap().0 >= 1);
            assert_eq!(completed, k >= 3);
            let _ = &w.anchor_dir;
        },
    );
    assert_eq!(
        last, 3,
        "revoke = one event append (with its intent) + one key append + one `applied` record"
    );
    assert!(
        saw_event_without_mutation,
        "the interesting window (event durable, change not yet) was exercised"
    );
}

// ── 2. account deletion: resumable from every crash point, no orphan permission tuples ─────────────

struct AcctWorld {
    dir: PathBuf,
    store: Option<CredentialStore>,
    ids: Vec<String>,
}

fn acct_setup(k: u32) -> AcctWorld {
    let dir = scratch(&format!("acct{k}"));
    let mut s = CredentialStore::open(&dir).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.create_account("t", "bob", "pw", "", "").unwrap();
    let mut ids = Vec::new();
    for n in 0..2 {
        let nk = s.create("t", "alice", &format!("k{n}"), None, 0).unwrap();
        s.grant("t", &nk.id, "deploy").unwrap();
        ids.push(nk.id);
    }
    let kb = s.create("t", "bob", "kb", None, 0).unwrap();
    s.grant("t", &kb.id, "deploy").unwrap();
    ids.push(kb.id);
    s.open_session("t", "alice", 100, 0).unwrap();
    s.oidc_put_access("at", "t", "alice", 100).unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        100,
    )
    .unwrap();
    s.add_member("t", "admins", "alice").unwrap();
    s.add_member("t", "admins", "bob").unwrap();
    AcctWorld {
        dir,
        store: Some(s),
        ids,
    }
}

#[test]
fn account_deletion_is_resumable_from_every_crash_point_and_leaves_no_orphans() {
    let last = every_crash_point(
        acct_setup,
        |w| w.store.as_mut().unwrap().delete_account("t", "alice"),
        |mut w, k, completed| {
            drop(w.store.take());
            let mut s =
                CredentialStore::open(&w.dir).expect("strict reopen (resumes a pending deletion)");
            let gone = s.account_state("t", "alice") == AccountState::Deleted;
            if gone {
                // a tombstone means the cascade is (now) complete: nothing hangs off the account
                assert!(s.account("t", "alice").is_none(), "k={k}");
                assert!(s.list_keys("t", Some("alice")).is_empty(), "k={k}");
                for id in &w.ids[..2] {
                    assert!(
                        !s.check("t", id, "deploy"),
                        "k={k}: orphan permission tuple for {id}"
                    );
                    assert!(
                        s.rel
                            .get(&rel::tuple_key("t", &format!("key:{id}"), "perm"))
                            .is_none(),
                        "k={k}"
                    );
                }
                assert!(
                    !s.in_group("t", "admins", "alice")
                        && s.sessions.iter().all(|(_, v)| !v.contains("alice")),
                    "k={k}"
                );
            } else {
                assert!(!completed, "k={k}");
                assert_eq!(
                    s.list_keys("t", Some("alice")).len(),
                    2,
                    "k={k}: nothing was half-done"
                );
                assert!(s.in_group("t", "admins", "alice"), "k={k}");
            }
            // bob is never touched, and a retry converges
            assert!(
                s.in_group("t", "admins", "bob") && s.check("t", &w.ids[2], "deploy"),
                "k={k}"
            );
            s.delete_account("t", "alice").unwrap();
            assert_eq!(s.account_state("t", "alice"), AccountState::Deleted);
            assert!(
                s.rel
                    .keys()
                    .all(|key| !key.contains(&format!("key:{}#", w.ids[0]))),
                "k={k}"
            );
        },
    );
    assert!(last >= 6, "the cascade has several durable steps ({last})");
}

// ── 2b. a legacy-identifier deletion resumes against the exact identity ──────────────────────────

#[test]
fn legacy_identifier_deletion_resumes_exactly_from_every_crash_point() {
    let admin = AdminAction::new("ops@x", "drill");
    every_crash_point(
        |k| {
            let dir = scratch(&format!("legacy{k}"));
            {
                let mut kv = Kvlog::open(&dir, "accounts").unwrap();
                for (t, u) in [("t", "ev:il"), ("t:ev", "il")] {
                    kv.set(&format!("acct:{t}:{u}:hash"), "h").unwrap();
                    kv.set(&format!("acct:{t}:{u}:salt"), "s").unwrap();
                }
            }
            AcctWorld {
                dir: dir.clone(),
                store: Some(CredentialStore::open(&dir).unwrap()),
                ids: vec![],
            }
        },
        |w| {
            w.store
                .as_mut()
                .unwrap()
                .delete_account_legacy(&admin, "t", "ev:il")
        },
        |mut w, k, _| {
            drop(w.store.take());
            let mut s = CredentialStore::open(&w.dir).unwrap();
            if s.account_state("t", "ev:il") == AccountState::Deleted {
                assert!(
                    s.accounts.get("acct:t:ev:il:hash").is_none(),
                    "k={k}: exactly that account is gone"
                );
            }
            // the look-alike identity (tenant "t:ev", user "il" has the same storage key shape) is never what gets deleted
            assert_eq!(
                s.accounts.get("acct:t:ev:il:hash").is_some(),
                s.account_state("t", "ev:il") != AccountState::Deleted,
                "k={k}"
            );
            s.delete_account_legacy(&admin, "t", "ev:il").unwrap_or(());
            assert_eq!(s.account_state("t", "ev:il"), AccountState::Deleted);
        },
    );
}

// ── 3. acknowledged rollback: a crash at any point still ends in the safe, openable state ──────────

struct RollbackWorld {
    dir: PathBuf,
    anchor: Arc<FileAnchor>,
    key: String,
    session: String,
    anchor_epoch: u64,
}

fn rollback_setup(k: u32) -> RollbackWorld {
    let dir = scratch(&format!("rb{k}/data"));
    let snap = scratch(&format!("rb{k}/snap"));
    let anchor = Arc::new(FileAnchor::new(
        scratch(&format!("rb{k}/anchor")).join("anchor"),
    ));
    let mut s = CredentialStore::open_with(&dir, opts(&anchor)).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let nk = s.create("t", "alice", "k", None, 0).unwrap();
    let session = s.open_session("t", "alice", 1000, 0).unwrap();
    s.rel_write("t", "revoked", "actor", "a0").unwrap();
    copy_dir(&dir, &snap);
    s.revoke("t", &nk.id).unwrap();
    s.rel_write("t", "revoked", "actor", "a1").unwrap();
    let anchor_epoch = s.epoch();
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
    copy_dir(&snap, &dir);
    RollbackWorld {
        dir,
        anchor,
        key: nk.key,
        session,
        anchor_epoch,
    }
}

#[test]
fn acknowledged_rollback_survives_a_crash_at_every_append() {
    let last = every_crash_point(
        rollback_setup,
        |w| {
            CredentialStore::open_with(&w.dir, opts(&w.anchor).acknowledge_rollback(w.anchor_epoch))
                .map(drop)
                .map_err(Into::into)
        },
        |w, k, _completed| {
            // after the crash: the operator simply runs the acknowledged start again
            let s = CredentialStore::open_with(
                &w.dir,
                opts(&w.anchor).acknowledge_rollback(w.anchor_epoch),
            )
            .unwrap_or_else(|e| {
                panic!("k={k}: the store must be openable after a crashed acknowledgement: {e}")
            });
            assert_eq!(s.epoch(), w.anchor_epoch + 1, "k={k}");
            assert_eq!(s.platform_generation(), 1, "k={k}");
            assert!(
                s.verify_session(&w.session, 1).is_none(),
                "k={k}: sessions wiped"
            );
            assert_eq!(s.verify_detailed(&w.key, 0), KeyCheck::Quarantined, "k={k}");
            assert!(
                s.sessions.keys().next().is_none(),
                "k={k}: no session records left"
            );
            assert_eq!(
                w.anchor.latest().unwrap(),
                Some((w.anchor_epoch + 1, s.head_digest())),
                "k={k}"
            );
            drop(s);
            // and the next plain start (no flag) works too
            CredentialStore::open_with(&w.dir, opts(&w.anchor))
                .unwrap_or_else(|e| panic!("k={k}: {e}"));
        },
    );
    assert!(last >= 1);
}

// ── 4. redeeming a one-time code is journaled before it is consumed ───────────────────────────────

#[test]
fn code_redemption_is_journaled_and_a_restored_snapshot_cannot_replay_it() {
    let dir = scratch("code/data");
    let snap = scratch("code/snap");
    let anchor = Arc::new(FileAnchor::new(scratch("code/anchor").join("anchor")));
    let mut s = CredentialStore::open_with(&dir, opts(&anchor)).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        100,
    )
    .unwrap();
    assert_eq!(s.epoch(), 0);
    copy_dir(&dir, &snap); // backup taken while the code is still redeemable, at the SAME epoch as the anchor
    assert!(s.oidc_take_code("c", 1).is_some());
    assert_eq!(s.epoch(), 1, "redemption is a security event");
    assert_eq!(s.audit_log().last().unwrap().kind, "oidc_code_redeemed");
    assert!(
        !s.audit_log().last().unwrap().detail.contains("\"c\""),
        "the code value is not logged"
    );
    assert!(s.oidc_take_code("c", 1).is_none(), "one-time");
    assert_eq!(s.epoch(), 1, "an unknown code is not an event");
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
    copy_dir(&snap, &dir);
    let e = CredentialStore::open_with(&dir, opts(&anchor))
        .err()
        .expect("the replay is detected");
    assert!(
        matches!(
            e,
            StoreError::RollbackDetected {
                anchor_epoch: 1,
                store_epoch: 0
            }
        ),
        "{e}"
    );

    // crash between the event and the delete: nothing is handed out, and the journaled redemption is
    // replayed at the next open — a one-time code whose redemption was journaled is spent
    let dir2 = scratch("code2");
    let mut s = CredentialStore::open(&dir2).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        100,
    )
    .unwrap();
    crash_after(1);
    assert!(
        s.oidc_take_code("c", 1).is_none(),
        "event journaled, delete crashed: nothing is handed out"
    );
    no_crash();
    drop(s);
    let mut s = CredentialStore::open(&dir2).unwrap();
    assert_eq!(s.epoch(), 1);
    assert!(
        s.oidc_take_code("c", 1).is_none(),
        "the journaled redemption was replayed: the code is spent, never redeemable again"
    );
    assert_eq!(s.epoch(), 1, "and replaying it was not a second event");
}

// ── 5. account disable: the session purge is part of the disable, not an afterthought ─────────────
//
// `disable_account` journals the event, writes the disabled marker and then purges the account's
// sessions / access tokens / codes. A crash or I/O error between the marker and the end of the purge
// used to leave those credentials on disk behind a marker that made every retry return early, so a
// later `enable_account_unchecked` revived them.

struct DisableWorld {
    dir: PathBuf,
    store: Option<CredentialStore>,
    session: String,
}

fn disable_setup(tag: &str, k: u32) -> DisableWorld {
    let dir = scratch(&format!("disable_{tag}{k}"));
    let mut s = CredentialStore::open(&dir).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.create_account("t", "bob", "pw", "", "").unwrap();
    let session = s.open_session("t", "alice", 1000, 0).unwrap();
    s.open_session("t", "bob", 1000, 0).unwrap();
    s.oidc_put_access("at", "t", "alice", 1000).unwrap();
    s.oidc_put_access("bt", "t", "bob", 1000).unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    DisableWorld {
        dir,
        store: Some(s),
        session,
    }
}

fn alice_has_no_credentials_left(s: &CredentialStore) -> bool {
    s.sessions.iter().all(|(_, v)| !v.contains("alice"))
}

/// After the disable has (eventually) completed and the admin re-enables: the old credentials are
/// dead and only a fresh authentication works. Bob is never touched.
fn assert_enable_cannot_revive(s: &mut CredentialStore, w_session: &str, k: u32) {
    let admin = AdminAction::new("ops@x", "drill");
    s.enable_account_unchecked(&admin, "t", "alice").unwrap();
    assert_eq!(s.account_state("t", "alice"), AccountState::Active, "k={k}");
    assert!(
        s.verify_session(w_session, 1).is_none(),
        "k={k}: old session revived"
    );
    assert!(
        s.oidc_get_access("at", 1).is_none(),
        "k={k}: old access token revived"
    );
    assert!(
        s.oidc_take_code("c", 1).is_none(),
        "k={k}: old authorization code revived"
    );
    assert!(
        alice_has_no_credentials_left(s),
        "k={k}: leftover credential records"
    );
    assert!(s.authenticate("t", "alice", "pw").is_some(), "k={k}");
    let fresh = s.open_session("t", "alice", 1000, 1).unwrap();
    assert!(s.verify_session(&fresh, 1).is_some(), "k={k}");
    assert!(s.oidc_get_access("bt", 1).is_some(), "k={k}: bob untouched");
}

#[test]
fn account_disable_resumes_its_purge_on_reopen_from_every_crash_point() {
    let mut saw_marker_without_purge = false;
    let last = every_crash_point(
        |k| disable_setup("reopen", k),
        |w| {
            w.store
                .as_mut()
                .unwrap()
                .disable_account("t", "alice")
                .map(|_| ())
        },
        |mut w, k, completed| {
            drop(w.store.take());
            let mut s = CredentialStore::open(&w.dir).expect("strict reopen");
            match s.account_state("t", "alice") {
                AccountState::Disabled => {
                    saw_marker_without_purge |= !completed;
                    // opening the store finished the purge: nothing of alice's is left on disk
                    assert!(
                        alice_has_no_credentials_left(&s),
                        "k={k}: reopen did not resume the purge"
                    );
                }
                AccountState::Active => {
                    assert!(!completed, "k={k}");
                    assert!(
                        s.verify_session(&w.session, 1).is_some(),
                        "k={k}: nothing was half-done"
                    );
                }
                other => panic!("k={k}: {other:?}"),
            }
            assert!(
                s.disable_account("t", "alice").unwrap(),
                "k={k}: retry converges"
            );
            assert!(alice_has_no_credentials_left(&s), "k={k}");
            assert_enable_cannot_revive(&mut s, &w.session, k);
        },
    );
    assert!(
        last >= 3,
        "event + marker + purge are separate durable steps ({last})"
    );
    assert!(
        saw_marker_without_purge,
        "the interesting window was exercised"
    );
}

#[test]
fn account_disable_retry_without_reopen_finishes_the_purge_from_every_crash_point() {
    every_crash_point(
        |k| disable_setup("retry", k),
        |w| {
            w.store
                .as_mut()
                .unwrap()
                .disable_account("t", "alice")
                .map(|_| ())
        },
        |mut w, k, _completed| {
            // the process survived the I/O error: the caller simply retries on the same store
            let mut s = w.store.take().unwrap();
            assert!(s.disable_account("t", "alice").unwrap(), "k={k}");
            assert!(
                alice_has_no_credentials_left(&s),
                "k={k}: retry returned early"
            );
            assert_enable_cannot_revive(&mut s, &w.session, k);
        },
    );
}

#[test]
fn enable_never_revives_credentials_even_behind_a_legacy_completed_marker() {
    // A store written before the purge was journaled can hold the plain `1` marker with the purge
    // never having finished (or an access token minted while the account was already disabled).
    let dir = scratch("disable_legacy");
    let mut s = CredentialStore::open(&dir).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.create_account("t", "bob", "pw", "", "").unwrap();
    let session = s.open_session("t", "alice", 1000, 0).unwrap();
    s.oidc_put_access("at", "t", "alice", 1000).unwrap();
    s.oidc_put_access("bt", "t", "bob", 1000).unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    s.accounts.set("acct:t:alice:disabled", "1").unwrap();
    assert_eq!(s.account_state("t", "alice"), AccountState::Disabled);
    drop(s);
    let mut s = CredentialStore::open(&dir).unwrap();
    // minted while disabled (the put_* paths do not check the account)
    s.oidc_put_access("at2", "t", "alice", 1000).unwrap();
    assert_enable_cannot_revive(&mut s, &session, 0);
    assert!(s.oidc_get_access("at2", 1).is_none());
}

// ── 6. every journaled mutation is recovered FORWARD from every crash point ───────────────────────
//
// The event carries a replayable intent, so a crash after the event is durable (or a crash-consistent
// snapshot taken then) ends with the mutation applied at the next strict open — never with a
// "successful" security write that a restore can silently undo — and a crash before the event leaves
// the store untouched.

struct JWorld {
    dir: PathBuf,
    snap: PathBuf,
    anchor: Arc<FileAnchor>,
    store: Option<CredentialStore>,
    key_id: String,
    session: String,
    epoch0: u64,
}

fn j_setup(tag: &str, k: u32) -> JWorld {
    let dir = scratch(&format!("j_{tag}{k}/data"));
    let snap = scratch(&format!("j_{tag}{k}/snap"));
    let anchor = Arc::new(FileAnchor::new(
        scratch(&format!("j_{tag}{k}/anchor")).join("anchor"),
    ));
    let mut s = CredentialStore::open_with(&dir, opts(&anchor)).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let nk = s.create("t", "alice", "k", None, 0).unwrap();
    s.rel_write("t", "doc:1", "viewer", "user:alice").unwrap();
    let session = s.open_session("t", "alice", 1000, 0).unwrap();
    s.oidc_put_code(
        "c",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    copy_dir(&dir, &snap);
    JWorld {
        dir,
        snap,
        anchor,
        epoch0: s.epoch(),
        store: Some(s),
        key_id: nk.id,
        session,
    }
}

type JOp = fn(&mut JWorld) -> std::io::Result<()>;
type JDone = fn(&CredentialStore, &JWorld) -> bool;

#[test]
fn every_journaled_mutation_is_recovered_forward_and_then_cannot_be_undone() {
    let cases: Vec<(&str, JOp, JDone)> = vec![
        (
            "revoke",
            |w| w.store.as_mut().unwrap().revoke("t", &w.key_id).map(|_| ()),
            |s, w| {
                s.list_keys("t", Some("alice"))
                    .iter()
                    .all(|m| m.id != w.key_id)
            },
        ),
        (
            "close_session",
            |w| w.store.as_mut().unwrap().close_session(&w.session),
            |s, w| s.verify_session(&w.session, 1).is_none(),
        ),
        (
            "monotone rel_write",
            |w| {
                w.store
                    .as_mut()
                    .unwrap()
                    .rel_write("t", "revoked", "actor", "a9")
            },
            |s, _| s.rel_check("t", "revoked", "actor", "a9"),
        ),
        (
            "rel_delete",
            |w| {
                w.store
                    .as_mut()
                    .unwrap()
                    .rel_delete("t", "doc:1", "viewer", "user:alice")
            },
            |s, _| !s.rel_check("t", "doc:1", "viewer", "user:alice"),
        ),
        (
            "oidc_take_code",
            |w| {
                w.store
                    .as_mut()
                    .unwrap()
                    .oidc_take_code("c", 1)
                    .map(|_| ())
                    .ok_or_else(|| std::io::Error::other("none"))
            },
            |s, _| s.sessions.get("code:c").is_none(),
        ),
        (
            "disable_account",
            |w| {
                w.store
                    .as_mut()
                    .unwrap()
                    .disable_account("t", "alice")
                    .map(|_| ())
            },
            |s, w| {
                s.account_state("t", "alice") == AccountState::Disabled
                    && s.verify_session(&w.session, 1).is_none()
            },
        ),
        (
            "delete_account",
            |w| w.store.as_mut().unwrap().delete_account("t", "alice"),
            |s, _| {
                s.account_state("t", "alice") == AccountState::Deleted
                    && s.list_keys("t", Some("alice")).is_empty()
            },
        ),
    ];
    for (label, op, done) in cases {
        let mut saw_replay = false;
        let last = every_crash_point(
            |k| j_setup(&label.replace([' ', '_'], ""), k),
            op,
            |mut w, k, completed| {
                let epoch_before_crash = w.epoch0;
                drop(w.store.take());
                let s = CredentialStore::open_with(&w.dir, opts(&w.anchor))
                    .unwrap_or_else(|e| panic!("{label} k={k}: strict reopen: {e}"));
                if s.epoch() > epoch_before_crash {
                    // the event is durable: the mutation is applied by the open, completed or not
                    assert!(
                        done(&s, &w),
                        "{label} k={k}: journaled mutation not recovered forward"
                    );
                    saw_replay |= !completed;
                } else {
                    assert!(!completed, "{label} k={k}");
                    assert!(!done(&s, &w), "{label} k={k}: nothing was journaled");
                }
                drop(s);
                if completed
                    || done(
                        &CredentialStore::open_with(&w.dir, opts(&w.anchor)).unwrap(),
                        &w,
                    )
                {
                    // once the mutation is in place, putting back the pre-mutation snapshot of ANY
                    // single log (metadata and anchor retained) is refused like any other rollback
                    for log in ["keys", "rel", "sessions", "accounts"] {
                        let f = format!("{log}.kvlog");
                        let cur = std::fs::read(w.dir.join(&f)).unwrap();
                        let old = std::fs::read(w.snap.join(&f)).unwrap();
                        if old.len() >= cur.len() {
                            continue; // this mutation did not append to that log
                        }
                        std::fs::write(w.dir.join(&f), &old).unwrap();
                        let e = CredentialStore::open_with(&w.dir, opts(&w.anchor));
                        std::fs::write(w.dir.join(&f), &cur).unwrap();
                        assert!(
                            matches!(e.err(), Some(StoreError::LogRegression { .. })),
                            "{label} k={k}: restoring only {f} was not refused"
                        );
                    }
                }
            },
        );
        assert!(last >= 2, "{label}: event + mutation ({last})");
        assert!(
            saw_replay,
            "{label}: the window (event durable, mutation not) was exercised"
        );
    }
}
