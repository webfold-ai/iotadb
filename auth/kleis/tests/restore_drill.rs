//! The restore drill as tests: simulate restoring the data directory from an older snapshot and prove
//! that the store notices (refuses), that an acknowledged restart is safe (nothing revoked comes back
//! to life, sessions and codes are gone, keys must be re-issued or re-attested), and what remains
//! outside what the anchor can know.

mod common;

use common::*;
use kleis::{
    AdminAction, CreateKeyMeta, CredentialStore, HeadAnchor, KeyCheck, OidcCode, StoreError,
    StoreOptions,
};
use std::io;

struct Fixture {
    data: TempDir,
    snap: TempDir,
    anchor_dir: TempDir,
    anchor: std::sync::Arc<kleis::FileAnchor>,
    /// Keys: `old_good` (valid at snapshot and now), `revoked_later` (valid at snapshot, revoked after).
    old_good: String,
    old_good_id: String,
    revoked_later: String,
    revoked_later_id: String,
    snapshot_epoch: u64,
    final_epoch: u64,
    session_after_snapshot: String,
    session_before_snapshot: String,
}

/// 1. run at epoch N and take a snapshot of the data dir ("last night's backup")
/// 2. keep going: revoke a key, close a session, revoke an actor, delete an account, open new things
/// 3. drop the store and overwrite the data dir with the snapshot ("the restore")
fn restored_fixture(label: &str) -> Fixture {
    let data = TempDir::new(&format!("{label}-data"));
    let snap = TempDir::new(&format!("{label}-snap"));
    let anchor_dir = TempDir::new(&format!("{label}-anchor"));
    let anchor = file_anchor(anchor_dir.path());
    let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
    s.create_account("t", "alice", "pw", "", "").unwrap();
    s.create_account("t", "mallory", "pw", "", "").unwrap();
    let good = s.create("t", "alice", "good", None, 0).unwrap();
    let doomed = s.create("t", "alice", "doomed", None, 0).unwrap();
    let session_before = s.open_session("t", "alice", 10_000, 0).unwrap();
    s.add_member("t", "admins", "mallory").unwrap();
    s.rel_write("t", "revoked", "actor", "agent-0").unwrap(); // gives the snapshot a non-zero epoch
    let snapshot_epoch = s.epoch();

    copy_dir(data.path(), snap.path()); // ← the backup

    s.revoke("t", &doomed.id).unwrap();
    s.rel_write("t", "revoked", "actor", "agent-compromised")
        .unwrap();
    s.remove_member("t", "admins", "mallory").unwrap();
    s.delete_account("t", "mallory").unwrap();
    let after = s.open_session("t", "alice", 10_000, 0).unwrap();
    s.close_session(&session_before).unwrap();
    s.oidc_put_code(
        "one-time",
        &OidcCode {
            tenant: "t".into(),
            user: "alice".into(),
            client: "c".into(),
            redirect: "https://x/cb".into(),
            ..Default::default()
        },
        10_000,
    )
    .unwrap();
    let final_epoch = s.epoch();
    assert!(final_epoch > snapshot_epoch);
    assert!(s.verify(&doomed.key, 0).is_none());
    drop(s);

    // the restore: the directory goes back in time, the anchor (separate volume) does not
    std::fs::remove_dir_all(data.path()).unwrap();
    copy_dir(snap.path(), data.path());

    Fixture {
        data,
        snap,
        anchor_dir,
        anchor,
        old_good: good.key,
        old_good_id: good.id,
        revoked_later: doomed.key,
        revoked_later_id: doomed.id,
        snapshot_epoch,
        final_epoch,
        session_after_snapshot: after,
        session_before_snapshot: session_before,
    }
}

#[test]
fn a_restored_snapshot_is_refused() {
    let f = restored_fixture("refuse");
    let e = CredentialStore::open_with(f.data.path(), anchored(&f.anchor))
        .err()
        .expect("rollback must be refused");
    match &e {
        StoreError::RollbackDetected {
            anchor_epoch,
            store_epoch,
        } => {
            assert_eq!(*anchor_epoch, f.final_epoch);
            assert_eq!(*store_epoch, f.snapshot_epoch);
        }
        other => panic!("{other:?}"),
    }
    let msg = e.to_string();
    assert!(
        msg.contains("ROLLBACK DETECTED")
            && msg.contains(&format!("acknowledge_rollback({})", f.final_epoch)),
        "{msg}"
    );
    // as an io::Error (CredentialStore::open's shape) it is PermissionDenied with the typed error inside
    let ioe: io::Error = e.into();
    assert_eq!(ioe.kind(), io::ErrorKind::PermissionDenied);
    // refusing must not have changed the anchor or the restored files
    assert_eq!(f.anchor.latest().unwrap().unwrap().0, f.final_epoch);
}

#[test]
fn without_the_anchor_the_same_restore_silently_resurrects_the_revoked_key() {
    // The control experiment: this is the exact failure the anchor exists for.
    let f = restored_fixture("control");
    let s = CredentialStore::open(f.data.path()).unwrap();
    assert!(
        s.verify(&f.revoked_later, 0).is_some(),
        "an unanchored store happily serves the revoked key again"
    );
    assert!(
        s.verify_session(&f.session_before_snapshot, 1).is_some(),
        "and the closed session"
    );
    assert!(
        s.account("t", "mallory").is_some(),
        "and the deleted account"
    );
}

#[test]
fn acknowledged_rollback_keeps_revoked_keys_dead_and_invalidates_everything_else() {
    let f = restored_fixture("ack");
    let acked = StoreOptions::default()
        .with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>)
        .acknowledge_rollback(f.final_epoch);
    let mut s = CredentialStore::open_with(f.data.path(), acked).unwrap();

    // epoch jumps past everything the anchor saw; the platform generation rose; a record says why
    assert_eq!(s.epoch(), f.final_epoch + 1);
    assert_eq!(s.platform_generation(), 1);
    let ev = s.audit_log().into_iter().last().unwrap();
    assert_eq!(ev.kind, "rolled_back_from");
    assert!(
        ev.detail
            .contains(&format!("anchor_epoch={}", f.final_epoch))
            && ev
                .detail
                .contains(&format!("store_epoch={}", f.snapshot_epoch))
    );
    assert_eq!(
        f.anchor.latest().unwrap(),
        Some((f.final_epoch + 1, s.head_digest())),
        "the new head is published"
    );

    // the key revoked AFTER the snapshot is valid in the restored data, yet must not verify
    assert_eq!(
        s.verify_detailed(&f.revoked_later, 0),
        KeyCheck::Quarantined
    );
    // so is every other pre-restore key: nothing minted before the bump is honoured unseen
    assert_eq!(s.verify_detailed(&f.old_good, 0), KeyCheck::Quarantined);
    let q: Vec<String> = s.quarantined_keys("t").into_iter().map(|k| k.id).collect();
    assert!(q.contains(&f.old_good_id) && q.contains(&f.revoked_later_id));
    // sessions (the closed one that the restore resurrected, and the post-snapshot one) are gone, and codes
    assert!(s.verify_session(&f.session_before_snapshot, 1).is_none());
    assert!(s.verify_session(&f.session_after_snapshot, 1).is_none());
    assert!(s.oidc_take_code("one-time", 1).is_none());
    // accounts created before the bump are quarantined too (a deleted account came back with the restore)
    assert_eq!(
        s.account_state("t", "mallory"),
        kleis::AccountState::Quarantined
    );
    assert!(s.authenticate("t", "mallory", "pw").is_none());
    assert!(s.authenticate("t", "alice", "pw").is_none());
    assert!(s.open_session("t", "alice", 10, 0).is_err());

    // recovery path 1: forced re-issuance — a new key works
    let fresh = s.create("t", "ci-runner", "fresh", None, 0).unwrap();
    assert_eq!(
        s.verify_detailed(&fresh.key, 0).valid().unwrap().epoch,
        s.epoch()
    );
    // recovery path 2: an operator re-attests what they have checked against the system of record
    assert!(
        s.reattest_key(&AdminAction::new("", ""), "t", &f.old_good_id)
            .is_err(),
        "named admin required"
    );
    let e0 = s.epoch();
    s.reattest_key(
        &AdminAction::new("ops@x", "verified against portal DB"),
        "t",
        &f.old_good_id,
    )
    .unwrap();
    assert!(s.epoch() > e0);
    assert_eq!(
        s.verify_detailed(&f.old_good, 0),
        KeyCheck::AccountInactive(kleis::AccountState::Quarantined),
        "a re-attested key still needs its owning account re-attested"
    );
    s.reattest_account(&AdminAction::new("ops@x", "alice is fine"), "t", "alice")
        .unwrap();
    assert!(s.verify(&f.old_good, 0).is_some());
    assert!(
        s.verify(&f.revoked_later, 0).is_none(),
        "the revoked key was NOT re-attested and stays dead"
    );
    // a key the operator knows is revoked in the system of record: they revoke it for real, after which it cannot be re-attested
    s.revoke("t", &f.revoked_later_id).unwrap();
    assert_eq!(
        s.reattest_key(&AdminAction::new("ops@x", "oops"), "t", &f.revoked_later_id)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(s.authenticate("t", "alice", "pw").is_some());
    assert!(s
        .reattest_account(&AdminAction::new("ops@x", "x"), "t", "nobody")
        .is_err());
    assert_eq!(s.verify(&f.old_good, 0).unwrap().owner_sub, "alice");
    let final_epoch = s.epoch();
    drop(s);

    // restarting WITHOUT the flag works (the anchor is no longer ahead) and the state sticks
    let s = CredentialStore::open_with(
        f.data.path(),
        StoreOptions::default().with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>),
    )
    .unwrap();
    assert_eq!(s.epoch(), final_epoch);
    assert!(s.verify(&f.old_good, 0).is_some() && s.verify(&f.revoked_later, 0).is_none());
    // and restarting WITH the (now stale) flag is harmless
    drop(s);
    let flagged = StoreOptions::default()
        .with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>)
        .acknowledge_rollback(f.final_epoch);
    let s = CredentialStore::open_with(f.data.path(), flagged).unwrap();
    assert_eq!(
        s.epoch(),
        final_epoch,
        "an ack that is no longer needed does nothing"
    );
    assert_eq!(s.platform_generation(), 1);
}

#[test]
fn the_acknowledgement_must_name_the_epoch_the_operator_was_shown() {
    let f = restored_fixture("wrongack");
    for wrong in [0, f.snapshot_epoch, f.final_epoch - 1, f.final_epoch + 1] {
        let o = StoreOptions::default()
            .with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>)
            .acknowledge_rollback(wrong);
        let e = CredentialStore::open_with(f.data.path(), o).err().unwrap();
        assert!(
            matches!(e, StoreError::RollbackAckMismatch { given, required } if given == wrong && required == f.final_epoch),
            "{e}"
        );
    }
    // nothing was changed by the refusals
    let o = StoreOptions::default().with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>);
    assert!(matches!(
        CredentialStore::open_with(f.data.path(), o).err().unwrap(),
        StoreError::RollbackDetected { .. }
    ));
}

#[test]
fn a_crash_between_the_bump_and_the_session_wipe_still_ends_with_no_live_sessions() {
    let f = restored_fixture("crash");
    // run the acknowledged open, then put the "wipe pending" marker back and re-add a session record
    // as if the process had died after the bump but before the deletion
    let o =
        || StoreOptions::default().with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>);
    drop(
        CredentialStore::open_with(f.data.path(), o().acknowledge_rollback(f.final_epoch)).unwrap(),
    );
    {
        let mut meta = kleis::kvlog::Kvlog::open(f.data.path(), "meta").unwrap();
        meta.set("pending_invalidate", "1").unwrap();
        let mut sess = kleis::kvlog::Kvlog::open(f.data.path(), "sessions").unwrap();
        sess.set("atok:leftover", "t|alice|99999").unwrap();
    }
    let s = CredentialStore::open_with(f.data.path(), o()).unwrap();
    assert!(s.oidc_get_access("leftover", 1).is_none());
    let _ = s;
    let sess = kleis::kvlog::Kvlog::open(f.data.path(), "sessions").unwrap();
    assert_eq!(
        sess.keys().count(),
        0,
        "the interrupted wipe was completed at open"
    );
}

#[test]
fn restoring_only_some_files_is_detected_as_a_log_regression() {
    let data = TempDir::new("partial-data");
    let snap = TempDir::new("partial-snap");
    let a = TempDir::new("partial-anchor");
    let anchor = file_anchor(a.path());
    let (key, id);
    {
        let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
        s.create("t", "o", "padding", None, 0).unwrap();
        s.rel_write("t", "revoked", "actor", "x").unwrap();
        copy_dir(data.path(), snap.path());
        let nk = s.create("t", "o", "late", None, 0).unwrap();
        key = nk.key;
        id = nk.id;
        s.revoke("t", &id).unwrap();
    }
    // an operator "restores" keys.kvlog from the old backup but leaves the rest (incl. meta + anchor) alone
    std::fs::copy(snap.join("keys.kvlog"), data.join("keys.kvlog")).unwrap();
    let e = CredentialStore::open_with(data.path(), anchored(&anchor))
        .err()
        .unwrap();
    let ack = match &e {
        StoreError::LogRegression {
            log,
            acknowledge_with,
            ..
        } => {
            assert_eq!(log, "keys");
            *acknowledge_with
        }
        other => panic!("{other:?}"),
    };
    // acknowledging puts the store in the safe state
    let s = CredentialStore::open_with(data.path(), anchored(&anchor).acknowledge_rollback(ack))
        .unwrap();
    assert_eq!(s.platform_generation(), 1);
    assert!(s.verify(&key, 0).is_none());
}

#[test]
fn a_wiped_data_directory_with_a_live_anchor_is_a_rollback_too() {
    let data = TempDir::new("wiped");
    let a = TempDir::new("wiped-anchor");
    let anchor = file_anchor(a.path());
    {
        let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
        let k = s.create("t", "o", "k", None, 0).unwrap();
        s.revoke("t", &k.id).unwrap();
    }
    std::fs::remove_dir_all(data.path()).unwrap();
    let e = CredentialStore::open_with(data.path(), anchored(&anchor))
        .err()
        .unwrap();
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
}

#[test]
fn an_anchor_stored_inside_the_data_directory_is_rewound_by_the_restore_and_is_refused_up_front() {
    let data = TempDir::new("inside");
    assert!(kleis::FileAnchor::outside_of(data.path(), data.join("anchor")).is_err());
    assert!(kleis::FileAnchor::outside_of(data.path(), data.join("sub/dir/anchor")).is_err());
    // and the failure it prevents: an in-dir anchor goes back in time with the snapshot, so no rollback is seen
    let snap = TempDir::new("inside-snap");
    let anchor = std::sync::Arc::new(kleis::FileAnchor::new(data.join("anchor")));
    let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
    let k = s.create("t", "o", "k", None, 0).unwrap();
    copy_dir(data.path(), snap.path());
    s.revoke("t", &k.id).unwrap();
    drop(s);
    std::fs::remove_dir_all(data.path()).unwrap();
    copy_dir(snap.path(), data.path());
    let s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
    assert!(
        s.verify(&k.key, 0).is_some(),
        "demonstrates WHY the anchor must be on separate storage"
    );
}

#[test]
fn what_a_restore_loses_that_the_anchor_cannot_return_is_documented_by_this_test() {
    // The anchor holds (epoch, digest) only. After an acknowledged rollback, monotone tuples that the
    // snapshot did not yet contain (here: revoked#actor @ agent-compromised) are simply absent, and the
    // store cannot tell. This is the precise limit; the operator must re-apply revocations from the
    // system of record, which is why every key/account/session is forced through re-issuance.
    let f = restored_fixture("limit");
    let o = StoreOptions::default()
        .with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>)
        .acknowledge_rollback(f.final_epoch);
    let mut s = CredentialStore::open_with(f.data.path(), o).unwrap();
    assert!(
        !s.rel_check("t", "revoked", "actor", "agent-compromised"),
        "NOT recoverable from the store or the anchor"
    );
    assert!(s.rel_check("t", "revoked", "actor", "agent-0"));
    s.rel_write("t", "revoked", "actor", "agent-compromised")
        .unwrap(); // re-applied by the operator
    assert!(s.rel_check("t", "revoked", "actor", "agent-compromised"));
    // the keys of a quarantined generation cannot be used to mint anything new either
    assert!(
        s.create_with_meta(
            "t",
            "o",
            "x",
            None,
            0,
            CreateKeyMeta {
                owner_sub: "alice".into(),
                account_bound: true,
                ..Default::default()
            }
        )
        .is_err(),
        "alice is quarantined"
    );
    let _ = (&f.snap, &f.anchor_dir, &f.revoked_later_id);
}

// ── crash safety of the acknowledged rollback itself ───────────────────────────────────────────────

struct FlakyAnchor {
    inner: kleis::FileAnchor,
    fail: std::sync::atomic::AtomicBool,
}
impl HeadAnchor for FlakyAnchor {
    fn publish(&self, epoch: u64, digest: [u8; 32]) -> io::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("anchor volume unavailable"));
        }
        self.inner.publish(epoch, digest)
    }
    fn latest(&self) -> io::Result<Option<(u64, [u8; 32])>> {
        self.inner.latest()
    }
}

#[test]
fn a_failed_publish_after_the_acknowledged_bump_does_not_brick_the_store() {
    // The store commits the bump (epoch = anchor+1), wipes sessions, then fails to publish. The anchor
    // still holds the pre-rollback head, which the store has no ancestor for: it must be recognised as
    // the head the bump adopted, not as a divergence, and be republished.
    let f = restored_fixture("pubfail");
    let flaky = std::sync::Arc::new(FlakyAnchor {
        inner: kleis::FileAnchor::new(f.anchor_dir.join("anchor")),
        fail: std::sync::atomic::AtomicBool::new(true),
    });
    let o = |a: &std::sync::Arc<FlakyAnchor>| {
        StoreOptions::default().with_anchor(a.clone() as std::sync::Arc<dyn HeadAnchor>)
    };
    let s =
        CredentialStore::open_with(f.data.path(), o(&flaky).acknowledge_rollback(f.final_epoch))
            .unwrap();
    assert!(
        s.anchor_stale(),
        "best effort: opened, with the gauge raised"
    );
    assert_eq!(s.epoch(), f.final_epoch + 1);
    assert_eq!(
        f.anchor.latest().unwrap().unwrap().0,
        f.final_epoch,
        "the anchor really was left behind"
    );
    drop(s);
    // the next start (anchor reachable again, NO acknowledgement flag) opens and catches the anchor up
    flaky.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let s = CredentialStore::open_with(f.data.path(), o(&flaky))
        .expect("must not be AnchorDiverged forever");
    assert_eq!(s.epoch(), f.final_epoch + 1);
    assert!(!s.anchor_stale());
    assert_eq!(
        f.anchor.latest().unwrap(),
        Some((f.final_epoch + 1, s.head_digest()))
    );
    assert_eq!(s.verify_detailed(&f.old_good, 0), KeyCheck::Quarantined);
    assert!(s.verify_session(&f.session_after_snapshot, 1).is_none());
}

#[test]
fn a_crash_torn_anywhere_inside_the_acknowledged_bump_still_ends_safe() {
    let f = restored_fixture("tearack");
    let pre = TempDir::new("tearack-pre");
    let pre_anchor = TempDir::new("tearack-pre-anchor");
    copy_dir(f.data.path(), pre.path());
    copy_dir(f.anchor_dir.path(), pre_anchor.path());
    let meta_before = std::fs::read(pre.join("meta.kvlog")).unwrap();

    // one reference run to learn the bytes the bump appends to meta.kvlog
    let full = {
        let (d, a) = (TempDir::new("tearack-ref"), TempDir::new("tearack-ref-a"));
        copy_dir(pre.path(), d.path());
        copy_dir(pre_anchor.path(), a.path());
        let an = file_anchor(a.path());
        drop(
            CredentialStore::open_with(d.path(), anchored(&an).acknowledge_rollback(f.final_epoch))
                .unwrap(),
        );
        std::fs::read(d.join("meta.kvlog")).unwrap()
    };
    assert!(full.starts_with(&meta_before));
    // the very last record (pending_invalidate=0) is written only after the sessions are wiped, so a
    // cut beyond its start would need the wiped sessions file too; stop just before it
    let last_record = b"S\tpending_invalidate\t0\n";
    assert!(full.ends_with(last_record));
    let max_cut = full.len() - last_record.len();
    let mut cases = 0;
    for cut in meta_before.len()..=max_cut {
        let (d, a) = (TempDir::new("tearack-it"), TempDir::new("tearack-it-a"));
        copy_dir(pre.path(), d.path());
        copy_dir(pre_anchor.path(), a.path());
        std::fs::write(d.join("meta.kvlog"), &full[..cut]).unwrap();
        let an = file_anchor(a.path());
        let s = CredentialStore::open_with(
            d.path(),
            anchored(&an)
                .repairing()
                .acknowledge_rollback(f.final_epoch),
        )
        .unwrap_or_else(|e| panic!("cut {cut}: {e}"));
        assert_eq!(s.epoch(), f.final_epoch + 1, "cut {cut}");
        assert_eq!(s.platform_generation(), 1, "cut {cut}");
        assert!(
            s.verify_session(&f.session_after_snapshot, 1).is_none(),
            "cut {cut}: sessions wiped"
        );
        assert_eq!(
            s.verify_detailed(&f.old_good, 0),
            KeyCheck::Quarantined,
            "cut {cut}"
        );
        assert_eq!(
            an.latest().unwrap(),
            Some((f.final_epoch + 1, s.head_digest())),
            "cut {cut}"
        );
        drop(s);
        // the session RECORDS are gone (not merely unverifiable because their accounts are quarantined)
        assert_eq!(
            kleis::kvlog::Kvlog::open(d.path(), "sessions")
                .unwrap()
                .keys()
                .count(),
            0,
            "cut {cut}: session records"
        );
        CredentialStore::open_with(d.path(), anchored(&an))
            .unwrap_or_else(|e| panic!("cut {cut}: plain reopen: {e}"));
        cases += 1;
    }
    assert!(cases > 100, "{cases} cut points");
}

#[test]
fn a_foreign_tenants_view_of_a_quarantined_key_is_the_unknown_key_answer() {
    use kleis::wire::Request;
    let f = restored_fixture("foreign-q");
    let o = StoreOptions::default()
        .with_anchor(f.anchor.clone() as std::sync::Arc<dyn HeadAnchor>)
        .acknowledge_rollback(f.final_epoch);
    let mut s = CredentialStore::open_with(f.data.path(), o).unwrap();
    let ask = |s: &mut CredentialStore, root: &str, key: &str| {
        let r = handle(
            s,
            root,
            &Request {
                method: "POST".into(),
                path: "/v1/keys.verifyKey".into(),
                headers: vec![("Authorization".into(), format!("Bearer {root}"))],
                body: format!(r#"{{"key":"{key}"}}"#),
            },
            0,
        );
        (r.status, r.body)
    };
    // the fixture's keys live in tenant "t" (which is also its wire root)
    assert!(ask(&mut s, "t", &f.old_good).1.contains("QUARANTINED"));
    assert_eq!(
        ask(&mut s, "other", &f.old_good),
        ask(&mut s, "other", "tc_nosuchkey")
    );
}

// ── restoring ONE log to just before the latest security mutation ──────────────────────────────────
//
// The epoch event is journaled BEFORE the mutation, so the log lengths it records are the lengths
// from before the mutation. Restoring only the mutated log from immediately before it therefore
// satisfied the old regression check exactly, while the (unrewound) metadata and anchor still
// matched: the successful revocation was silently undone. The mutation's completion is now recorded
// too (`applied`), so such a partial restore is a log regression like any other.

/// What each mutation needs to know about the prepared store.
struct Ids {
    key_id: String,
    session: String,
}

/// `(label, the one log file that is restored, the mutation)`.
#[allow(clippy::type_complexity)]
fn mutations() -> Vec<(&'static str, &'static str, fn(&mut CredentialStore, &Ids))> {
    vec![
        ("key revocation", "keys.kvlog", |s, i| {
            assert!(s.revoke("t", &i.key_id).unwrap());
        }),
        ("session close", "sessions.kvlog", |s, i| {
            s.close_session(&i.session).unwrap();
        }),
        ("monotone tuple write", "rel.kvlog", |s, _| {
            s.rel_write("t", "revoked", "actor", "agent-9").unwrap();
        }),
        ("tuple delete", "rel.kvlog", |s, _| {
            s.rel_delete("t", "doc:1", "viewer", "user:alice").unwrap();
        }),
        ("account disable", "accounts.kvlog", |s, _| {
            assert!(s.disable_account("t", "alice").unwrap());
        }),
        ("account delete", "accounts.kvlog", |s, _| {
            s.delete_account("t", "alice").unwrap();
        }),
    ]
}

fn prepared(s: &mut CredentialStore) -> Ids {
    s.create_account("t", "alice", "pw", "", "").unwrap();
    let k = s.create("t", "alice", "k", None, 0).unwrap();
    s.rel_write("t", "doc:1", "viewer", "user:alice").unwrap();
    let session = s.open_session("t", "alice", 10_000, 0).unwrap();
    Ids {
        key_id: k.id,
        session,
    }
}

#[test]
fn restoring_only_the_mutated_log_from_just_before_each_security_mutation_is_refused() {
    for (label, file, op) in mutations() {
        let data = TempDir::new("one-log-data");
        let a = TempDir::new("one-log-anchor");
        let anchor = file_anchor(a.path());
        let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
        let ids = prepared(&mut s);
        let before = std::fs::read(data.join(file)).unwrap();
        op(&mut s, &ids);
        let epoch = s.epoch();
        assert!(epoch >= 1, "{label}");
        drop(s);
        assert!(
            std::fs::read(data.join(file)).unwrap().len() > before.len(),
            "{label}"
        );
        // the partial restore: only that one log goes back; metadata and anchor stay current
        std::fs::write(data.join(file), &before).unwrap();
        let e = CredentialStore::open_with(data.path(), anchored(&anchor))
            .err()
            .unwrap_or_else(|| panic!("{label}: the undone mutation was silently accepted"));
        match &e {
            StoreError::LogRegression {
                log,
                acknowledge_with,
                ..
            } => {
                assert_eq!(format!("{log}.kvlog"), file, "{label}");
                assert_eq!(*acknowledge_with, epoch, "{label}");
            }
            other => panic!("{label}: {other:?}"),
        }
    }
}

/// The byte offset just after the `ev:{epoch}` record in a `meta.kvlog` image.
fn end_of_event_record(meta: &[u8], epoch: u64) -> usize {
    let needle = format!("S\tev:{epoch:020}\t");
    let at = meta
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .expect("event record present");
    at + meta[at..].iter().position(|b| *b == b'\n').unwrap() + 1
}

#[test]
fn a_snapshot_taken_between_publishing_the_event_and_applying_the_revocation_cannot_undo_it() {
    let data = TempDir::new("window-data");
    let pre = TempDir::new("window-pre");
    let a = TempDir::new("window-anchor");
    let anchor = file_anchor(a.path());
    let mut s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
    let ids = prepared(&mut s);
    let key = s.create("t", "alice", "victim", None, 0).unwrap();
    copy_dir(data.path(), pre.path());
    assert!(s.revoke("t", &key.id).unwrap());
    let epoch = s.epoch();
    drop(s);
    let _ = ids;

    // A crash-consistent snapshot taken after the event record (and its anchor publish) became
    // durable but before the key record changed: every log as of `pre`, the metadata up to and
    // including the event.
    let meta = std::fs::read(data.join("meta.kvlog")).unwrap();
    let cut = end_of_event_record(&meta, epoch);
    std::fs::remove_dir_all(data.path()).unwrap();
    copy_dir(pre.path(), data.path());
    std::fs::write(data.join("meta.kvlog"), &meta[..cut]).unwrap();

    // The anchor (epoch == this event's) is retained: this is exactly what a crash at that instant
    // would have left, so the store recovers FORWARD by replaying the journaled revocation.
    let mut s = CredentialStore::open_with(data.path(), anchored(&anchor))
        .expect("the window state is a legitimate crash state and opens");
    assert!(
        s.verify(&key.key, 0).is_none(),
        "the successful revocation was undone by restoring a window snapshot"
    );
    assert!(s.revoke("t", &key.id).unwrap());
    drop(s);
    // …and the recovered store is stable
    let s = CredentialStore::open_with(data.path(), anchored(&anchor)).unwrap();
    assert!(s.verify(&key.key, 0).is_none());
}
