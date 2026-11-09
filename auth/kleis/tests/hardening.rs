//! Integration tests for the store hardening: durability/refusal on open, the single-writer lock,
//! monotone revocation, the epoch, the anchor's publish/stale behaviour, the account cascade and the
//! wire handler. (Rollback/restore flows live in `restore_drill.rs`.)

mod common;

use common::*;
use kleis::kvlog::{Corruption, Kvlog, KvlogError};
use kleis::wire::Request;
use kleis::{
    AccountState, AdminAction, AnchorPolicy, AnchorUnavailable, CreateKeyMeta, CredentialStore,
    HeadAnchor, KeyCheck, KeyRateLimit, OidcCode, StoreError, StoreOptions,
};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ── open: refuse corrupt/torn, explicit repair ─────────────────────────────────────────────────────

#[test]
fn store_refuses_a_torn_log_and_repairs_only_on_request() {
    let d = TempDir::new("torn");
    {
        let mut s = CredentialStore::open(d.path()).unwrap();
        s.create("t", "acme", "k", None, 0).unwrap();
    }
    let log = d.join("keys.kvlog");
    let intact = std::fs::read(&log).unwrap();
    let mut torn = intact.clone();
    torn.extend_from_slice(b"S\th:deadbeef\tpart");
    std::fs::write(&log, &torn).unwrap();

    let e = CredentialStore::open(d.path())
        .err()
        .expect("torn tail refused");
    match store_err(&e) {
        StoreError::Kvlog(KvlogError::TornTail { path, offset, .. }) => {
            assert!(path.ends_with("keys.kvlog"));
            assert_eq!(*offset, intact.len() as u64);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read(&log).unwrap(),
        torn,
        "a refused open must not modify anything"
    );

    let s = CredentialStore::open_with(d.path(), StoreOptions::default().repairing()).unwrap();
    assert_eq!(s.repairs().len(), 1);
    assert_eq!(s.repairs()[0].dropped, b"S\th:deadbeef\tpart");
    assert!(d.join("keys.kvlog.repair-report").exists());
    drop(s);
    assert_eq!(std::fs::read(&log).unwrap(), intact);
    CredentialStore::open(d.path()).expect("healthy again, strict open works");
}

#[test]
fn store_never_repairs_or_skips_middle_corruption() {
    let d = TempDir::new("mid");
    {
        let mut s = CredentialStore::open(d.path()).unwrap();
        s.create("t", "acme", "k", None, 0).unwrap();
        s.grant("t", "x", "p").unwrap();
    }
    let log = d.join("rel.kvlog");
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.extend_from_slice(b"X\tunknown\trecord\nS\ta\tb\n");
    std::fs::write(&log, &bytes).unwrap();
    for opts in [StoreOptions::default(), StoreOptions::default().repairing()] {
        let e = CredentialStore::open_with(d.path(), opts).err().unwrap();
        assert!(
            matches!(&e, StoreError::Kvlog(KvlogError::Corrupt { kind: Corruption::UnknownRecord(t), .. }) if t == "X"),
            "{e}"
        );
    }
    assert_eq!(std::fs::read(&log).unwrap(), bytes);
}

#[test]
fn a_malformed_set_record_is_not_silently_skipped() {
    // Skipping would let an older value (e.g. an un-revoked key) win. Prove the refusal, with offset.
    let d = TempDir::new("malformed");
    let mut kv = Kvlog::open(d.path(), "c").unwrap();
    kv.set("k", "old").unwrap();
    drop(kv);
    let mut b = std::fs::read(d.join("c.kvlog")).unwrap();
    let off = b.len();
    b.extend_from_slice(b"S\tk\n");
    std::fs::write(d.join("c.kvlog"), b).unwrap();
    match Kvlog::open(d.path(), "c").err().unwrap() {
        KvlogError::Corrupt { offset, kind, .. } => {
            assert_eq!(offset, off as u64);
            assert_eq!(kind, Corruption::MalformedSet);
        }
        o => panic!("{o:?}"),
    }
}

// ── single-writer lock ─────────────────────────────────────────────────────────────────────────────

#[test]
fn two_stores_cannot_share_a_directory_in_one_process() {
    let d = TempDir::new("lock1");
    let a = CredentialStore::open(d.path()).unwrap();
    let e = CredentialStore::open(d.path())
        .err()
        .expect("second open refused");
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    assert!(matches!(store_err(&e), StoreError::Locked { .. }));
    assert!(e.to_string().contains("locked by another process"));
    drop(a);
    CredentialStore::open(d.path()).expect("released on drop");
}

#[test]
fn two_processes_cannot_share_a_directory() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    let d = TempDir::new("lock2");
    let bin = env!("CARGO_BIN_EXE_kleis");
    let dir = d.path().to_str().unwrap();
    let mut first = Command::new(bin)
        .args(["serve", "0", dir])
        .env("KLEIS_NO_ANCHOR", "1")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            lines.read_line(&mut line).unwrap() > 0,
            "first server died before listening"
        );
        if line.contains("credential wire") {
            break;
        }
    }
    // the second process
    let mut second = Command::new(bin)
        .args(["serve", "0", dir])
        .env("KLEIS_NO_ANCHOR", "1")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = String::new();
    second
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let status = second.wait().unwrap();
    assert!(!status.success(), "second server must refuse to start");
    assert!(err.contains("locked by another process"), "{err}");
    assert!(
        err.contains(&format!("pid {}", first.id())),
        "names the holder: {err}"
    );
    // and an in-process open is refused too, naming the first server's pid
    let e = CredentialStore::open(d.path()).err().unwrap();
    assert!(
        e.to_string().contains(&format!("pid {}", first.id())),
        "{e}"
    );
    first.kill().unwrap();
    first.wait().unwrap();
    CredentialStore::open(d.path()).expect("the kernel released the lock when the holder died");
}

#[test]
fn the_server_refuses_to_start_without_an_anchor_decision() {
    use std::process::Command;
    let d = TempDir::new("noanchor");
    let out = Command::new(env!("CARGO_BIN_EXE_kleis"))
        .args(["serve", "0", d.path().to_str().unwrap()])
        .env_remove("KLEIS_ANCHOR")
        .env_remove("KLEIS_NO_ANCHOR")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("KLEIS_ANCHOR"));
    // an anchor inside the data directory is refused as well
    let out = Command::new(env!("CARGO_BIN_EXE_kleis"))
        .args(["serve", "0", d.path().to_str().unwrap()])
        .env("KLEIS_ANCHOR", d.join("anchor"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("OUTSIDE"));
}

// ── monotone revocation + epoch ────────────────────────────────────────────────────────────────────

#[test]
fn rel_delete_cannot_unrevoke_but_the_admin_path_can_and_is_audited() {
    let d = TempDir::new("monotone");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.rel_write("t", "revoked", "actor", "agent-x").unwrap();
    s.rel_write("t", "user:bob", "suspended", "flag").unwrap();
    let before = s.epoch();
    for (o, r, sub) in [
        ("revoked", "actor", "agent-x"),
        ("user:bob", "suspended", "flag"),
    ] {
        let e = s.rel_delete("t", o, r, sub).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(s.rel_check("t", o, r, sub), "{o}#{r} must still hold");
    }
    assert_eq!(s.epoch(), before, "a refused delete changes nothing");

    // no anonymous override
    assert!(s
        .rel_delete_unchecked(
            &AdminAction::new("", ""),
            "t",
            "revoked",
            "actor",
            "agent-x"
        )
        .is_err());
    assert!(s.rel_check("t", "revoked", "actor", "agent-x"));
    s.rel_delete_unchecked(
        &AdminAction::new("alice@ops", "false positive, INC-42"),
        "t",
        "revoked",
        "actor",
        "agent-x",
    )
    .unwrap();
    assert!(!s.rel_check("t", "revoked", "actor", "agent-x"));
    assert_eq!(s.epoch(), before + 1);
    let ev = s.audit_log().into_iter().last().unwrap();
    assert_eq!(ev.kind, "rel_delete_unchecked");
    assert!(
        ev.detail.contains("alice@ops")
            && ev.detail.contains("INC-42")
            && ev.detail.contains("revoked#actor")
    );
}

#[test]
fn the_monotone_set_is_configurable_and_the_defaults_cannot_be_removed() {
    let d = TempDir::new("monocfg");
    let opts = StoreOptions {
        monotone_relations: ["banned".to_string()].into(),
        ..StoreOptions::default()
    }
    .with_monotone_relations(["quarantined"]);
    let mut s = CredentialStore::open_with(d.path(), opts).unwrap();
    for rel in ["banned", "quarantined"] {
        s.rel_write("t", "user:x", rel, "y").unwrap();
        assert_eq!(
            s.rel_delete("t", "user:x", rel, "y").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    // even with `revoked` missing from the configured set, revoked#actor and `revoked`/`suspended` stay protected
    s.rel_write("t", "revoked", "actor", "a").unwrap();
    assert!(s.rel_delete("t", "revoked", "actor", "a").is_err());
    s.rel_write("t", "doc:1", "suspended", "a").unwrap();
    assert!(s.rel_delete("t", "doc:1", "suspended", "a").is_err());
    // ordinary relations are still deletable
    s.rel_write("t", "doc:1", "viewer", "a").unwrap();
    s.rel_delete("t", "doc:1", "viewer", "a").unwrap();
}

#[test]
fn the_epoch_counts_security_relevant_writes_persists_and_is_stamped() {
    let d = TempDir::new("epoch");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    assert_eq!(s.epoch(), 0, "creating things is not a security reduction");
    let k = s.create("t", "alice", "k", None, 0).unwrap();
    s.grant("t", &k.id, "p").unwrap();
    s.rel_write("t", "doc:1", "viewer", "user:alice").unwrap();
    let tok = s.open_session("t", "alice", 100, 0).unwrap();
    assert_eq!(s.epoch(), 0);
    assert_eq!(s.verify(&k.key, 0).unwrap().epoch, 0);

    let mut expect = 0;
    fn step(s: &CredentialStore, expect: &mut u64) {
        *expect += 1;
        assert_eq!(s.epoch(), *expect);
    }
    s.revoke("t", &k.id).unwrap();
    step(&s, &mut expect);
    s.revoke("t", &k.id).unwrap(); // already revoked: no new event
    assert_eq!(s.epoch(), expect);
    s.close_session(&tok).unwrap();
    step(&s, &mut expect);
    s.rel_write("t", "revoked", "actor", "agent").unwrap();
    step(&s, &mut expect);
    s.rel_write("t", "revoked", "actor", "agent").unwrap(); // idempotent
    assert_eq!(s.epoch(), expect);
    s.rel_delete("t", "doc:1", "viewer", "user:alice").unwrap();
    step(&s, &mut expect);
    s.rel_delete("t", "doc:1", "viewer", "user:alice").unwrap(); // absent: no event
    assert_eq!(s.epoch(), expect);
    s.disable_account("t", "alice").unwrap();
    step(&s, &mut expect);
    s.delete_account("t", "alice").unwrap();
    step(&s, &mut expect);

    let kinds: Vec<String> = s.audit_log().into_iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            "key_revoked",
            "session_closed",
            "monotone_tuple_written",
            "tuple_deleted",
            "account_disabled",
            "account_deleted"
        ]
    );
    let head = s.head_digest();
    drop(s);
    let s = CredentialStore::open(d.path()).unwrap();
    assert_eq!(s.epoch(), expect, "epoch is persisted in the log");
    assert_eq!(s.head_digest(), head, "and so is the chain head");
    let k2 = {
        let mut s = s;
        let k2 = s.create("t", "ops", "k", None, 0).unwrap();
        assert_eq!(
            s.verify(&k2.key, 0).unwrap().epoch,
            expect,
            "verify results carry the epoch"
        );
        k2
    };
    let _ = k2;
}

// ── anchor: publish after every change, stale gauge, fail-closed ───────────────────────────────────

/// An anchor whose failures the test controls, wrapping a real FileAnchor.
struct Flaky {
    inner: kleis::FileAnchor,
    fail: AtomicBool,
    publishes: Mutex<Vec<u64>>,
}
impl HeadAnchor for Flaky {
    fn publish(&self, epoch: u64, digest: [u8; 32]) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("anchor volume unavailable"));
        }
        self.publishes.lock().unwrap().push(epoch);
        self.inner.publish(epoch, digest)
    }
    fn latest(&self) -> io::Result<Option<(u64, [u8; 32])>> {
        self.inner.latest()
    }
}

fn flaky(dir: &std::path::Path) -> Arc<Flaky> {
    Arc::new(Flaky {
        inner: kleis::FileAnchor::new(dir.join("anchor")),
        fail: AtomicBool::new(false),
        publishes: Mutex::new(vec![]),
    })
}

#[test]
fn the_head_is_published_after_every_epoch_change() {
    let d = TempDir::new("pub");
    let a = TempDir::new("pub-anchor");
    let anchor = file_anchor(a.path());
    let mut s = CredentialStore::open_with(d.path(), anchored(&anchor)).unwrap();
    assert_eq!(
        anchor.latest().unwrap().map(|x| x.0),
        Some(0),
        "genesis is published on first open"
    );
    let k = s.create("t", "o", "k", None, 0).unwrap();
    s.revoke("t", &k.id).unwrap();
    assert_eq!(anchor.latest().unwrap(), Some((1, s.head_digest())));
    s.rel_write("t", "revoked", "actor", "x").unwrap();
    assert_eq!(anchor.latest().unwrap(), Some((2, s.head_digest())));
    assert!(!s.anchor_stale());
    let st = s.anchor_status();
    assert!(st.configured && !st.stale && st.anchored_epoch == Some(2) && st.lag == 0);
}

#[test]
fn best_effort_anchor_failure_succeeds_but_raises_the_stale_gauge() {
    let d = TempDir::new("stale");
    let a = TempDir::new("stale-anchor");
    let fl = flaky(a.path());
    let mut s =
        CredentialStore::open_with(d.path(), StoreOptions::default().with_anchor(fl.clone()))
            .unwrap();
    let k = s.create("t", "o", "k", None, 0).unwrap();
    fl.fail.store(true, Ordering::SeqCst);
    assert!(s.revoke("t", &k.id).unwrap(), "the write still succeeds");
    assert!(s.verify(&k.key, 0).is_none(), "and is effective");
    assert!(s.anchor_stale());
    let st = s.anchor_status();
    assert_eq!((st.store_epoch, st.anchored_epoch, st.lag), (1, Some(0), 1));
    assert!(st.last_error.unwrap().contains("unavailable"));
    s.rel_write("t", "revoked", "actor", "x").unwrap();
    assert_eq!(s.anchor_status().lag, 2);
    fl.fail.store(false, Ordering::SeqCst);
    s.rel_write("t", "revoked", "actor", "y").unwrap();
    assert!(
        !s.anchor_stale(),
        "the next successful publish clears it and covers the gap"
    );
    assert_eq!(fl.latest().unwrap().unwrap().0, 3);
}

#[test]
fn fail_closed_refuses_further_security_writes_until_the_anchor_recovers() {
    let d = TempDir::new("fc");
    let a = TempDir::new("fc-anchor");
    let fl = flaky(a.path());
    let opts = StoreOptions::default()
        .with_anchor(fl.clone())
        .with_anchor_policy(AnchorPolicy::FailClosed);
    let mut s = CredentialStore::open_with(d.path(), opts).unwrap();
    let k1 = s.create("t", "o", "k1", None, 0).unwrap();
    let k2 = s.create("t", "o", "k2", None, 0).unwrap();
    fl.fail.store(true, Ordering::SeqCst);
    let e = s.revoke("t", &k1.id).unwrap_err();
    assert!(
        e.get_ref()
            .and_then(|i| i.downcast_ref::<AnchorUnavailable>())
            .is_some(),
        "{e}"
    );
    // journal-first: the head could not be anchored, so the revocation was NOT made durable
    assert!(
        s.verify(&k1.key, 0).is_some(),
        "fail-closed means the change is refused, not applied"
    );
    assert!(s.anchor_stale());
    // further security-relevant writes are refused, and do not happen — nor do they pile up epochs
    let epoch_while_stale = s.epoch();
    let e = s.revoke("t", &k2.id).unwrap_err();
    assert_eq!(
        s.epoch(),
        epoch_while_stale,
        "a refused write journals nothing"
    );
    assert!(e
        .get_ref()
        .and_then(|i| i.downcast_ref::<AnchorUnavailable>())
        .is_some());
    assert!(s.verify(&k2.key, 0).is_some(), "refused means not applied");
    assert!(s.delete_account("t", "x").is_err());
    // reads and non-security writes still work
    s.create("t", "o", "k3", None, 0).unwrap();
    assert!(s.retry_anchor().is_err());
    fl.fail.store(false, Ordering::SeqCst);
    s.retry_anchor().unwrap();
    assert!(!s.anchor_stale());
    assert!(s.revoke("t", &k2.id).unwrap());
    assert!(
        s.revoke("t", &k1.id).unwrap(),
        "and the refused revocation can now be retried"
    );
    assert!(s.verify(&k1.key, 0).is_none() && s.verify(&k2.key, 0).is_none());
}

#[test]
fn a_fail_closed_refusal_is_never_replayed_at_the_next_open() {
    // The refused revocation's event is in the metadata (with its replay intent) but the anchor never
    // saw it: the caller was told "no", so a restart must not apply it behind their back.
    let d = TempDir::new("fc-replay");
    let a = TempDir::new("fc-replay-anchor");
    let fl = flaky(a.path());
    let opts = || {
        StoreOptions::default()
            .with_anchor(fl.clone())
            .with_anchor_policy(AnchorPolicy::FailClosed)
    };
    let key;
    {
        let mut s = CredentialStore::open_with(d.path(), opts()).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        key = k.key.clone();
        fl.fail.store(true, Ordering::SeqCst);
        assert!(s.revoke("t", &k.id).is_err(), "refused");
        assert!(s.verify(&k.key, 0).is_some());
    }
    fl.fail.store(false, Ordering::SeqCst);
    let s = CredentialStore::open_with(d.path(), opts()).unwrap();
    assert!(
        s.verify(&key, 0).is_some(),
        "an unacknowledged (refused) revocation must not be replayed at open"
    );
}

#[test]
fn an_anchor_that_cannot_be_read_fails_closed_on_open() {
    let d = TempDir::new("badanchor");
    let a = TempDir::new("badanchor-a");
    std::fs::write(a.join("anchor"), "garbage").unwrap();
    let e = CredentialStore::open_with(d.path(), anchored(&file_anchor(a.path())))
        .err()
        .unwrap();
    assert!(matches!(e, StoreError::AnchorUnreadable(_)), "{e}");
}

#[test]
fn adopting_an_anchor_for_a_populated_store_needs_an_explicit_flag() {
    let d = TempDir::new("adopt");
    let a = TempDir::new("adopt-anchor");
    {
        let mut s = CredentialStore::open(d.path()).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        s.revoke("t", &k.id).unwrap();
    }
    let anchor = file_anchor(a.path());
    let e = CredentialStore::open_with(d.path(), anchored(&anchor))
        .err()
        .unwrap();
    assert!(
        matches!(e, StoreError::AnchorMissing { store_epoch: 1 }),
        "{e}"
    );
    CredentialStore::open_with(d.path(), anchored(&anchor).initialize_anchor()).unwrap();
    assert_eq!(anchor.latest().unwrap().unwrap().0, 1);
}

#[test]
fn an_anchor_from_a_different_store_is_a_divergence() {
    let (d1, d2, a) = (
        TempDir::new("div1"),
        TempDir::new("div2"),
        TempDir::new("div-a"),
    );
    let anchor = file_anchor(a.path());
    {
        let mut s = CredentialStore::open_with(d1.path(), anchored(&anchor)).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        s.revoke("t", &k.id).unwrap();
    }
    // a second, unrelated store that happens to reach the same epoch
    {
        let mut s = CredentialStore::open(d2.path()).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        s.revoke("t", &k.id).unwrap();
    }
    let e = CredentialStore::open_with(d2.path(), anchored(&anchor).initialize_anchor())
        .err()
        .unwrap();
    assert!(matches!(e, StoreError::AnchorDiverged { epoch: 1 }), "{e}");
    // while the right store still opens
    CredentialStore::open_with(d1.path(), anchored(&anchor)).unwrap();
}

// ── account cascade, disable, verify checks ────────────────────────────────────────────────────────

fn code(tenant: &str, user: &str) -> OidcCode {
    OidcCode {
        tenant: tenant.into(),
        user: user.into(),
        client: "c".into(),
        redirect: "https://x/cb".into(),
        ..Default::default()
    }
}

#[test]
fn delete_account_cascades_to_keys_sessions_tokens_codes_and_tuples() {
    let d = TempDir::new("cascade");
    let mut s = CredentialStore::open(d.path()).unwrap();
    for (t, u) in [("t", "alice"), ("t", "bob"), ("other", "alice")] {
        s.create_account(t, u, "pw", "", "").unwrap();
    }
    let ka = s
        .create_with_meta(
            "t",
            "tenant-owner",
            "ka",
            None,
            0,
            CreateKeyMeta {
                owner_sub: "alice".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let ka2 = s.create("t", "alice", "ka2", None, 0).unwrap();
    let kb = s.create("t", "bob", "kb", None, 0).unwrap();
    let ko = s.create("other", "alice", "ko", None, 0).unwrap();
    s.grant("t", &ka.id, "deploy").unwrap();
    s.grant("t", &kb.id, "deploy").unwrap();
    let sess_a = s.open_session("t", "alice", 1000, 0).unwrap();
    let sess_b = s.open_session("t", "bob", 1000, 0).unwrap();
    let sess_o = s.open_session("other", "alice", 1000, 0).unwrap();
    s.oidc_put_access("at-alice", "t", "alice", 1000).unwrap();
    s.oidc_put_access("at-bob", "t", "bob", 1000).unwrap();
    s.oidc_put_code("code-alice", &code("t", "alice"), 1000)
        .unwrap();
    s.oidc_put_code("code-bob", &code("t", "bob"), 1000)
        .unwrap();
    s.add_member("t", "admins", "alice").unwrap();
    s.add_member("t", "admins", "bob").unwrap();
    s.add_member("t", "solo", "alice").unwrap();
    s.add_member("other", "admins", "alice").unwrap();
    s.rel_write("t", "deployment:1", "write", "user:alice")
        .unwrap();
    s.rel_write("t", "deployment:1", "write", "user:bob")
        .unwrap();
    s.rel_write("t", "user:alice", "owner", "user:root")
        .unwrap(); // alice as OBJECT
    s.rel_write("t", "user:alice", "suspended", "flag").unwrap(); // monotone: must survive
    s.rel_write("t", "revoked", "actor", "user:alice").unwrap(); // monotone with alice as subject: must survive
    s.grant_read("t", "db", "user:alice").unwrap();
    let epoch = s.epoch();

    s.delete_account("t", "alice").unwrap();

    assert_eq!(s.account_state("t", "alice"), AccountState::Deleted);
    assert!(s.account("t", "alice").is_none() && s.authenticate("t", "alice", "pw").is_none());
    for k in [&ka.key, &ka2.key] {
        assert!(s.verify(k, 0).is_none(), "keys of the account are gone");
    }
    assert!(s.list_keys("t", None).iter().all(|m| m.id == kb.id));
    assert!(
        !s.check("t", &ka.id, "deploy"),
        "the keys' permission tuples are gone"
    );
    assert!(s.verify_session(&sess_a, 1).is_none());
    assert!(s.oidc_get_access("at-alice", 1).is_none());
    assert!(s.oidc_take_code("code-alice", 1).is_none());
    assert!(!s.in_group("t", "admins", "alice") && !s.in_group("t", "solo", "alice"));
    assert!(!s.rel_check("t", "deployment:1", "write", "user:alice"));
    assert!(!s.can_read("t", "db", "user:alice"));
    assert!(!s.rel_check("t", "user:alice", "owner", "user:root"));
    // monotone state is never un-revoked by deleting the account
    assert!(s.rel_check("t", "user:alice", "suspended", "flag"));
    assert!(s.rel_check("t", "revoked", "actor", "user:alice"));
    // others untouched, including the same username in another tenant
    assert!(s.verify(&kb.key, 0).is_some() && s.check("t", &kb.id, "deploy"));
    assert!(s.verify_session(&sess_b, 1).is_some());
    assert!(s.oidc_get_access("at-bob", 1).is_some());
    assert!(s.oidc_take_code("code-bob", 1).is_some());
    assert!(
        s.in_group("t", "admins", "bob") && s.rel_check("t", "deployment:1", "write", "user:bob")
    );
    assert!(s.verify(&ko.key, 0).is_some() && s.verify_session(&sess_o, 1).is_some());
    assert!(s.in_group("other", "admins", "alice"));
    assert!(s.account("other", "alice").is_some());
    assert!(s.epoch() > epoch);
    // and it survives a restart
    drop(s);
    let s = CredentialStore::open(d.path()).unwrap();
    assert!(s.verify(&ka.key, 0).is_none() && s.verify_session(&sess_a, 1).is_none());
    assert_eq!(s.account_state("t", "alice"), AccountState::Deleted);
}

#[test]
fn delete_account_rejects_names_that_could_alias_other_coordinates() {
    let d = TempDir::new("ident");
    let mut s = CredentialStore::open(d.path()).unwrap();
    for (t, u) in [("a:b", "x"), ("a", "x:y"), ("", "x"), ("a", "")] {
        assert_eq!(
            s.delete_account(t, u).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{t:?} {u:?}"
        );
    }
}

#[test]
fn a_deleted_account_can_be_recreated_but_its_old_credentials_stay_dead() {
    let d = TempDir::new("recreate");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("t", "alice", "old", "", "").unwrap();
    let k = s.create("t", "alice", "k", None, 0).unwrap();
    let tok = s.open_session("t", "alice", 100, 0).unwrap();
    s.delete_account("t", "alice").unwrap();
    assert!(s.create_account("t", "alice", "new", "", "").unwrap());
    assert_eq!(s.account_state("t", "alice"), AccountState::Active);
    assert!(s.authenticate("t", "alice", "old").is_none());
    assert!(s.authenticate("t", "alice", "new").is_some());
    assert!(s.verify(&k.key, 0).is_none() && s.verify_session(&tok, 1).is_none());
}

#[test]
fn disable_account_denies_everything_and_enable_needs_the_audited_admin_path() {
    let d = TempDir::new("disable");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let k = s.create("t", "alice", "k", None, 0).unwrap();
    let kb = s
        .create_with_meta(
            "t",
            "alice",
            "kb",
            None,
            0,
            CreateKeyMeta {
                account_bound: true,
                ..Default::default()
            },
        )
        .unwrap();
    let tok = s.open_session("t", "alice", 100, 0).unwrap();
    s.oidc_put_access("at", "t", "alice", 100).unwrap();
    assert!(s.verify(&k.key, 0).is_some() && s.verify_session(&tok, 1).is_some());
    let e0 = s.epoch();

    assert!(s.disable_account("t", "alice").unwrap());
    assert!(s.epoch() > e0);
    assert_eq!(s.account_state("t", "alice"), AccountState::Disabled);
    assert!(s.authenticate("t", "alice", "pw").is_none());
    assert_eq!(
        s.verify_detailed(&k.key, 0),
        KeyCheck::AccountInactive(AccountState::Disabled)
    );
    assert!(s.verify(&kb.key, 0).is_none());
    assert!(s.verify_session(&tok, 1).is_none() && s.oidc_get_access("at", 1).is_none());
    assert!(s.open_session("t", "alice", 100, 0).is_err());
    assert!(!s.disable_account("t", "nobody").unwrap());
    assert!(s.disable_account("t", "alice").unwrap(), "idempotent");

    assert!(s
        .enable_account_unchecked(&AdminAction::new("", ""), "t", "alice")
        .is_err());
    s.enable_account_unchecked(&AdminAction::new("ops@x", "cleared"), "t", "alice")
        .unwrap();
    assert!(s.authenticate("t", "alice", "pw").is_some());
    assert!(
        s.verify(&k.key, 0).is_some(),
        "the key comes back with the account"
    );
    assert!(
        s.verify_session(&tok, 1).is_none(),
        "but the old session does not revive"
    );
    assert_eq!(s.audit_log().last().unwrap().kind, "account_enabled");
}

#[test]
fn account_bound_keys_need_a_live_account_and_unbound_keys_do_not() {
    let d = TempDir::new("bound");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let bound = CreateKeyMeta {
        owner_sub: "ghost".into(),
        account_bound: true,
        ..Default::default()
    };
    assert_eq!(
        s.create_with_meta("t", "o", "k", None, 0, bound)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let machine = s.create("t", "ci-runner", "k", None, 0).unwrap();
    assert!(
        s.verify(&machine.key, 0).is_some(),
        "account-less machine keys keep working"
    );
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let kb = s
        .create_with_meta(
            "t",
            "o",
            "k",
            None,
            0,
            CreateKeyMeta {
                owner_sub: "alice".into(),
                account_bound: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(s.verify(&kb.key, 0).unwrap().account_bound);
}

#[test]
fn session_and_key_verification_recheck_the_account_even_without_the_cascade() {
    // Remove only the account record behind a live session/bound key (as a partial restore or a
    // bug in a caller could): verification must still deny.
    let d = TempDir::new("recheck");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let kb = s
        .create_with_meta(
            "t",
            "o",
            "k",
            None,
            0,
            CreateKeyMeta {
                owner_sub: "alice".into(),
                account_bound: true,
                ..Default::default()
            },
        )
        .unwrap();
    let tok = s.open_session("t", "alice", 100, 0).unwrap();
    assert!(s.verify(&kb.key, 0).is_some() && s.verify_session(&tok, 1).is_some());
    drop(s);
    // surgically remove the account's hash record from the raw log
    {
        let mut kv = Kvlog::open(d.path(), "accounts").unwrap();
        kv.del("acct:t:alice:hash").unwrap();
    }
    let s = CredentialStore::open(d.path()).unwrap();
    assert_eq!(s.account_state("t", "alice"), AccountState::Missing);
    assert!(s.verify(&kb.key, 0).is_none());
    assert!(s.verify_session(&tok, 1).is_none());
}

#[test]
fn an_interrupted_account_deletion_is_completed_at_the_next_open() {
    let d = TempDir::new("resume");
    let (key, tok);
    {
        let mut s = CredentialStore::open(d.path()).unwrap();
        s.create_account("t", "alice", "pw", "", "").unwrap();
        key = s.create("t", "alice", "k", None, 0).unwrap();
        tok = s.open_session("t", "alice", 100, 0).unwrap();
        s.add_member("t", "admins", "alice").unwrap();
    }
    // simulate a crash right after the tombstone was written
    Kvlog::open(d.path(), "accounts")
        .unwrap()
        .set("gone:t:alice", "pending")
        .unwrap();
    let s = CredentialStore::open(d.path()).unwrap();
    assert_eq!(s.account_state("t", "alice"), AccountState::Deleted);
    assert!(s.verify(&key.key, 0).is_none() && s.verify_session(&tok, 1).is_none());
    assert!(!s.in_group("t", "admins", "alice"));
    assert!(s.account("t", "alice").is_none(), "cascade finished");
}

#[test]
fn identifiers_that_would_shift_record_fields_or_forge_records_are_refused() {
    let d = TempDir::new("inject");
    let mut s = CredentialStore::open(d.path()).unwrap();
    for name in ["a|b", "a\nb", "a\tb"] {
        assert_eq!(
            s.create("t", "o", name, None, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{name:?}"
        );
    }
    let bad = CreateKeyMeta {
        scopes: vec!["a,b".into()],
        ..Default::default()
    };
    assert!(s.create_with_meta("t", "o", "k", None, 0, bad).is_err());
    // a newline in a username cannot smuggle a forged record into the accounts log
    assert!(s
        .create_account("t", "x\nS\tacct:t:admin:hash\tforged", "pw", "", "")
        .is_err());
    assert!(s.account("t", "admin").is_none());
    let mut c = code("t", "u");
    c.redirect = "https://x|forged".into();
    assert!(s.oidc_put_code("c1", &c, 10).is_err());
    c.redirect = "https://x\nS\tcode:c2\tt|admin|c|r|n||99999".into();
    assert!(s.oidc_put_code("c1", &c, 10).is_err());
}

// ── wire ───────────────────────────────────────────────────────────────────────────────────────────

fn req(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.into(),
    }
}
const AUTH: (&str, &str) = ("Authorization", "Bearer root");

fn parse(body: &str) -> serde_like::V {
    serde_like::V(kleis::json::parse(body).expect("json"))
}
mod serde_like {
    use kleis::json::Json;
    pub struct V(pub Json);
    impl V {
        pub fn s(&self, k: &str) -> Option<String> {
            self.0.get(k).and_then(Json::as_str).map(str::to_string)
        }
        pub fn b(&self, k: &str) -> Option<bool> {
            match self.0.get(k) {
                Some(Json::Bool(b)) => Some(*b),
                _ => None,
            }
        }
        pub fn n(&self, k: &str) -> Option<u64> {
            self.0.get(k).and_then(Json::as_u64)
        }
        pub fn sub(&self, k: &str) -> Option<V> {
            self.0.get(k).cloned().map(V)
        }
    }
}

fn create_key(s: &mut CredentialStore, root: &str, body: &str, now: u64) -> String {
    let r = handle(
        s,
        root,
        &req(
            "POST",
            "/v1/keys.createKey",
            &[("Authorization", &format!("Bearer {root}"))],
            body,
        ),
        now,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    parse(&r.body).s("key").unwrap()
}

fn verify_key(s: &mut CredentialStore, root: &str, body: &str, now: u64) -> (u16, serde_like::V) {
    let r = handle(
        s,
        root,
        &req(
            "POST",
            "/v1/keys.verifyKey",
            &[("Authorization", &format!("Bearer {root}"))],
            body,
        ),
        now,
    );
    (r.status, parse(&r.body))
}

#[test]
fn verify_key_enforces_the_scopes_the_request_names() {
    let d = TempDir::new("wire-scope");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let key = create_key(
        &mut s,
        "root",
        r#"{"ownerId":"o","meta":{"scopes":["hosting.deployments:read"]}}"#,
        0,
    );
    let ask = |scope_field: &str| format!(r#"{{"key":"{key}",{scope_field}}}"#);
    for (field, ok) in [
        (r#""scope":"hosting.deployments:read""#, true),
        (r#""scope":"hosting.deployments:write""#, false),
        (r#""scopes":["hosting.deployments:read"]"#, true),
        (
            r#""scopes":["hosting.deployments:read","billing:read"]"#,
            false,
        ), // ALL must be held
        (
            r#""authorization":{"permissions":["hosting.deployments:read"]}"#,
            true,
        ),
        (r#""authorization":{"permissions":["nope"]}"#, false),
        (r#""scope":"hosting.*""#, false), // no wildcard matching
    ] {
        let (status, v) = verify_key(&mut s, "root", &ask(field), 0);
        assert_eq!(v.b("valid"), Some(ok), "{field}");
        assert_eq!(status, if ok { 200 } else { 403 }, "{field}");
        if !ok {
            assert_eq!(v.s("code").as_deref(), Some("INSUFFICIENT_PERMISSIONS"));
        }
    }
    // no scope named: plain validity, as before
    assert_eq!(
        verify_key(&mut s, "root", &format!(r#"{{"key":"{key}"}}"#), 0)
            .1
            .b("valid"),
        Some(true)
    );
    // a scope held through a rel grant counts too
    let id = s.verify(&key, 0).unwrap().id;
    s.grant("root", &id, "extra:perm").unwrap();
    assert_eq!(
        verify_key(&mut s, "root", &ask(r#""scope":"extra:perm""#), 0)
            .1
            .b("valid"),
        Some(true)
    );
}

#[test]
fn verify_key_enforces_the_ratelimit_it_reports() {
    let d = TempDir::new("wire-rl");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let key = create_key(
        &mut s,
        "root",
        r#"{"ownerId":"o","ratelimit":{"tokens":3,"refillRate":3,"refillInterval":60}}"#,
        0,
    );
    let body = format!(r#"{{"key":"{key}"}}"#);
    for expected_remaining in [2, 1, 0] {
        let (status, v) = verify_key(&mut s, "root", &body, 120);
        assert_eq!((status, v.b("valid")), (200, Some(true)));
        assert_eq!(
            v.sub("ratelimit").unwrap().n("remaining"),
            Some(expected_remaining),
            "remaining is real, not null"
        );
        assert_eq!(v.sub("ratelimit").unwrap().n("reset"), Some(180_000));
    }
    let (status, v) = verify_key(&mut s, "root", &body, 130);
    assert_eq!(status, 429);
    assert_eq!(
        (v.b("valid"), v.s("code").as_deref(), v.n("retryAfter")),
        (Some(false), Some("RATE_LIMITED"), Some(50))
    );
    // a new window resets; a key without a limit is never limited
    assert_eq!(verify_key(&mut s, "root", &body, 180).0, 200);
    let free = create_key(&mut s, "root", r#"{"ownerId":"o"}"#, 0);
    for _ in 0..10 {
        assert_eq!(
            verify_key(&mut s, "root", &format!(r#"{{"key":"{free}"}}"#), 0).0,
            200
        );
    }
    // an invalid / scope-denied request does not burn tokens
    let k2 = create_key(
        &mut s,
        "root",
        r#"{"ownerId":"o","ratelimit":{"tokens":1,"refillInterval":60}}"#,
        0,
    );
    for _ in 0..3 {
        assert_eq!(
            verify_key(
                &mut s,
                "root",
                &format!(r#"{{"key":"{k2}","scope":"x"}}"#),
                0
            )
            .0,
            403
        );
    }
    assert_eq!(
        verify_key(&mut s, "root", &format!(r#"{{"key":"{k2}"}}"#), 0).0,
        200
    );
    // the limit survives a restart (counters are durable)
    drop(s);
    let mut s = CredentialStore::open(d.path()).unwrap();
    assert_eq!(verify_key(&mut s, "root", &body, 130).0, 429);
}

#[test]
fn verify_key_does_not_cross_tenants_and_stamps_the_epoch() {
    let d = TempDir::new("wire-tenant");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let key = create_key(&mut s, "root-a", r#"{"ownerId":"o"}"#, 0);
    let body = format!(r#"{{"key":"{key}"}}"#);
    let (_, v) = verify_key(&mut s, "root-b", &body, 0);
    assert_eq!(v.b("valid"), Some(false));
    assert!(
        v.s("keyId").is_none() && v.s("ownerId").is_none(),
        "no metadata leaks across tenants"
    );
    let (_, v) = verify_key(&mut s, "root-a", &body, 0);
    assert_eq!((v.b("valid"), v.n("epoch")), (Some(true), Some(0)));
    let id = v.s("keyId").unwrap();
    let del = handle(
        &mut s,
        "root-a",
        &req(
            "POST",
            "/v1/keys.deleteKey",
            &[("Authorization", "Bearer root-a")],
            &format!(r#"{{"keyId":"{id}"}}"#),
        ),
        0,
    );
    assert_eq!(del.status, 200);
    let (_, v) = verify_key(&mut s, "root-a", &body, 0);
    assert_eq!(
        (v.b("valid"), v.s("code").as_deref()),
        (Some(false), Some("REVOKED"))
    );
    // the status route reports the epoch and the anchor gauges, behind the root token
    let st = handle(
        &mut s,
        "root-a",
        &req(
            "GET",
            "/v1/sys/kleis-status",
            &[("Authorization", "Bearer root-a")],
            "",
        ),
        0,
    );
    let st = parse(&st.body);
    assert_eq!(
        (st.n("epoch"), st.b("anchorStale"), st.b("anchorConfigured")),
        (Some(1), Some(false), Some(false))
    );
    assert_eq!(
        handle(
            &mut s,
            "root-a",
            &req("GET", "/v1/sys/kleis-status", &[], ""),
            0
        )
        .status,
        401
    );
}

#[test]
fn verify_key_denies_keys_of_deleted_accounts_through_the_wire() {
    let d = TempDir::new("wire-acct");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("root", "alice", "pw", "", "").unwrap();
    let key = create_key(
        &mut s,
        "root",
        r#"{"ownerId":"tenant","meta":{"ownerSub":"alice","accountBound":true}}"#,
        0,
    );
    let body = format!(r#"{{"key":"{key}"}}"#);
    assert_eq!(
        verify_key(&mut s, "root", &body, 0).1.b("valid"),
        Some(true)
    );
    s.disable_account("root", "alice").unwrap();
    let (_, v) = verify_key(&mut s, "root", &body, 0);
    assert_eq!(
        (v.b("valid"), v.s("code").as_deref()),
        (Some(false), Some("ACCOUNT_INACTIVE"))
    );
    let bad = handle(
        &mut s,
        "root",
        &req(
            "POST",
            "/v1/keys.createKey",
            &[AUTH],
            r#"{"ownerId":"x|y"}"#,
        ),
        0,
    );
    assert_eq!(bad.status, 400);
}

#[test]
fn secret_reads_with_a_subject_go_through_can_read() {
    let d = TempDir::new("wire-secret");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let tok = [("X-Vault-Token", "tok")];
    handle(
        &mut s,
        "tok",
        &req("POST", "/v1/sys/unseal", &[], r#"{"key":"m"}"#),
        0,
    );
    for p in ["open/a", "closed/b"] {
        let r = handle(
            &mut s,
            "tok",
            &req(
                "POST",
                &format!("/v1/secret/data/{p}"),
                &tok,
                r#"{"data":{"v":"1"}}"#,
            ),
            0,
        );
        assert_eq!(r.status, 200);
    }
    s.grant_read("tok", "open/a", "user:alice").unwrap();
    s.grant_read("tok", "closed/b", "group:ops#member").unwrap();
    s.add_member("tok", "ops", "bob").unwrap();
    let get = |s: &mut CredentialStore, path: &str, subject: Option<&str>| {
        let mut h: Vec<(&str, &str)> = tok.to_vec();
        if let Some(sub) = subject {
            h.push(("X-Kleis-Subject", sub));
        }
        handle(
            s,
            "tok",
            &req("GET", &format!("/v1/secret/data/{path}"), &h, ""),
            0,
        )
        .status
    };
    assert_eq!(
        get(&mut s, "open/a", None),
        200,
        "no subject: the root token alone (unchanged behaviour)"
    );
    assert_eq!(get(&mut s, "open/a", Some("user:alice")), 200);
    assert_eq!(get(&mut s, "open/a", Some("user:mallory")), 403);
    assert_eq!(get(&mut s, "closed/b", Some("user:alice")), 403);
    assert_eq!(
        get(&mut s, "closed/b", Some("user:bob")),
        200,
        "transitive through a userset"
    );
    assert_eq!(
        get(&mut s, "open/a", Some("")),
        403,
        "an empty subject is not 'no subject'"
    );
    assert_eq!(
        get(&mut s, "missing", Some("user:alice")),
        403,
        "and existence is not leaked"
    );
    // LIST is filtered to what the subject may read
    let list = |s: &mut CredentialStore, sub: &str| {
        let r = handle(
            s,
            "tok",
            &req(
                "LIST",
                "/v1/secret/metadata/",
                &[tok[0], ("X-Kleis-Subject", sub)],
                "",
            ),
            0,
        );
        r.body
    };
    assert!(
        list(&mut s, "user:alice").contains("open/a")
            && !list(&mut s, "user:alice").contains("closed/b")
    );
    assert!(!list(&mut s, "user:mallory").contains("open/a"));
}

#[test]
fn the_wire_and_the_store_survive_an_ack_free_restart() {
    // sanity: the full store (with everything attached) reopens cleanly and keeps its epoch
    let d = TempDir::new("reopen");
    let a = TempDir::new("reopen-a");
    let anchor = file_anchor(a.path());
    let (key, id);
    {
        let mut s = CredentialStore::open_with(d.path(), anchored(&anchor)).unwrap();
        s.create_account("t", "alice", "pw", "", "").unwrap();
        let nk = s
            .create_with_meta(
                "t",
                "o",
                "k",
                None,
                0,
                CreateKeyMeta {
                    owner_sub: "alice".into(),
                    rate_limit: Some(KeyRateLimit {
                        tokens: 5,
                        refill_rate: 1,
                        refill_interval: 10,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        key = nk.key;
        id = nk.id;
        s.revoke("t", &id).unwrap();
    }
    let s = CredentialStore::open_with(d.path(), anchored(&anchor)).unwrap();
    assert_eq!(s.epoch(), 1);
    assert!(s.verify(&key, 0).is_none());
}

// ── fsync, observed at the syscall level ───────────────────────────────────────────────────────────

/// Child half of `every_log_append_is_followed_by_fdatasync_in_the_syscall_trace`: does a set, a del
/// and a batch when told to; a no-op otherwise.
#[test]
fn fsync_trace_child() {
    let Ok(dir) = std::env::var("KLEIS_FSYNC_CHILD") else {
        return;
    };
    let mut kv = Kvlog::open(std::path::Path::new(&dir), "traced").unwrap();
    kv.set("a", "1").unwrap();
    kv.del("a").unwrap();
    kv.apply(&[
        kleis::kvlog::Op::Set("b", "2"),
        kleis::kvlog::Op::Set("c", "3"),
    ])
    .unwrap();
}

#[test]
fn every_log_append_is_followed_by_fdatasync_in_the_syscall_trace() {
    let probe = std::process::Command::new("strace").args(["-V"]).output();
    let have_strace = probe.map(|o| o.status.success()).unwrap_or(false);
    let d = TempDir::new("strace");
    let out = d.join("trace.txt");
    let run = std::process::Command::new("strace")
        .args(["-f", "-s", "200", "-e", "trace=write,fdatasync,fsync", "-o"])
        .arg(&out)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fsync_trace_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("KLEIS_FSYNC_CHILD", d.path())
        .output();
    let traced = have_strace && run.map(|o| o.status.success()).unwrap_or(false) && out.exists();
    if !traced {
        eprintln!("SKIPPED: strace is unavailable or ptrace is denied here; fsync ordering NOT verified by this test");
        return;
    }
    let trace = std::fs::read_to_string(&out).unwrap();
    // Walk the trace: after each write of a log record to fd N, the next syscall on N must be fdatasync(N).
    let mut pending: Option<String> = None; // fd awaiting its fdatasync
    let (mut records, mut synced) = (0, 0);
    for line in trace.lines() {
        let body = line.split_once(' ').map_or(line, |(_, b)| b).trim_start();
        if let Some(rest) = body.strip_prefix("write(") {
            let (fd, buf) = rest.split_once(", ").unwrap_or(("", ""));
            let is_record =
                (buf.starts_with("\"S\\t") || buf.starts_with("\"D\\t")) && buf.contains("\\n\"");
            if let Some(fd_waiting) = &pending {
                if fd_waiting == fd {
                    panic!("a second write to fd {fd} before the previous record was fdatasync'd:\n{trace}");
                }
            }
            if is_record {
                records += 1;
                pending = Some(fd.to_string());
            }
        } else if let Some(rest) = body.strip_prefix("fdatasync(") {
            let fd = rest.split(')').next().unwrap_or("");
            if pending.as_deref() == Some(fd) {
                pending = None;
                synced += 1;
            }
        }
    }
    assert!(
        pending.is_none(),
        "the last record was never fdatasync'd:\n{trace}"
    );
    assert_eq!(
        (records, synced),
        (3, 3),
        "set, del and batch are each one write + one fdatasync:\n{trace}"
    );
}

// ── a torn event record is discarded whole, at every byte offset ───────────────────────────────────

fn meta_bytes(dir: &std::path::Path) -> Vec<u8> {
    std::fs::read(dir.join("meta.kvlog")).unwrap()
}

#[test]
fn a_torn_final_event_is_discarded_whole_at_every_byte_offset() {
    let d = TempDir::new("tear");
    let a = TempDir::new("tear-anchor");
    let anchor = file_anchor(a.path());
    let (key_id, key_bytes, before);
    {
        let mut s = CredentialStore::open_with(d.path(), anchored(&anchor)).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        key_id = k.id;
        key_bytes = k.key;
        s.rel_write("t", "revoked", "actor", "x").unwrap(); // epoch 1
        before = meta_bytes(d.path());
    }
    let base = TempDir::new("tear-base");
    copy_dir(d.path(), base.path());
    let anchor1 = TempDir::new("tear-anchor1");
    copy_dir(a.path(), anchor1.path());
    let after = {
        let mut s = CredentialStore::open_with(d.path(), anchored(&anchor)).unwrap();
        s.revoke("t", &key_id).unwrap(); // epoch 2: the event (+ its replay intent) and `applied`
        assert_eq!(s.epoch(), 2);
        drop(s);
        meta_bytes(d.path())
    };
    let keys_after = std::fs::read(d.join("keys.kvlog")).unwrap();
    assert!(after.len() > before.len() && after.starts_with(&before));
    // The event is ONE record; the intent is written before it in the same write and the `applied`
    // record after it, so the new bytes are three records and a cut at any of their boundaries is a
    // healthy log.
    let event_end = {
        let needle = b"S\tev:00000000000000000002\t";
        let at = after
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("event record");
        at + after[at..].iter().position(|b| *b == b'\n').unwrap() + 1
    };

    let applied_end = {
        let needle = b"S\tapplied\t2\t";
        let at = after
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("applied record");
        at + after[at..].iter().position(|b| *b == b'\n').unwrap() + 1
    };

    let mut torn_cases = 0;
    for cut in before.len()..=after.len() {
        let dir = TempDir::new("tear-it");
        copy_dir(base.path(), dir.path());
        std::fs::write(dir.join("meta.kvlog"), &after[..cut]).unwrap();
        if cut >= applied_end {
            // `applied` is durable, so the keys log it vouches for must be the post-revocation one
            // (the old keys log with this metadata is the partial restore the next test refuses).
            std::fs::write(dir.join("keys.kvlog"), &keys_after).unwrap();
        }
        let adir = TempDir::new("tear-it-anchor");
        copy_dir(anchor1.path(), adir.path());
        let an = file_anchor(adir.path()); // the anchor as it was when the event began (epoch 1)

        let complete = cut == before.len() || after[cut - 1] == b'\n';
        let strict = CredentialStore::open_with(dir.path(), anchored(&an));
        if complete {
            assert!(
                strict.is_ok(),
                "cut {cut}: a record boundary is a healthy log: {:?}",
                strict.as_ref().err()
            );
        } else {
            torn_cases += 1;
            assert!(
                matches!(
                    strict.as_ref().err(),
                    Some(StoreError::Kvlog(KvlogError::TornTail { .. }))
                ),
                "cut {cut}"
            );
        }
        drop(strict);
        let mut s = CredentialStore::open_with(dir.path(), anchored(&an).repairing())
            .unwrap_or_else(|e| {
                panic!("cut {cut}: repair must always yield an openable store: {e}")
            });
        let want = if cut >= event_end { 2 } else { 1 };
        assert_eq!(s.epoch(), want, "cut {cut}: all-or-nothing");
        let last = s.audit_log().into_iter().last().unwrap();
        assert_eq!(
            last.epoch,
            s.epoch(),
            "cut {cut}: epoch and its event agree"
        );
        assert_eq!(
            last.head,
            kleis::sha256::hex(&s.head_digest()),
            "cut {cut}: and so do the head"
        );
        // The anchor in this test never saw epoch 2: a journaled-but-unanchored revocation was never
        // acknowledged to a caller, so it is discarded rather than replayed; once `applied` is
        // durable the revocation is simply in place.
        assert_eq!(
            s.verify(&key_bytes, 0).is_none(),
            cut >= applied_end,
            "cut {cut}: replay only of an event the anchor had seen"
        );
        // the surviving store keeps working and converges
        assert!(s.revoke("t", &key_id).unwrap());
        assert!(s.epoch() >= 2);
        drop(s);
        CredentialStore::open_with(dir.path(), anchored(&an))
            .unwrap_or_else(|e| panic!("cut {cut}: strict reopen: {e}"));
    }
    assert!(torn_cases > 20, "{torn_cases} interior offsets exercised");
}

// ── permissions are migrated on open ───────────────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn existing_loose_files_and_directory_are_tightened_on_open() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("perms");
    let dir = d.join("kleis");
    {
        let mut s = CredentialStore::open(&dir).unwrap();
        s.create("t", "o", "k", None, 0).unwrap();
        assert!(
            s.permission_fixes().is_empty(),
            "a fresh store is created tight"
        );
    }
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    // what an older deployment left behind
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut files = vec![];
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        files.push(p);
    }
    assert!(files.len() >= 8);
    let s = CredentialStore::open(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
    for f in &files {
        assert_eq!(mode(f), 0o600, "{}", f.display());
    }
    let fixed: Vec<_> = s
        .permission_fixes()
        .iter()
        .map(|f| f.path.clone())
        .collect();
    assert!(
        fixed.contains(&dir)
            && fixed.iter().any(|p| p.ends_with("keys.kvlog"))
            && fixed.iter().any(|p| p.ends_with("LOCK"))
    );
    assert!(s
        .permission_fixes()
        .iter()
        .all(|f| f.from & 0o077 != 0 && f.to & 0o077 == 0));
    drop(s);
    // already tight: nothing to report
    assert!(CredentialStore::open(&dir)
        .unwrap()
        .permission_fixes()
        .is_empty());
    // a raw Kvlog tightens too
    std::fs::set_permissions(
        dir.join("rel.kvlog"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let kv = Kvlog::open(&dir, "rel").unwrap();
    assert_eq!(mode(&dir.join("rel.kvlog")), 0o600);
    assert_eq!(kv.perm_fixes().len(), 1);
}

// ── anchor path validation ─────────────────────────────────────────────────────────────────────────

#[test]
fn an_empty_or_nameless_anchor_path_is_rejected() {
    let d = TempDir::new("anchorpath");
    for bad in ["", "   ", "/", "somewhere/"] {
        assert!(
            kleis::FileAnchor::outside_of(d.path(), bad).is_err(),
            "{bad:?}"
        );
    }
    assert!(
        kleis::FileAnchor::outside_of(d.path(), std::env::temp_dir()).is_err(),
        "an existing directory is not a file"
    );
    kleis::FileAnchor::outside_of(d.path(), std::env::temp_dir().join("kleis-anchor-ok-name"))
        .unwrap();

    for bad in ["", "   "] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kleis"))
            .args(["serve", "0", d.path().to_str().unwrap()])
            .env("KLEIS_ANCHOR", bad)
            .env_remove("KLEIS_NO_ANCHOR")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{bad:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("KLEIS_ANCHOR") && err.contains("empty"),
            "{err}"
        );
    }
}

// ── identifiers: validated at create, legacy accounts are not stranded ─────────────────────────────

#[test]
fn create_account_validates_identifiers_like_delete_and_disable() {
    let d = TempDir::new("ident-create");
    let mut s = CredentialStore::open(d.path()).unwrap();
    for (t, u) in [("", "alice"), ("t", ""), ("a:b", "alice"), ("t", "al:ice")] {
        assert_eq!(
            s.create_account(t, u, "pw", "", "").unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{t:?} {u:?}"
        );
        assert_eq!(
            s.delete_account(t, u).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            s.disable_account(t, u).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(s.create_account("t", "alice", "pw", "", "").unwrap());
}

#[test]
fn accounts_with_legacy_identifiers_can_still_be_disabled_and_deleted_by_an_audited_admin() {
    let d = TempDir::new("legacy");
    {
        // accounts created before create_account validated identifiers (written straight to the log)
        let mut kv = Kvlog::open(d.path(), "accounts").unwrap();
        for (t, u) in [("t:x", "bob"), ("t", "carol"), ("t", "ev:il")] {
            kv.set(&format!("acct:{t}:{u}:hash"), "h").unwrap();
            kv.set(&format!("acct:{t}:{u}:salt"), "s").unwrap();
        }
    }
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut odd = s.nonconforming_accounts();
    odd.sort();
    assert_eq!(odd, vec!["t:ev:il".to_string(), "t:x:bob".to_string()]);

    // the ordinary API refuses them, so the admin path is the way out
    assert!(s.disable_account("t:x", "bob").is_err() && s.delete_account("t:x", "bob").is_err());
    let nobody = AdminAction::new("", "");
    assert!(s.disable_account_legacy(&nobody, "t:x", "bob").is_err());
    let admin = AdminAction::new("ops@x", "stranded legacy account, INC-7");
    s.rel_write("t", "x:g", "member", "user:bob").unwrap(); // same storage key as tenant "t:x" / object "g"
    assert!(s.disable_account_legacy(&admin, "t:x", "bob").unwrap());
    assert_eq!(s.account_state("t:x", "bob"), AccountState::Disabled);
    s.delete_account_legacy(&admin, "t:x", "bob").unwrap();
    assert_eq!(s.account_state("t:x", "bob"), AccountState::Deleted);
    assert!(
        s.rel_check("t", "x:g", "member", "user:bob"),
        "an ambiguous-prefix tenant is NOT cascaded into other tuples"
    );
    assert!(s.audit_log().iter().any(|e| e.kind == "account_deleted"
        && e.detail.contains("tuples-not-cascaded")
        && e.detail.contains("INC-7")));
    // a username with ':' deletes exactly (tombstone carries the identity)
    s.delete_account_legacy(&admin, "t", "ev:il").unwrap();
    assert_eq!(s.account_state("t", "ev:il"), AccountState::Deleted);
    assert_eq!(
        s.delete_account_legacy(&admin, "t", "nobody")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    drop(s);
    let s = CredentialStore::open(d.path()).unwrap();
    assert_eq!(s.account_state("t", "ev:il"), AccountState::Deleted);
    assert_ne!(
        s.account_state("t", "carol"),
        AccountState::Deleted,
        "an unrelated account is untouched"
    );
}

// ── the wire: a foreign tenant's key reveals nothing, whatever state it is in ──────────────────────

#[test]
fn every_state_of_a_foreign_tenants_key_answers_exactly_like_an_unknown_key() {
    let d = TempDir::new("foreign");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("root-a", "alice", "pw", "", "").unwrap();
    let mk = |s: &mut CredentialStore, body: &str| create_key(s, "root-a", body, 0);
    let valid = mk(&mut s, r#"{"ownerId":"o"}"#);
    let revoked = mk(&mut s, r#"{"ownerId":"o"}"#);
    let expired = mk(&mut s, r#"{"ownerId":"o","ttl":10}"#);
    let inactive = mk(&mut s, r#"{"ownerId":"o","meta":{"ownerSub":"alice"}}"#);
    let rid = s.verify(&revoked, 0).unwrap().id;
    s.revoke("root-a", &rid).unwrap();
    s.disable_account("root-a", "alice").unwrap();
    let ask = |s: &mut CredentialStore, root: &str, key: &str, now| {
        let r = handle(
            s,
            root,
            &req(
                "POST",
                "/v1/keys.verifyKey",
                &[("Authorization", &format!("Bearer {root}"))],
                &format!(r#"{{"key":"{key}"}}"#),
            ),
            now,
        );
        (r.status, r.body)
    };
    let unknown = ask(&mut s, "root-b", "tc_nosuchkey", 100);
    assert_eq!(unknown.1, r#"{"valid":false}"#);
    for (name, key) in [
        ("valid", &valid),
        ("revoked", &revoked),
        ("expired", &expired),
        ("inactive account", &inactive),
    ] {
        assert_eq!(
            ask(&mut s, "root-b", key, 100),
            unknown,
            "{name}: foreign tenant must see the unknown-key answer"
        );
    }
    // the owning tenant still gets the reason
    assert_eq!(
        parse(&ask(&mut s, "root-a", &revoked, 100).1)
            .s("code")
            .as_deref(),
        Some("REVOKED")
    );
    assert_eq!(
        parse(&ask(&mut s, "root-a", &expired, 100).1)
            .s("code")
            .as_deref(),
        Some("EXPIRED")
    );
    assert_eq!(
        parse(&ask(&mut s, "root-a", &inactive, 100).1)
            .s("code")
            .as_deref(),
        Some("ACCOUNT_INACTIVE")
    );
}
