//! Iotadb client — columnar/relational + authz (SpiceDB/Zanzibar-compatible).
//!
//! Dual-mode: embedded (iotadb binary via CLI or embedded library) or remote
//! (Web protocol over HTTP, or PostgreSQL wire protocol).
//!
//! The Web protocol follows `@web.lean`: nodes = rows, adj = graph edges,
//! preduce = query fold, encircle = completion.
//!
//! The authz layer uses Iotadb's `rel check` for transitive closure over
//! `object#relation @ subject` tuples — same semantics as SpiceDB's
//! CheckPermission. No separate SpiceDB needed.

use wirefold::Error;
use wirefold::Table;

#[derive(Error, Debug)]
pub enum IotadbError {
    #[error("Iotadb error: {0}")]
    Error(String),
    #[error("check denied: {0}")]
    Denied(String),
    #[error("not configured")]
    NotConfigured,
}

/// Permission check result
#[derive(Clone, Debug, PartialEq)]
pub enum CheckResult {
    Allowed,
    Denied,
}

/// Iotadb query result — rows of string columns
pub type QueryResult = Vec<Vec<String>>;

/// Dual-mode Iotadb client: embedded (CLI) or remote (pg wire/REST)
#[async_trait::async_trait]
pub trait IotadbClient: Send + Sync {
    /// Check if subject has a relation on an object (SpiceDB/Zanzibar compatible).
    /// Uses Iotadb's `rel check` which does transitive closure.
    async fn check(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<CheckResult, IotadbError>;

    /// Write a relation tuple (object#relation @ subject). Idempotent (the NB Set face's add —
    /// `Iotadb.lean::relAddSubject`): writing the same tuple twice leaves the graph unchanged.
    async fn write(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<(), IotadbError>;

    /// Remove a relation tuple — the NB Set face's remove, the exact dual of `write`
    /// (`Iotadb.lean::relRemoveSubject`/`rel delete`). Default `NotConfigured`: only
    /// `EmbeddedIotadb` implements it today (the CLI verb it needs, `reference-cli db rel delete`).
    async fn delete(
        &self,
        _namespace: &str,
        _object: &str,
        _relation: &str,
        _subject: &str,
    ) -> Result<(), IotadbError> {
        Err(IotadbError::NotConfigured)
    }

    /// Execute a SQL query. NOTE: Iotadb's `sql` is **SELECT-only** (no DDL/DML);
    /// writes go through the KV / columnar / rel faces below.
    async fn query(&self, sql: &str) -> Result<QueryResult, IotadbError>;

    // ── KV face (NB presence / B last-write) — `reference-cli db kv set/get/keys` ──

    /// Set a key in a KV collection (the NB/B face write).
    async fn kv_set(&self, _coll: &str, _key: &str, _val: &str) -> Result<(), IotadbError> {
        Err(IotadbError::NotConfigured)
    }
    /// Get a key's value (None if absent).
    async fn kv_get(&self, _coll: &str, _key: &str) -> Result<Option<String>, IotadbError> {
        Ok(None)
    }
    /// List keys in a collection, optionally filtered by prefix.
    async fn kv_keys(&self, _coll: &str, _prefix: &str) -> Result<Vec<String>, IotadbError> {
        Ok(Vec::new())
    }

    /// Append a collaboration event to the session ledger.
    ///
    /// Uses the KV face: `sql` is SELECT-only, so the prior CREATE/INSERT path
    /// silently parse-failed. Key = `session|kind|agent|<body-hash>` (distinct
    /// per event body); value = the body.
    async fn append_session_event(
        &self,
        session_id: &str,
        agent_id: &str,
        kind: &str,
        body: &str,
    ) -> Result<(), IotadbError> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        body.hash(&mut h);
        let key = format!("{session_id}|{kind}|{agent_id}|{:016x}", h.finish());
        self.kv_set("session_events", &key, body).await
    }

    /// Read memory/AST cells already materialized by the indexers.
    async fn context_cells(
        &self,
        session_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<QueryResult, IotadbError> {
        let sql = format!(
            "SELECT kind, key, body, score FROM context_cells WHERE session_id = {} AND body LIKE {} ORDER BY score DESC LIMIT {}",
            sql_quote(session_id),
            sql_quote(&format!("%{query}%")),
            limit
        );
        self.query(&sql).await
    }

    // ── the authzed surface's remaining faces — ALL composed from the KV face above, no new
    // Lean/CLI primitive needed: the rel-graph, a schema, and a change-log are just three more
    // KV collections (`{ns}.rel` already is one; `{ns}.schema`/`{ns}.changelog` are the same
    // shape). Any backend that implements `kv_get`/`kv_set`/`kv_keys` gets these for free.

    /// Every stored relation tuple's `({object}#{relation}, space-joined subjects)` pair in
    /// `namespace`'s rel-graph (`{ns}.rel`) — the same KV collection `relWrite`/`rel check`
    /// already read/write, just enumerated instead of point-checked. O(N) in graph size (matches
    /// `scanGroup`'s own "v1 reads whole columns" precedent) — an index is the natural next rung.
    async fn scan_rel(&self, namespace: &str) -> Result<Vec<(String, String)>, IotadbError> {
        let coll = format!("{namespace}.rel");
        let keys = self.kv_keys(&coll, "").await?;
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            if let Some(v) = self.kv_get(&coll, &k).await? {
                out.push((k, v));
            }
        }
        Ok(out)
    }

    /// Read the schema text for `namespace`, if one has been written (`{ns}.schema`, key
    /// `"current"` — one schema per namespace, matching authzed's per-tenant model).
    async fn read_schema(&self, namespace: &str) -> Result<Option<String>, IotadbError> {
        self.kv_get(&format!("{namespace}.schema"), "current").await
    }

    /// Persist the schema text for `namespace` (last-write-wins, the KV Map face).
    async fn write_schema(&self, namespace: &str, text: &str) -> Result<(), IotadbError> {
        self.kv_set(&format!("{namespace}.schema"), "current", text)
            .await
    }

    /// The current monotonic change revision for `namespace` (`{ns}.changelog`, key
    /// `"_revision"`) — 0 if nothing has ever been appended. Backs `ZedToken`s and `Watch`.
    async fn current_revision(&self, namespace: &str) -> Result<u64, IotadbError> {
        Ok(self
            .kv_get(&format!("{namespace}.changelog"), "_revision")
            .await?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0))
    }

    /// Append one change record, advancing the revision counter — read-increment-write, not
    /// atomic across concurrent writers (a stated v1 scope reduction, same honesty as every
    /// other O(N)-scan face here; a single `authzed-serve` process is the only writer today).
    async fn append_change(&self, namespace: &str, body: &str) -> Result<(), IotadbError> {
        let coll = format!("{namespace}.changelog");
        let next = self.current_revision(namespace).await? + 1;
        self.kv_set(&coll, &format!("{next:020}"), body).await?;
        self.kv_set(&coll, "_revision", &next.to_string()).await
    }

    /// Every change record with revision strictly greater than `since`, in revision order —
    /// `Watch`'s poll-based backing (see `authzed.rs`'s module doc for why it's poll, not stream).
    async fn changes_since(&self, namespace: &str, since: u64) -> Result<Vec<String>, IotadbError> {
        let coll = format!("{namespace}.changelog");
        let keys = self.kv_keys(&coll, "").await?;
        let mut revs: Vec<u64> = keys
            .iter()
            .filter(|k| k.as_str() != "_revision")
            .filter_map(|k| k.parse().ok())
            .filter(|r| *r > since)
            .collect();
        revs.sort_unstable();
        let mut out = Vec::with_capacity(revs.len());
        for r in revs {
            if let Some(v) = self.kv_get(&coll, &format!("{r:020}")).await? {
                out.push(v);
            }
        }
        Ok(out)
    }
}

// ── Group/team ACL — the Zanzibar userset primitive, named ──────────────────
//
// There is no `Group`/`Team` type: `check`/`write`/`delete` already do transitive
// closure over usersets (`object#relation@subject` where `subject` is itself
// `kind:id#relation`), so a "group" is just an object of kind `group` whose
// members hold the `member` relation on it — a naming convention over the
// EXISTING rel-graph, not a new mechanism. These are free functions (not trait
// methods) because they're generic compositions of `write`/`check`/`delete`,
// not something each backend needs to implement separately. Namespace is
// always `"acl"` — the same namespace `gate.rs`'s tool-call gate and
// `authzed.rs`'s network surface already share, so a group grant composes with
// every existing permission check for free, no extra plumbing.

const GROUP_NAMESPACE: &str = "acl";

fn group_object(group: &str) -> String {
    format!("group:{group}")
}

/// The userset subject string for "any member of `group`" — pass this as the
/// `subject` to [`grant_to_group`]'s underlying `write`, or read it back from
/// `read_relationships`/`export_bulk_relationships` to recognize a group grant.
pub fn group_userset(group: &str) -> String {
    format!("{}#member", group_object(group))
}

/// Add `subject` as a member of `group`. Idempotent (the underlying `write`'s
/// own guarantee). Once a member, `subject` inherits every permission
/// previously or subsequently granted to the group via [`grant_to_group`] —
/// no per-member re-grant needed.
pub async fn add_group_member(
    db: &dyn IotadbClient,
    group: &str,
    subject: &str,
) -> Result<(), IotadbError> {
    db.write(GROUP_NAMESPACE, &group_object(group), "member", subject)
        .await
}

/// Remove `subject` from `group` — the exact dual of [`add_group_member`].
pub async fn remove_group_member(
    db: &dyn IotadbClient,
    group: &str,
    subject: &str,
) -> Result<(), IotadbError> {
    db.delete(GROUP_NAMESPACE, &group_object(group), "member", subject)
        .await
}

/// Whether `subject` is a (possibly transitive, if groups are nested) member
/// of `group`.
pub async fn is_group_member(
    db: &dyn IotadbClient,
    group: &str,
    subject: &str,
) -> Result<bool, IotadbError> {
    Ok(db
        .check(GROUP_NAMESPACE, &group_object(group), "member", subject)
        .await?
        == CheckResult::Allowed)
}

/// Grant `relation` on `object` to every current AND future member of `group`
/// at once, via the userset form ([`group_userset`]) — the whole point of
/// usersets over per-member grants: a member added to the group tomorrow
/// inherits this permission automatically, with no write here to redo.
pub async fn grant_to_group(
    db: &dyn IotadbClient,
    object: &str,
    relation: &str,
    group: &str,
) -> Result<(), IotadbError> {
    db.write(GROUP_NAMESPACE, object, relation, &group_userset(group))
        .await
}

/// Revoke a group's blanket grant of `relation` on `object` — the dual of
/// [`grant_to_group`]. Does not remove any member from the group itself
/// (see [`remove_group_member`] for that).
pub async fn revoke_from_group(
    db: &dyn IotadbClient,
    object: &str,
    relation: &str,
    group: &str,
) -> Result<(), IotadbError> {
    db.delete(GROUP_NAMESPACE, object, relation, &group_userset(group))
        .await
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use std::sync::Mutex;

    /// A real (not stubbed) transitive-closure rel-graph mock — a faithful,
    /// from-scratch BFS over `#`-shaped userset references, the same shape
    /// `Iotadb.lean`'s `reach` (and this session's own `iotadb::RelGraph`
    /// port of it) use: a worklist starting at `{object}#{relation}`, each
    /// node's members checked directly for `subject`, unmatched members that
    /// look like userset references queued for further expansion. Needed
    /// because `aim.rs`'s `MockRelDb` is a direct-hit lookup only (fine for
    /// its own revocation tests, not for proving a GROUP grant actually
    /// composes through `check`).
    #[derive(Default)]
    struct TransitiveMockDb {
        edges: Mutex<Table<String, String>>, // "ns\u{1}object#relation" -> space-joined subjects
    }

    fn key(ns: &str, node: &str) -> String {
        format!("{ns}\u{1}{node}")
    }

    #[async_trait::async_trait]
    impl IotadbClient for TransitiveMockDb {
        async fn write(
            &self,
            ns: &str,
            object: &str,
            relation: &str,
            subject: &str,
        ) -> Result<(), IotadbError> {
            let k = key(ns, &format!("{object}#{relation}"));
            let mut edges = self.edges.lock().unwrap();
            let cur = edges.get(&k).cloned().unwrap_or_default();
            let members: Vec<&str> = cur.split(' ').filter(|s| !s.is_empty()).collect();
            if !members.contains(&subject) {
                let next = if cur.is_empty() {
                    subject.to_string()
                } else {
                    format!("{cur} {subject}")
                };
                edges.put(k, next);
            }
            Ok(())
        }

        async fn delete(
            &self,
            ns: &str,
            object: &str,
            relation: &str,
            subject: &str,
        ) -> Result<(), IotadbError> {
            let k = key(ns, &format!("{object}#{relation}"));
            let mut edges = self.edges.lock().unwrap();
            if let Some(cur) = edges.get(&k).cloned() {
                let remaining: Vec<&str> = cur
                    .split(' ')
                    .filter(|s| !s.is_empty() && *s != subject)
                    .collect();
                if remaining.is_empty() {
                    edges.remove(&k);
                } else {
                    let joined = remaining.join(" ");
                    edges.put(k, joined);
                }
            }
            Ok(())
        }

        async fn check(
            &self,
            ns: &str,
            object: &str,
            relation: &str,
            subject: &str,
        ) -> Result<CheckResult, IotadbError> {
            let edges = self.edges.lock().unwrap();
            // BFS worklist: FIFO order (push_back/pop_front) drives the graph traversal itself,
            // not a keyed lookup — hashtrinity's four faces don't cover ordered-queue semantics
            // (same precedent as chunkfold/webfold, see fold/AGENTS.md).
            let mut worklist: std::collections::VecDeque<String> =
                std::collections::VecDeque::from([format!("{object}#{relation}")]); // LOOP-EXEMPT: BFS FIFO queue, not a keyed lookup
            let mut seen: Vec<String> = Vec::new();
            while let Some(node) = worklist.pop_front() {
                if seen.contains(&node) {
                    continue;
                }
                let members: Vec<&str> = edges
                    .get(&key(ns, &node))
                    .map(|s| s.split(' ').filter(|x| !x.is_empty()).collect())
                    .unwrap_or_default();
                if members.contains(&subject) {
                    return Ok(CheckResult::Allowed);
                }
                for m in &members {
                    if m.contains('#') {
                        worklist.push_back(m.to_string());
                    }
                }
                seen.push(node);
            }
            Ok(CheckResult::Denied)
        }

        async fn query(&self, _sql: &str) -> Result<QueryResult, IotadbError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_group_grant_composes_through_check_for_current_members() {
        let db = TransitiveMockDb::default();
        add_group_member(&db, "eng", "agent:worker1").await.unwrap();
        grant_to_group(&db, "doc:1", "view", "eng").await.unwrap();
        assert!(is_group_member(&db, "eng", "agent:worker1").await.unwrap());
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker1")
                .await
                .unwrap(),
            CheckResult::Allowed
        );
        // a non-member is not granted
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker2")
                .await
                .unwrap(),
            CheckResult::Denied
        );
    }

    #[tokio::test]
    async fn a_member_added_after_the_group_grant_inherits_it_automatically() {
        // the whole point of usersets over per-member grants: the grant is
        // written ONCE, before worker2 even exists as a member.
        let db = TransitiveMockDb::default();
        grant_to_group(&db, "doc:1", "view", "eng").await.unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker2")
                .await
                .unwrap(),
            CheckResult::Denied
        );
        add_group_member(&db, "eng", "agent:worker2").await.unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker2")
                .await
                .unwrap(),
            CheckResult::Allowed
        );
    }

    #[tokio::test]
    async fn removing_a_member_revokes_the_inherited_grant() {
        let db = TransitiveMockDb::default();
        add_group_member(&db, "eng", "agent:worker1").await.unwrap();
        grant_to_group(&db, "doc:1", "view", "eng").await.unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker1")
                .await
                .unwrap(),
            CheckResult::Allowed
        );
        remove_group_member(&db, "eng", "agent:worker1")
            .await
            .unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker1")
                .await
                .unwrap(),
            CheckResult::Denied
        );
    }

    #[tokio::test]
    async fn revoking_the_group_grant_denies_all_members_at_once() {
        let db = TransitiveMockDb::default();
        add_group_member(&db, "eng", "agent:worker1").await.unwrap();
        add_group_member(&db, "eng", "agent:worker2").await.unwrap();
        grant_to_group(&db, "doc:1", "view", "eng").await.unwrap();
        revoke_from_group(&db, "doc:1", "view", "eng")
            .await
            .unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker1")
                .await
                .unwrap(),
            CheckResult::Denied
        );
        assert_eq!(
            db.check("acl", "doc:1", "view", "agent:worker2")
                .await
                .unwrap(),
            CheckResult::Denied
        );
        // membership itself is untouched -- only the grant was revoked
        assert!(is_group_member(&db, "eng", "agent:worker1").await.unwrap());
    }

    #[tokio::test]
    async fn a_group_member_that_is_itself_a_group_composes_transitively() {
        // nested groups: eng-leads is a member of eng, alice is a member of
        // eng-leads -- alice inherits eng's grants two hops out.
        let db = TransitiveMockDb::default();
        add_group_member(&db, "eng-leads", "operator:alice")
            .await
            .unwrap();
        add_group_member(&db, "eng", &group_userset("eng-leads"))
            .await
            .unwrap();
        grant_to_group(&db, "doc:1", "view", "eng").await.unwrap();
        assert_eq!(
            db.check("acl", "doc:1", "view", "operator:alice")
                .await
                .unwrap(),
            CheckResult::Allowed
        );
    }
}

// ── Embedded Iotadb client (shells out to iotadb binary) ────────────────────

/// Embedded client that shells out to the `iota` binary.
///
/// The real CLI is `reference-cli db <sub>` (relational/kv/search/rel/seed) — there is
/// no standalone `iotadb` binary; the `db` subcommand is prepended in
/// `run_cmd`. The binary is taken from `$IOTA_BIN` (so it can point at the
/// repo's `iota` wrapper), else `iota` on PATH.
pub struct EmbeddedIotadb {
    db_path: String,
    bin: String,
}

impl EmbeddedIotadb {
    pub fn new(db_path: impl Into<String>) -> Self {
        Self {
            db_path: db_path.into(),
            bin: std::env::var("IOTA_BIN").unwrap_or_else(|_| "iota".to_string()),
        }
    }

    /// Construct with an explicit path to the `iota` wrapper/binary.
    pub fn with_bin(db_path: impl Into<String>, bin: impl Into<String>) -> Self {
        Self {
            db_path: db_path.into(),
            bin: bin.into(),
        }
    }

    fn run_cmd(&self, args: &[&str]) -> Result<String, IotadbError> {
        // Real CLI: `reference-cli db <args...>`.
        let output = std::process::Command::new(&self.bin)
            .arg("db")
            .args(args)
            .output()
            .map_err(|e| {
                IotadbError::Error(format!("iota binary '{}' not found: {e}", self.bin))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(IotadbError::Error(stderr.trim().to_string()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

#[async_trait::async_trait]
impl IotadbClient for EmbeddedIotadb {
    async fn check(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<CheckResult, IotadbError> {
        let ns = namespace;
        let _full_object = if ns.is_empty() {
            object.to_string()
        } else {
            format!("{ns}/{object}")
        };
        let output = self.run_cmd(&[
            "rel",
            "check",
            &self.db_path,
            namespace,
            object,
            relation,
            subject,
        ])?;
        if output.contains("true") || output.contains("allowed") {
            Ok(CheckResult::Allowed)
        } else {
            Ok(CheckResult::Denied)
        }
    }

    async fn write(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<(), IotadbError> {
        self.run_cmd(&[
            "rel",
            "write",
            &self.db_path,
            namespace,
            object,
            relation,
            subject,
        ])?;
        Ok(())
    }

    async fn delete(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<(), IotadbError> {
        self.run_cmd(&[
            "rel",
            "delete",
            &self.db_path,
            namespace,
            object,
            relation,
            subject,
        ])?;
        Ok(())
    }

    async fn query(&self, sql: &str) -> Result<QueryResult, IotadbError> {
        let output = self.run_cmd(&["sql", &self.db_path, sql])?;
        if output.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        for line in output.lines() {
            rows.push(line.split('\t').map(|s| s.to_string()).collect());
        }
        Ok(rows)
    }

    async fn kv_set(&self, coll: &str, key: &str, val: &str) -> Result<(), IotadbError> {
        self.run_cmd(&["kv", "set", &self.db_path, coll, key, val])?;
        Ok(())
    }

    async fn kv_get(&self, coll: &str, key: &str) -> Result<Option<String>, IotadbError> {
        let out = self.run_cmd(&["kv", "get", &self.db_path, coll, key])?;
        // Iotadb.lean's `kv get` CLI prints the literal string "(nil)" for a missing key
        // (`kvReplay`'s `.getD k "(nil)"`) — a real value can never equal that sentinel exactly
        // (a genuine schema/blob would need to happen to BE the 5-char string "(nil)", which
        // none of this trait's callers ever store), so both it and an empty stdout mean absent.
        Ok(if out.is_empty() || out == "(nil)" {
            None
        } else {
            Some(out)
        })
    }

    async fn kv_keys(&self, coll: &str, prefix: &str) -> Result<Vec<String>, IotadbError> {
        let out = if prefix.is_empty() {
            self.run_cmd(&["kv", "keys", &self.db_path, coll])?
        } else {
            self.run_cmd(&["kv", "keys", &self.db_path, coll, prefix])?
        };
        Ok(if out.is_empty() {
            Vec::new()
        } else {
            out.lines().map(|s| s.to_string()).collect()
        })
    }
}

// ── Remote Iotadb client (PostgreSQL wire protocol) ─────────────────────────

/// Remote client that connects to a Iotadb server via PostgreSQL wire protocol.
/// Uses a raw TCP connection since Iotadb speaks PG v3 wire.
pub struct RemoteIotadb {
    host: String,
    port: u16,
    db_name: String,
}

impl RemoteIotadb {
    pub fn new(host: impl Into<String>, port: u16, db_name: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port,
            db_name: db_name.into(),
        }
    }
}

#[async_trait::async_trait]
impl IotadbClient for RemoteIotadb {
    async fn check(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<CheckResult, IotadbError> {
        // Use Iotadb pg wire: send a rel check via SQL query
        let sql = format!("SELECT rel_check('{namespace}', '{object}', '{relation}', '{subject}')");
        let result = self.query(&sql).await?;
        let allowed = result
            .first()
            .and_then(|r| r.first())
            .map(|s| s == "true" || s == "t")
            .unwrap_or(false);
        Ok(if allowed {
            CheckResult::Allowed
        } else {
            CheckResult::Denied
        })
    }

    async fn write(
        &self,
        namespace: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> Result<(), IotadbError> {
        let sql = format!(
            "INSERT INTO relation_tuples VALUES ('{namespace}', '{object}', '{relation}', '{subject}')"
        );
        self.query(&sql).await?;
        Ok(())
    }

    async fn query(&self, _sql: &str) -> Result<QueryResult, IotadbError> {
        // TODO: implement raw TCP PG v3 wire protocol
        // For now, shell out to psql
        let output = tokio::process::Command::new("psql")
            .arg("-h")
            .arg(&self.host)
            .arg("-p")
            .arg(self.port.to_string())
            .arg("-d")
            .arg(&self.db_name)
            .arg("-t")
            .arg("-A")
            .arg("-c")
            .arg(_sql)
            .output()
            .await
            .map_err(|e| IotadbError::Error(e.to_string()))?;
        if !output.status.success() {
            return Err(IotadbError::Error(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(text
            .lines()
            .map(|l| l.split('\t').map(|s| s.to_string()).collect())
            .collect())
    }
}

// ── MayActChecker for AIM (Iotadb-backed, replaces SpiceDB) ─────────────────

/// X-MAYACT checker backed by Iotadb's `rel check` instead of SpiceDB.
/// Can be used with the EmbeddedAimClient's broker.
pub struct IotadbMayActChecker {
    db: Box<dyn IotadbClient>,
}

impl IotadbMayActChecker {
    pub fn new(db: Box<dyn IotadbClient>) -> Self {
        Self { db }
    }
}

impl IotadbMayActChecker {
    /// Check if actor_sub may act as subject (principal mapping matches SpiceDB convention)
    pub async fn may_act(
        &self,
        actor_realm: &str,
        actor_id: &str,
        subject_realm: &str,
        subject_id: &str,
    ) -> Result<bool, IotadbError> {
        let object = format!("{subject_realm}/{subject_id}");
        let subject = format!("{actor_realm}:{actor_id}");
        let result = self
            .db
            .check("twn", &object, "may_act_as", &subject)
            .await?;
        Ok(result == CheckResult::Allowed)
    }
}

/// Create a Iotadb client from config
pub fn create_iotadb_client(mode: IotadbMode) -> Box<dyn IotadbClient> {
    match mode {
        IotadbMode::Embedded { path } => Box::new(EmbeddedIotadb::new(path)),
        IotadbMode::Remote {
            host,
            port,
            db_name,
        } => Box::new(RemoteIotadb::new(host, port, db_name)),
        IotadbMode::None => Box::new(NoopIotadb),
    }
}

pub enum IotadbMode {
    Embedded {
        path: String,
    },
    Remote {
        host: String,
        port: u16,
        db_name: String,
    },
    None,
}

struct NoopIotadb;

#[async_trait::async_trait]
impl IotadbClient for NoopIotadb {
    async fn check(&self, _: &str, _: &str, _: &str, _: &str) -> Result<CheckResult, IotadbError> {
        Ok(CheckResult::Denied)
    }
    async fn write(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), IotadbError> {
        Err(IotadbError::NotConfigured)
    }
    async fn query(&self, _: &str) -> Result<QueryResult, IotadbError> {
        Err(IotadbError::NotConfigured)
    }
}

fn sql_quote(value: &str) -> String {
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

// ── Web protocol client (@web.lean / @hashtrinity.lean) ─────────────────
//
// Uses gateway::meta::json (manual JSON builder/parser) — zero serde.

/// A Web packet: nodes = HMap ι σ (rows), adj = HMap ι (List ι) (edges).
/// HashTrinity four merge faces over JSON over HTTP.
pub struct WebPacket {
    pub nodes: Table<String, Vec<String>>,
    pub adj: Table<String, Vec<String>>,
    pub query: Option<WebQuery>,
}

pub struct WebQuery {
    pub select: Option<Vec<String>>,
    pub aggregate: Option<String>,
    pub filter: Option<Table<String, String>>,
    pub depth: Option<usize>,
}

/// Web response — follows `encircle_iff`: residual=0 = every node at floor.
pub struct WebResponse {
    pub nodes: Table<String, Vec<String>>,
    pub residual: f64,
    pub error: Option<String>,
}

/// Web protocol client — connects to Iotadb over plain HTTP JSON.
pub struct WebIotadb {
    base_url: String,
    client: crate::http_stack::Client,
}

impl WebIotadb {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: crate::http_stack::Client::new(),
        }
    }

    /// Send a Web query to Iotadb. Builds JSON manually via gateway::meta::json.
    pub async fn query_web(&self, packet: &WebPacket) -> Result<WebResponse, IotadbError> {
        let url = format!("{}/v1/web/query", self.base_url);
        let body = encode_web_packet(packet);
        let resp = self
            .client
            .post(&url)
            .header(
                "Content-Type",
                crate::http_stack::header_value("application/json"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| IotadbError::Error(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| IotadbError::Error(e.to_string()))?;
        if !status.is_success() {
            return Err(IotadbError::Error(format!("HTTP {status}: {text}")));
        }
        decode_web_response(&text)
    }

    /// Convert rows+edges to a Web packet for transmission.
    pub fn space_to_web(
        forge: &str,
        repo: &str,
        _columns: &[String],
        rows: &[Vec<String>],
        edges: &[(String, String, String, String, String, String)],
    ) -> WebPacket {
        let mut nodes = Table::new();
        for (i, row) in rows.iter().enumerate() {
            nodes.put(format!("{forge}/{repo}/{i}"), row.clone());
        }
        let mut adj: Table<String, Vec<String>> = Table::new();
        for (ff, fr, fc, tf, tr, tc) in edges {
            adj.push(format!("{ff}/{fr}:{fc}"), format!("{tf}/{tr}:{tc}"));
        }
        WebPacket {
            nodes,
            adj,
            query: None,
        }
    }
}

// ── Manual JSON encoder/decoder (no serde) ─────────────────────────────

fn encode_web_packet(p: &WebPacket) -> String {
    use crate::http::json_escape;
    let mut out = String::from("{\"nodes\":{");
    let mut first = true;
    for (k, v) in p.nodes.iter() {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&format!(
            "\"{}\":[\"{}\"]",
            json_escape(k),
            v.iter()
                .map(|s| json_escape(s))
                .collect::<Vec<_>>()
                .join("\",\"")
        ));
    }
    out.push_str("},\"adj\":{");
    first = true;
    for (k, v) in p.adj.iter() {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&format!(
            "\"{}\":[\"{}\"]",
            json_escape(k),
            v.iter()
                .map(|s| json_escape(s))
                .collect::<Vec<_>>()
                .join("\",\"")
        ));
    }
    out.push('}');
    if let Some(ref q) = p.query {
        out.push_str(",\"query\":{");
        let mut qf = true;
        if let Some(ref s) = q.select {
            if !qf {
                out.push(',');
            }
            qf = false;
            out.push_str(&format!(
                "\"select\":[\"{}\"]",
                s.iter()
                    .map(|x| json_escape(x))
                    .collect::<Vec<_>>()
                    .join("\",\"")
            ));
        }
        if let Some(ref a) = q.aggregate {
            if !qf {
                out.push(',');
            }
            qf = false;
            out.push_str(&format!("\"aggregate\":\"{}\"", json_escape(a)));
        }
        if let Some(ref f) = q.filter {
            if !qf {
                out.push(',');
            }
            out.push_str("\"filter\":{");
            let mut ff = true;
            for (k, v) in f.iter() {
                if !ff {
                    out.push(',');
                }
                ff = false;
                out.push_str(&format!("\"{}\":\"{}\"", json_escape(k), json_escape(v)));
            }
            out.push('}');
        }
        if let Some(d) = q.depth {
            if !qf {
                out.push(',');
            }
            out.push_str(&format!("\"depth\":{}", d));
        }
        out.push('}');
    }
    out.push('}');
    out
}

fn find_u64(s: &str, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(start) = s.find(key) {
            let after = &s[start + key.len()..];
            let trimmed = after.trim_start_matches(&[':', ' ', '\n', '\r', '\t', '"'][..]);
            let end = trimmed
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(trimmed.len());
            if end > 0 {
                if let Ok(v) = trimmed[..end].parse::<u64>() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn find_string(data: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = data.find(&needle)?;
    let val_start = start + needle.len();
    let end = data[val_start..].find('"')?;
    Some(data[val_start..val_start + end].to_string())
}

fn decode_web_response(text: &str) -> Result<WebResponse, IotadbError> {
    let mut nodes = Table::new(); // Parse "nodes":{"key1":["v1","v2"],...}
    let nodes_start = text.find("\"nodes\":{");
    if let Some(ns) = nodes_start {
        let search = &text[ns + 8..];
        let end = find_matching_brace(search)?;
        let obj = &search[..end]; // "key1":["v1","v2"],"key2":[...] ...
        let mut pos = 0;
        while pos < obj.len() {
            if let Some(kq) = obj[pos..].find('"') {
                let ks = pos + kq + 1;
                let ke = obj[ks..]
                    .find('"')
                    .ok_or_else(|| IotadbError::Error("bad node key".into()))?;
                let key = obj[ks..ks + ke].to_string();
                pos = ks + ke + 1;
                if let Some(arr_start) = obj[pos..].find('[') {
                    let arr_body = &obj[pos + arr_start + 1..];
                    let arr_end = arr_body
                        .find(']')
                        .ok_or_else(|| IotadbError::Error("bad node array".into()))?;
                    let vals: Vec<String> = arr_body[..arr_end]
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').to_string())
                        .collect();
                    nodes.put(key, vals);
                    pos = pos + arr_start + 1 + arr_end;
                }
            } else {
                break;
            }
        }
    }

    let residual = find_u64(text, &["\"residual\""]).unwrap_or(0) as f64;
    let error = find_string(text, "error");

    Ok(WebResponse {
        nodes,
        residual,
        error,
    })
}

fn find_matching_brace(s: &str) -> Result<usize, IotadbError> {
    let mut depth = 1;
    for (i, c) in s.chars().enumerate() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
    }
    Err(IotadbError::Error("unmatched brace".into()))
}

#[cfg(test)]
mod web_tests {
    use super::*;

    #[test]
    fn test_encode_web_packet() {
        let p = WebPacket {
            nodes: Table::from_iter([("a".into(), vec!["1".into(), "x".into()])]),
            adj: Table::from_iter([("a".into(), vec!["b".into()])]),
            query: Some(WebQuery {
                select: Some(vec!["a".into()]),
                aggregate: None,
                filter: None,
                depth: None,
            }),
        };
        let json = encode_web_packet(&p);
        assert!(json.contains("\"nodes\""));
        assert!(json.contains("\"adj\""));
        assert!(json.contains("\"query\""));
    }

    #[test]
    fn test_decode_web_response_empty() {
        // Empty response: no nodes, residual 0
        let text = "{\"residual\":0}";
        let resp = decode_web_response(text).unwrap();
        assert_eq!(resp.nodes.len(), 0);
        assert!(resp.residual < 0.001);
    }

    #[test]
    fn test_space_to_web() {
        let rows = vec![vec!["1".into(), "x".into()]];
        let edges: Vec<(String, String, String, String, String, String)> = vec![];
        let p = WebIotadb::space_to_web("gh", "repo", &["a".into(), "b".into()], &rows, &edges);
        assert_eq!(p.nodes.len(), 1);
        assert!(p.nodes.get(&"gh/repo/0".to_string()).is_some());
    }
}
