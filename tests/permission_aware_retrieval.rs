//! Public-API integration tests: permission-aware retrieval (Orca item 363).
//!
//! The design is `docs/design/permission-aware-retrieval-revision.md`; this file is the code
//! face's receipt. Everything goes through `iotadb::memory::…` only, the same rule
//! `tests/doctree_citation.rs` states.
//!
//! Seeds (the revised plan's table): one store, three records, two identities.
//! `t-a`/`t-b` are tenants, `scope-a`/`scope-b` namespaces.
//!   0: tenant t-a, scope scope-a, no readers      - the namespace default
//!   1: tenant t-a, scope scope-a, reader agent-b  - an explicit grant
//!   2: tenant t-b, scope scope-b, reader agent-a  - a grant that must not cross tenants
//! `A` = t-a/agent-a/[scope-a], `B` = t-a/agent-b/[scope-a].

use iotadb::memory::access::{
    Access, CapturingAudit, DecisionAudit, DecisionReceipt, Identity, LaunchEnvAuthorizer,
    QueryContext, Reader, RetrievalAuthorizer,
};
use iotadb::memory::{FusionModel, MemoryRecord, MemoryStore, Methodology, RetrieveResult};

/// Allows, but records the payload intersection exactly as the production seam does.
struct Allow;

impl RetrievalAuthorizer for Allow {
    fn authorize(
        &self,
        identity: &Identity,
        resource: &str,
        payload_scope: Option<&str>,
    ) -> DecisionReceipt {
        LaunchEnvAuthorizer.authorize(identity, resource, payload_scope)
    }
}

/// Denies every query with a named reason: the fail-closed arm.
struct Deny;

impl RetrievalAuthorizer for Deny {
    fn authorize(
        &self,
        identity: &Identity,
        resource: &str,
        payload_scope: Option<&str>,
    ) -> DecisionReceipt {
        DecisionReceipt::new(
            format!("agent-{}", identity.tenant),
            "invoke",
            resource,
            false,
            "policy test.deny forbids this query",
            vec![("test.deny".to_string(), "1".to_string())],
            identity.effective_scopes(payload_scope),
        )
    }
}

fn a() -> Identity {
    Identity::new("t-a", "agent-a", ["scope-a"])
}

fn b() -> Identity {
    Identity::new("t-a", "agent-b", ["scope-a"])
}

fn seeded_store() -> MemoryStore {
    MemoryStore::from_records(vec![
        MemoryRecord::from_text(
            0,
            1,
            0,
            Some("doc-0".into()),
            false,
            "beacon charging takes 2 hours",
        )
        .with_access(Access::namespace("t-a", "scope-a")),
        MemoryRecord::from_text(
            1,
            1,
            1,
            Some("doc-1".into()),
            false,
            "beacon charging takes 90 minutes",
        )
        .with_access(Access::namespace("t-a", "scope-a").with_reader(Reader::principal("agent-b"))),
        MemoryRecord::from_text(
            2,
            1,
            2,
            Some("doc-2".into()),
            false,
            "beacon charging takes 45 minutes",
        )
        .with_access(Access::namespace("t-b", "scope-b").with_reader(Reader::principal("agent-a"))),
        // Same tenant as A, a namespace A does not hold: the record a widened payload would leak.
        MemoryRecord::from_text(
            3,
            1,
            3,
            Some("doc-3".into()),
            false,
            "beacon charging takes 10 minutes",
        )
        .with_access(Access::namespace("t-a", "scope-b")),
    ])
}

fn ids(hits: &[iotadb::memory::Hit]) -> Vec<usize> {
    hits.iter().map(|h| h.id).collect()
}

fn ctx<'a>(
    identity: Identity,
    authorizer: &'a dyn RetrievalAuthorizer,
    audit: &'a dyn DecisionAudit,
) -> QueryContext<'a> {
    QueryContext::new(identity, authorizer, audit)
}

/// T1. Mutation it pins: removing the ACL check from `is_searchable` returns record 1 to A and
/// record 0 to B's explicit-grant view.
#[test]
fn two_identities_over_one_store_get_different_result_sets() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let fusion = FusionModel::default();

    let a_hits = ids(&store.search(&ctx(a(), &Allow, &audit), "beacon charging", 0, 10, &fusion));
    let b_hits = ids(&store.search(&ctx(b(), &Allow, &audit), "beacon charging", 0, 10, &fusion));

    assert!(a_hits.contains(&0), "A holds scope-a: {a_hits:?}");
    assert!(
        !a_hits.contains(&1),
        "record 1 is an explicit grant to agent-b only: {a_hits:?}"
    );
    assert!(b_hits.contains(&1), "B is the named reader: {b_hits:?}");
    // The two sets differ, which is the done-means' row: the namespace default gives B record 0
    // as well, and the explicit grant gives B record 1 - only B sees it.
    assert_ne!(a_hits, b_hits);
}

/// T2. Mutation it pins: the namespace default branch becomes `true` instead of
/// `id.scopes.contains(scope)`.
#[test]
fn an_empty_reader_list_is_the_namespace_default() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let fusion = FusionModel::default();
    let hits = |id: Identity| {
        ids(&store.search(&ctx(id, &Allow, &audit), "beacon charging", 0, 10, &fusion))
    };

    assert!(hits(a()).contains(&0));
    assert!(hits(Identity::new("t-a", "agent-c", ["scope-a"])).contains(&0));
    assert!(!hits(Identity::new("t-a", "agent-c", ["scope-c"])).contains(&0));
}

/// T3. Mutation it pins: the tenant check is dropped or `||`-ed with the reader check.
#[test]
fn an_explicit_grant_cannot_widen_past_the_tenant() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let fusion = FusionModel::default();
    let hits = ids(&store.search(&ctx(a(), &Allow, &audit), "beacon charging", 0, 10, &fusion));

    assert!(
        !hits.contains(&2),
        "record 2 names agent-a but belongs to t-b: {hits:?}"
    );
    // The identity's own scopes are unchanged; it is the ACL, not the intersection, that
    // excludes the record.
    let receipt = ctx(a(), &Allow, &audit).authorize("memoryfold.memory_recall");
    assert_eq!(receipt.effective_scopes, vec!["scope-a".to_string()]);
}

/// T4. Mutation it pins: authorization moves into the per-hit loop or into a methodology arm,
/// or `retrieve` and its inner `search` each authorize.
#[test]
fn exactly_one_decision_is_recorded_per_query() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let ctx = ctx(a(), &Allow, &audit);

    let _ = store.retrieve(
        &ctx,
        Methodology::Fused { head: None },
        "beacon charging",
        5,
    );
    assert_eq!(audit.len(), 1, "one retrieve, one decision");
    let _ = store.retrieve(&ctx, Methodology::Qa { head: None }, "beacon charging", 5);
    assert_eq!(audit.len(), 2, "two retrieves, two decisions");

    let receipt = audit.last().expect("a receipt");
    assert_eq!(
        receipt.decision_id,
        DecisionReceipt::content_id(
            receipt.allowed,
            &receipt.action,
            &receipt.resource,
            &receipt.reason,
            &receipt.policy_versions,
        )
    );
}

/// T5. Mutation it pins: the deny falls through to the match and returns hits.
#[test]
fn a_denied_query_returns_no_hits_and_names_the_source() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let out = store.retrieve(
        &ctx(a(), &Deny, &audit),
        Methodology::Bm25,
        "beacon charging",
        10,
    );

    assert!(!out.decision.allowed);
    assert_eq!(out.decision.resource, "memoryfold.memory_recall");
    match out.result {
        RetrieveResult::Hits(hits) => assert!(hits.is_empty(), "a deny is fail-closed"),
        _ => panic!("a deny returns an empty hit list"),
    }
}

/// T6. Mutation it pins: the effective set becomes `payload_scope.unwrap_or(identity)` or the
/// identity is built from the request.
#[test]
fn a_forged_scope_claim_cannot_widen_the_result() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let fusion = FusionModel::default();

    let honest = ids(&store.search(&ctx(a(), &Allow, &audit), "beacon charging", 0, 10, &fusion));
    let forged_ctx = ctx(a(), &Allow, &audit).with_payload_scope(Some("scope-b"));
    let forged = ids(&store.search(&forged_ctx, "beacon charging", 0, 10, &fusion));

    assert!(
        forged.iter().all(|id| honest.contains(id)),
        "{forged:?} vs {honest:?}"
    );
    assert!(!forged.contains(&1));
    assert!(!forged.contains(&2));
    assert!(
        !forged.contains(&3),
        "the payload scope is a filter, not a grant: {forged:?}"
    );
    // Dropping the payload scope gives exactly the honest set.
    assert_eq!(
        ids(&store.search(&ctx(a(), &Allow, &audit), "beacon charging", 0, 10, &fusion)),
        honest
    );
}

/// T7. Mutation it pins: the filter runs after truncation (the `recall` post-filter shape).
#[test]
fn a_denied_record_never_takes_a_limit_slot() {
    let store = MemoryStore::from_records(vec![
        MemoryRecord::from_text(0, 1, 0, None, false, "beacon charging takes 2 hours")
            .with_access(Access::namespace("t-a", "scope-a")),
        MemoryRecord::from_text(1, 1, 1, None, false, "beacon charging").with_access(
            Access::namespace("t-a", "scope-a").with_reader(Reader::principal("agent-b")),
        ),
    ]);
    let audit = CapturingAudit::new();
    let fusion = FusionModel::default();

    // Control: an identity that may read both ranks the short record first.
    let wide = ids(&store.search(
        &ctx(Identity::new("t-a", "agent-b", ["scope-a"]), &Allow, &audit),
        "beacon charging",
        0,
        2,
        &fusion,
    ));
    assert_eq!(wide.first(), Some(&1), "record 1 outranks: {wide:?}");

    // A sees record 0 even at limit 1: the denied record never occupied the slot.
    let narrow = ids(&store.search(&ctx(a(), &Allow, &audit), "beacon charging", 0, 1, &fusion));
    assert_eq!(narrow, vec![0]);
}

/// T9. Mutation it pins: the ACL is applied after `conflict::assemble_answer`, or assembly
/// fetches a record by an id outside `hits`.
#[test]
fn a_denied_record_never_reaches_the_conflict_report() {
    let store = MemoryStore::from_records(vec![
        MemoryRecord::from_text(
            0,
            1,
            0,
            Some("doc-visible".into()),
            false,
            "beacon charging takes 2 hours",
        )
        .with_metadata("claim.subject", "beacon")
        .with_metadata("claim.value", "2 hours")
        .with_access(Access::namespace("t-a", "scope-a")),
        MemoryRecord::from_text(
            1,
            1,
            1,
            Some("doc-denied".into()),
            false,
            "beacon charging takes 90 minutes",
        )
        .with_metadata("claim.subject", "beacon")
        .with_metadata("claim.value", "90 minutes")
        .with_access(Access::namespace("t-a", "scope-a").with_reader(Reader::principal("agent-b"))),
    ]);
    let audit = CapturingAudit::new();
    let out = store.retrieve(
        &ctx(a(), &Allow, &audit),
        Methodology::Qa { head: None },
        "beacon charging",
        10,
    );
    let RetrieveResult::Qa { hits, report, .. } = out.result else {
        panic!("Qa returns its report");
    };
    assert!(hits.iter().all(|h| h.id != 1));
    for citation in &report.citations {
        assert_ne!(
            citation.source_id, "doc-denied",
            "a denied source is never cited"
        );
    }
    for conflict in &report.conflicts {
        for side in &conflict.sides {
            assert_ne!(side.record_id, 1, "a denied record is never a side");
            assert_ne!(side.source_id, "doc-denied");
        }
    }
    if let Some(text) = report.answer_text() {
        assert!(
            !text.contains("90 minutes"),
            "the denied value is never in the answer: {text}"
        );
    }
}

/// T10. Mutation it pins: the receipt is attached to some variants only, or a second decision
/// is made inside the Qa arm's assembly.
#[test]
fn every_result_variant_carries_the_one_receipt() {
    let store = seeded_store();
    let audit = CapturingAudit::new();
    let ctx = ctx(a(), &Allow, &audit);
    let cases = [
        Methodology::Bm25,
        Methodology::Fused { head: None },
        Methodology::Pyramid {
            survey_candidates: 2,
            head: None,
        },
        Methodology::Qa { head: None },
        Methodology::Context {
            radius: 1,
            head: None,
        },
        Methodology::Screen { laws: Vec::new() },
    ];
    for (i, methodology) in cases.into_iter().enumerate() {
        let out = store.retrieve(&ctx, methodology, "beacon charging", 5);
        assert_eq!(out.decision.resource, "memoryfold.memory_recall");
        assert_eq!(audit.len(), i + 1, "exactly one decision per call");
        match out.result {
            RetrieveResult::Qa { report, .. } => {
                assert!(report.citations.iter().all(|c| c.source_id != "doc-2"));
            }
            RetrieveResult::Screen { probes } => {
                assert!(
                    probes.iter().all(|(id, _)| *id != 2),
                    "the screen arm honours the ACL"
                );
            }
            _ => {}
        }
    }
}
