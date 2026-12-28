use iotadb::partition::PartitionStats;
use iotadb::{
    load_from_dir, root_transaction::RootCommitError, seal_to_dir, IndexInput, IndexKind,
    IndexSegment, Lorelake, Version,
};

fn time_bytes(times: &[u64]) -> Vec<u8> {
    times.iter().flat_map(|v| v.to_le_bytes()).collect()
}
fn fixture() -> (Lorelake, String, Vec<u8>) {
    let mut lake = Lorelake::new(32, 64, 128);
    let data = vec![b'a'; 384];
    let time = time_bytes(&[10, 11]);
    let root = lake.commit_indexed("table", &data, &[IndexInput::time(&time, &[10, 11])]);
    (lake, root, data)
}

#[test]
fn overlapping_working_sets_conflict_before_any_store_mutation() {
    let (mut lake, root, data) = fixture();
    let before = lake.storage_counts();
    let first = lake.begin_root_transaction("table");
    let second = lake.begin_root_transaction("table");
    assert_eq!(first.expected_root(), Some(root.as_str()));
    assert_eq!(second.expected_root(), Some(root.as_str()));
    let delta = vec![b'b'; 64];
    let time = time_bytes(&[12]);
    let index = [IndexInput::time(&time, &[12])];
    let a = first.stage_append(&delta, &index);
    let b = second.stage_replace(b"stale replacement", &[]);
    assert_eq!(lake.storage_counts(), before);
    assert_eq!(lake.resolve_ref("table"), Some(root.clone()));
    assert_eq!(lake.checkout(&root), Some(data.clone()));
    let receipt = a.commit(&mut lake).unwrap();
    assert_eq!(receipt.previous, Some(root.clone()));
    let final_root = receipt.version;
    let post = lake.storage_counts();
    assert_eq!(
        b.commit(&mut lake),
        Err(RootCommitError::Conflict {
            expected: Some(root.clone()),
            actual: Some(final_root.clone())
        })
    );
    assert_eq!(lake.storage_counts(), post);
    assert_eq!(lake.resolve_ref("table"), Some(final_root.clone()));
    let mut want = data.clone();
    want.extend_from_slice(&delta);
    assert_eq!(lake.checkout(&final_root), Some(want));
    assert_eq!(lake.checkout(&root), Some(data));
    let latest = lake.get_version(&final_root).unwrap();
    let initial = lake.get_version(&root).unwrap();
    assert_eq!(latest.parent(), Some(&root));
    assert!(latest.chunk_hashes.starts_with(&initial.chunk_hashes));
    assert_eq!(latest.toc[0].hash, initial.toc[0].hash);
    assert_eq!(latest.toc[0].offset, latest.total_bytes);
    assert_eq!(
        lake.read_segment_bytes(&final_root, 0),
        lake.read_segment_bytes(&root, 0)
    );
    // The transaction's streaming delta is exactly the existing native append primitive.
    let (mut legacy, base, _) = fixture();
    assert_eq!(base, root);
    assert_eq!(
        legacy.append_indexed("table", &delta, &index),
        Some(final_root)
    );
    assert_eq!(legacy.storage_counts(), lake.storage_counts());
}

#[test]
fn rollback_and_absent_or_deleted_root_never_create_objects() {
    let (mut lake, root, _) = fixture();
    let before = lake.storage_counts();
    lake.begin_root_transaction("table")
        .stage_replace(b"discard me", &[])
        .rollback();
    lake.begin_root_transaction("empty").rollback();
    assert_eq!(lake.storage_counts(), before);
    assert_eq!(lake.resolve_ref("table"), Some(root.clone()));
    assert_eq!(
        lake.begin_root_transaction("empty")
            .stage_append(b"delta", &[])
            .commit(&mut lake),
        Err(RootCommitError::NoBase)
    );
    assert_eq!(lake.storage_counts(), before);
    let stale = lake
        .begin_root_transaction("table")
        .stage_append(b"stale", &[]);
    assert!(lake.delete_ref("table"));
    let after_delete = lake.storage_counts();
    assert_eq!(
        stale.commit(&mut lake),
        Err(RootCommitError::Conflict {
            expected: Some(root),
            actual: None
        })
    );
    assert_eq!(lake.storage_counts(), after_delete);
    let stale = lake
        .begin_root_transaction("new")
        .stage_replace(b"stale create", &[]);
    let competing = lake.commit("new", b"actual create");
    let counts = lake.storage_counts();
    assert_eq!(
        stale.commit(&mut lake),
        Err(RootCommitError::Conflict {
            expected: None,
            actual: Some(competing)
        })
    );
    assert_eq!(lake.storage_counts(), counts);
}

#[test]
fn root_commit_and_rollback_are_restored_by_existing_snapshot_boundary() {
    let (mut lake, root, data) = fixture();
    let dir = tempfile::tempdir().unwrap();
    seal_to_dir(&lake, dir.path()).unwrap();
    let previous = lake.artifact(&root).unwrap();
    let pending = lake
        .begin_root_transaction("table")
        .stage_replace(b"never published", &[]);
    // Stage is not a hidden ref or a new object, even if a seal happens before rollback.
    seal_to_dir(&lake, dir.path()).unwrap();
    let restored = load_from_dir(32, 64, 128, dir.path()).unwrap().unwrap();
    assert_eq!(restored.resolve_ref("table"), Some(root.clone()));
    assert_eq!(restored.artifact(&root), Some(previous.clone()));
    pending.rollback();
    let delta = vec![b'c'; 64];
    let time = time_bytes(&[13]);
    let indexes = [IndexInput::time(&time, &[13])];
    let receipt = lake
        .begin_root_transaction("table")
        .stage_append(&delta, &indexes)
        .commit(&mut lake)
        .unwrap();
    seal_to_dir(&lake, dir.path()).unwrap();
    let restored = load_from_dir(32, 64, 128, dir.path()).unwrap().unwrap();
    assert_eq!(restored.resolve_ref("table"), Some(receipt.version.clone()));
    assert_eq!(restored.artifact(&root), Some(previous));
    let mut want = data;
    want.extend_from_slice(&delta);
    assert_eq!(restored.checkout(&receipt.version), Some(want));
    assert_eq!(restored.read_segment_bytes(&receipt.version, 1), Some(time));
}

#[test]
fn missing_co_located_index_or_overflow_refuses_before_publish() {
    let mut lake = Lorelake::new(32, 64, 128);
    let hash = lake.put_chunk(b"local fixture");
    let broken = Version {
        chunk_hashes: vec![hash.clone()],
        parents: vec![],
        total_bytes: 13,
        toc: vec![IndexSegment {
            kind: IndexKind::Time,
            hash: "0".repeat(64),
            offset: 13,
            len: 8,
            zone: PartitionStats {
                min: 1,
                max: 1,
                rows: 1,
            },
        }],
    };
    let broken_hash = broken.content_hash();
    // Local synthesized incomplete manifest illustrates why strict root admission
    // must check co-located objects as well as the data chunk list.
    assert!(lake.register_version("missing-index", &broken_hash, broken));
    let counts = lake.storage_counts();
    assert_eq!(
        lake.begin_root_transaction("missing-index")
            .stage_append(b"next", &[])
            .commit(&mut lake),
        Err(RootCommitError::MissingBase)
    );
    assert_eq!(lake.storage_counts(), counts);
    assert_eq!(lake.resolve_ref("missing-index"), Some(broken_hash));
    let huge = Version {
        chunk_hashes: vec![hash],
        parents: vec![],
        total_bytes: usize::MAX,
        toc: vec![],
    };
    let huge_hash = huge.content_hash();
    assert!(lake.register_version("oversize", &huge_hash, huge));
    let counts = lake.storage_counts();
    assert_eq!(
        lake.begin_root_transaction("oversize")
            .stage_append(b"x", &[])
            .commit(&mut lake),
        Err(RootCommitError::SizeOverflow)
    );
    assert_eq!(lake.storage_counts(), counts);
    assert_eq!(lake.resolve_ref("oversize"), Some(huge_hash));
}

#[test]
fn concurrent_readers_capture_the_same_root_and_only_one_can_publish() {
    let (mut lake, root, _) = fixture();
    let (a, b) = std::thread::scope(|s| {
        let lake = &lake;
        let a = s.spawn(move || {
            lake.begin_root_transaction("table")
                .stage_append(b"worker-a", &[])
        });
        let b = s.spawn(move || {
            lake.begin_root_transaction("table")
                .stage_append(b"worker-b", &[])
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    let published = b.commit(&mut lake).unwrap();
    let counts = lake.storage_counts();
    assert_eq!(
        a.commit(&mut lake),
        Err(RootCommitError::Conflict {
            expected: Some(root),
            actual: Some(published.version.clone())
        })
    );
    assert_eq!(lake.storage_counts(), counts);
    assert_eq!(lake.resolve_ref("table"), Some(published.version));
}
