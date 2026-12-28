use iotadb::root_transaction::RootCommitError;
use iotadb::trace_sink::{
    tracenode_ref, TraceField, TraceNodeRecord, TraceSinkError, TraceTransactionError,
};
use iotadb::{load_from_dir, seal_to_dir, Lorelake};

fn node(id: &str, session: &str) -> TraceNodeRecord {
    TraceNodeRecord {
        id: id.into(),
        session_id: session.into(),
        kind: "evidence".into(),
        content: "synthetic 測試".into(),
        parent_id: None,
        temporal_range: (100, 200),
        source_refs: vec![],
        actor: "agent".into(),
        status: "active".into(),
        confidence: "asserted".into(),
        tool_name: None,
        tool_call_id: None,
        branch_scope: None,
        causal_links: vec![],
        artifact_links: vec![],
        provenance_hash: "fixture".into(),
    }
}

#[test]
fn staged_trace_matches_native_commit_and_queries_after_restart() {
    let mut lake = Lorelake::new(32, 64, 128);
    let mut legacy = Lorelake::new(32, 64, 128);
    let n = node("node", "a:b");
    let counts = lake.storage_counts();
    let tx = lake
        .begin_tracenode_transaction("a:b", "node")
        .unwrap()
        .stage(&n)
        .unwrap();
    assert_eq!(lake.storage_counts(), counts);
    assert_eq!(lake.resolve_tracenode("a:b", "node"), None);
    let h = tx.commit(&mut lake).unwrap();
    assert_eq!(legacy.commit_tracenode(&n).unwrap(), h);
    assert_eq!(lake.artifact(&h), legacy.artifact(&h));
    let mut next = n.clone();
    next.status = "verified".into();
    next.temporal_range = (300, 400);
    let newer = lake
        .begin_tracenode_transaction("a:b", "node")
        .unwrap()
        .stage(&next)
        .unwrap()
        .commit(&mut lake)
        .unwrap();
    assert_eq!(legacy.commit_tracenode(&next).unwrap(), newer);
    assert_eq!(lake.artifact(&newer), legacy.artifact(&newer));
    assert_eq!(lake.get_version(&newer).unwrap().parent(), Some(&h));
    let dir = tempfile::tempdir().unwrap();
    seal_to_dir(&lake, dir.path()).unwrap();
    let mut loaded = load_from_dir(32, 64, 128, dir.path()).unwrap().unwrap();
    assert_eq!(loaded.resolve_tracenode("a:b", "node"), Some(next.clone()));
    assert_eq!(
        loaded.tracenode_ids_where("a:b", TraceField::Status, "verified"),
        vec!["node"]
    );
    assert_eq!(
        loaded.tracenode_ids_in_window("a:b", 350, 350),
        vec!["node"]
    );
    assert!(loaded.tracenode_ids_in_window("a:b", 150, 150).is_empty());
    assert_eq!(loaded.artifact(&h), legacy.artifact(&h));
    let counts = loaded.storage_counts();
    assert_eq!(
        loaded
            .begin_tracenode_transaction("a:b", "node")
            .unwrap()
            .stage(&next)
            .unwrap()
            .commit(&mut loaded)
            .unwrap(),
        newer
    );
    assert_eq!(loaded.storage_counts(), counts);
}
#[test]
fn stale_same_payload_conflicts_and_rollback_no_objects() {
    let mut lake = Lorelake::new(32, 64, 128);
    let n = node("x", "s");
    let first = lake
        .begin_tracenode_transaction("s", "x")
        .unwrap()
        .stage(&n)
        .unwrap();
    let second = lake
        .begin_tracenode_transaction("s", "x")
        .unwrap()
        .stage(&n)
        .unwrap();
    let h = first.commit(&mut lake).unwrap();
    let counts = lake.storage_counts();
    assert_eq!(
        second.commit(&mut lake),
        Err(TraceTransactionError::Root(RootCommitError::Conflict {
            expected: None,
            actual: Some(h.clone())
        }))
    );
    let mut changed = n.clone();
    changed.content = "discard".into();
    lake.begin_tracenode_transaction("s", "x")
        .unwrap()
        .stage(&changed)
        .unwrap()
        .rollback();
    assert_eq!(lake.storage_counts(), counts);
    assert_eq!(lake.resolve_tracenode("s", "x"), Some(n));
    let pending = lake
        .begin_tracenode_transaction("s", "x")
        .unwrap()
        .stage(&changed)
        .unwrap();
    lake.delete_ref(&tracenode_ref("s", "x"));
    let counts = lake.storage_counts();
    assert_eq!(
        pending.commit(&mut lake),
        Err(TraceTransactionError::Root(RootCommitError::Conflict {
            expected: Some(h),
            actual: None
        }))
    );
    assert_eq!(lake.storage_counts(), counts);
}
#[test]
fn invalid_identity_time_and_missing_index_are_not_false_replays() {
    let mut lake = Lorelake::new(32, 64, 128);
    let n = node("x", "s");
    let counts = lake.storage_counts();
    assert!(matches!(
        lake.begin_tracenode_transaction("", "x"),
        Err(TraceTransactionError::InvalidRecord(
            TraceSinkError::EmptySession
        ))
    ));
    assert!(matches!(
        lake.begin_tracenode_transaction("other", "x")
            .unwrap()
            .stage(&n),
        Err(TraceTransactionError::IdentityMismatch)
    ));
    let mut bad = n.clone();
    bad.temporal_range = (-1, 0);
    assert!(matches!(
        lake.begin_tracenode_transaction("s", "x")
            .unwrap()
            .stage(&bad),
        Err(TraceTransactionError::InvalidRecord(
            TraceSinkError::NegativeTime(-1)
        ))
    ));
    assert_eq!(lake.storage_counts(), counts);
    // A payload-only prior version is legal generic storage but incomplete trace indexing.
    let bare = lake.commit(&tracenode_ref("s", "x"), &n.to_bytes());
    let h = lake
        .begin_tracenode_transaction("s", "x")
        .unwrap()
        .stage(&n)
        .unwrap()
        .commit(&mut lake)
        .unwrap();
    assert_ne!(h, bare);
    assert_eq!(lake.get_version(&h).unwrap().toc.len(), 2);
    assert_eq!(
        lake.tracenode_ids_where("s", TraceField::Status, "active"),
        vec!["x"]
    );
}
