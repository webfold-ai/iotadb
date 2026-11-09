//! The restore drill, runnable: `cargo run --example kleis-restore-drill`.
//!
//! Plays the disaster end to end against throw-away directories and asserts every step, so it doubles
//! as a smoke test of a build:
//!   1. run a store with its head anchor on a SEPARATE directory (stands in for a separate volume);
//!   2. take a "backup" of the data directory;
//!   3. keep going — revoke a key — then "restore" the backup over the data directory;
//!   4. show the unanchored store serving the revoked key again, and the anchored one REFUSING;
//!   5. acknowledge the rollback and show the safe state (sessions gone, keys quarantined);
//!   6. recover: re-issue a key, re-attest what the operator verified.
//!
//! See the README, "Backup, restore and rollback", for the real procedure.

use kleis::{
    AdminAction, CredentialStore, FileAnchor, HeadAnchor, KeyCheck, StoreError, StoreOptions,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mkdir");
    for e in std::fs::read_dir(src).expect("readdir").flatten() {
        let to = dst.join(e.file_name());
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), &to).expect("copy");
        }
    }
}

fn step(n: u32, what: &str) {
    println!("\n[{n}] {what}");
}

fn main() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("kleis-restore-drill-{}", std::process::id()));
    let (data, backup, anchor_dir) = (
        root.join("data"),
        root.join("backup"),
        root.join("anchor-volume"),
    );
    let _ = std::fs::remove_dir_all(&root);
    let anchor: Arc<dyn HeadAnchor> = Arc::new(
        FileAnchor::outside_of(&data, anchor_dir.join("anchor")).expect("anchor placement"),
    );
    let opts = || StoreOptions::default().with_anchor(anchor.clone());

    step(
        1,
        "run: mint two keys, a session; anchor on a separate volume",
    );
    let mut s = CredentialStore::open_with(&data, opts()).expect("open");
    s.create_account("acme", "alice", "pw", "", "")
        .expect("account");
    let good = s.create("acme", "alice", "good", None, 0).expect("key");
    let doomed = s.create("acme", "alice", "doomed", None, 0).expect("key");
    let session = s.open_session("acme", "alice", 3600, 0).expect("session");
    s.rel_write("acme", "revoked", "actor", "agent-0")
        .expect("revoke actor");
    println!("    epoch {}", s.epoch());

    step(2, "BACKUP: copy the data directory (all files, together)");
    copy_dir(&data, &backup);

    step(3, "keep running: revoke `doomed`, close the session");
    s.revoke("acme", &doomed.id).expect("revoke");
    s.close_session(&session).expect("close");
    let epoch_before_disaster = s.epoch();
    println!(
        "    epoch {epoch_before_disaster}; doomed verifies: {}",
        s.verify(&doomed.key, 0).is_some()
    );
    drop(s);

    step(
        4,
        "DISASTER: restore the backup over the data directory (anchor volume is untouched)",
    );
    std::fs::remove_dir_all(&data).expect("rm");
    copy_dir(&backup, &data);
    {
        let unanchored = CredentialStore::open(&data).expect("open without anchor");
        println!(
            "    WITHOUT an anchor the store serves the revoked key again: {}",
            unanchored.verify(&doomed.key, 0).is_some()
        );
        assert!(unanchored.verify(&doomed.key, 0).is_some());
    }
    let refused = CredentialStore::open_with(&data, opts())
        .err()
        .expect("must refuse");
    println!("    WITH the anchor: {refused}");
    assert!(
        matches!(refused, StoreError::RollbackDetected { anchor_epoch, .. } if anchor_epoch == epoch_before_disaster)
    );

    step(
        5,
        "ACKNOWLEDGE the rollback (the operator read the epoch from the refusal)",
    );
    let mut s =
        CredentialStore::open_with(&data, opts().acknowledge_rollback(epoch_before_disaster))
            .expect("ack open");
    println!(
        "    epoch {} (platform generation {})",
        s.epoch(),
        s.platform_generation()
    );
    assert_eq!(s.verify_detailed(&doomed.key, 0), KeyCheck::Quarantined);
    assert!(s.verify_session(&session, 1).is_none());
    println!(
        "    revoked key: {:?}; old session: dead; every pre-restore key and account: quarantined",
        s.verify_detailed(&doomed.key, 0).code()
    );

    step(
        6,
        "RECOVER: re-attest what was checked against the system of record; re-issue the rest",
    );
    let admin = AdminAction::new("ops@acme.example", "checked against portal DB, drill");
    s.reattest_account(&admin, "acme", "alice")
        .expect("account");
    s.reattest_key(&admin, "acme", &good.id).expect("key");
    assert!(s.verify(&good.key, 0).is_some());
    assert!(s.verify(&doomed.key, 0).is_none());
    s.rel_write("acme", "revoked", "actor", "agent-compromised")
        .expect("re-apply revocation from the system of record");
    println!(
        "    good key valid again; doomed stays dead; epoch {}",
        s.epoch()
    );
    println!("\ndrill passed");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
