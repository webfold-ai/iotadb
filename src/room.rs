//! room — Wings/Rooms/Drawers conversational memory (moved from syndesi's
//! `gateway::room`, which kept only its own Mattermost/Slack/Discord/Email
//! channel-backend half; syndesi now depends on memoryfold for this).
//!
//! Content-addressed (BLAKE3) drawers under a hierarchical room/wing scope,
//! with monotone permission (a child cannot widen a parent's grant), a
//! run/session lifecycle, and a scoped search that prunes by a per-room
//! rolled-up `DrawerStats` (min/max timestamp, keyword mask) instead of
//! scanning the corpus flat. Provenance: MemPalace
//! (github.com/mempalace/mempalace) leads LongMemEval at 96.6% R@5 with no
//! LLM and no API calls via the same scoped-subtree-over-flat-corpus idea.

pub mod core {
    //! The room, the run, and the session — SPEC.md items 1, 2, and 4.
    //!
    //! Item 1 — the run entity and the `run_id` resolver. A run carries the
    //! arc, the draft claim, and the lineage (`parent_run_id`). The resolver
    //! is the Steward's instrument: prefix match, unique answer, or an error.
    //!
    //! Item 2 — the room entity and the monotone permission rule. A room is a
    //! durable scope. Its record holds run ids, decisions, prior findings,
    //! keychain entries, crons, and installed tools. Permissions only tighten
    //! downward. The child cannot widen the parent: a grant at a room is
    //! refused unless the capability is effective at the parent, and a
    //! capability granted at a parent does not flow down uninvited.
    //!
    //! Item 4 — the fresh-arc session bootstrap. A session is a transient
    //! view of a room. Opening one creates a run for the arc and returns the
    //! room record. It does not receive the working context. Closing commits
    //! findings; every commit carries a `run_id`.
    //!
    //! Wings and drawers — the two levels `docs/MODULES.md:26` named
    //! ("Wings/Rooms/Drawers conversational memory") and that this file never
    //! built. Provenance: MemPalace (github.com/mempalace/mempalace) leads
    //! LongMemEval at 96.6% R@5 with no LLM and no API calls by *scoping* a
    //! search to a subtree instead of running it over a flat corpus, keeping
    //! the original content **verbatim**, and boosting on keywords and
    //! temporal proximity.
    //!
    //! Neither level is a new mechanism:
    //!
    //! - A **wing** (a person, a project) is a room of `RoomKind::Wing` — the
    //!   same named ref in the same tree the monotone rule already walks. The
    //!   rule extends for free: `check` recurses through the parent chain, so
    //!   a wing's grants bound its rooms exactly as a room's bound its
    //!   children, and a subject that fails at a wing fails at every room
    //!   under it.
    //! - A **drawer** is a content-addressed immutable object: its id *is* the
    //!   BLAKE3 of its verbatim bytes, so the same body stored twice is one
    //!   object. The room's `drawers.tsv` is the manifest — metadata only, no
    //!   bytes.
    //! - A **scoped search** is the SELECT face over that ref namespace, and
    //!   it PRUNES like `canPrunePartition`: every room carries a rolled-up
    //!   `DrawerStats` (min/max timestamp, keyword mask) covering its whole
    //!   subtree, and a subtree proven unable to match is skipped without its
    //!   manifests or its bodies being read. The keyword gate is AND-is-zero
    //!   (Gates); the time gate is an endpoint test, never a point estimate.
    //! - The rollup is the FOLD face — `acc[room] = merge(acc[room], stat)`
    //!   up the parent chain at O(depth) per drawer, never a corpus re-scan
    //!   (the streaming law). `merge` is min/max/OR: associative, commutative,
    //!   and idempotent, so replaying a fold costs nothing and no identity is
    //!   needed to seed it.
    //! - The ranking is data, not a code path: one `DrawerQuery` carries the
    //!   scope, the terms, the window, and the two boost weights.

    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    #[allow(unused_imports)]
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Resolve the data root for one plane (ported from syndesi's `meta::data_dir`,
    /// which this module no longer depends on). Resolution order: legacy
    /// `MEMORYFOLD_{PLANE}_DIR` override, then `MEMORYFOLD_DATA_DIR`, then
    /// `XDG_DATA_HOME/memoryfold`, then `$HOME/.local/share/memoryfold`, then `work`.
    fn plane_data_dir(plane: &str) -> PathBuf {
        let plane_upper = plane.to_uppercase().replace('-', "_");
        let legacy = std::env::var(format!("MEMORYFOLD_{plane_upper}_DIR"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        if let Some(dir) = legacy {
            return PathBuf::from(dir);
        }
        let root = std::env::var("MEMORYFOLD_DATA_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("XDG_DATA_HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|x| PathBuf::from(x).join("memoryfold"))
            })
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".local/share/memoryfold"))
            })
            .unwrap_or_else(|| PathBuf::from("work"));
        root.join(plane)
    }

    /// Ported from syndesi's `meta::json::json_escape` — this module no longer
    /// depends on syndesi's zero-dep JSON builder.
    fn json_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out
    }

    use hashtrinity::Table;

    // ── room kinds ────────────────────────────────────────────────────────

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RoomKind {
        Person,
        Pod,
        Bet,
        Company,
        /// A person or a project — the level above a topic room. A wing holds
        /// no drawers of its own; it is the ref namespace its rooms hang from
        /// and the coarsest partition a scoped search can prune.
        Wing,
    }

    impl RoomKind {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Person => "person",
                Self::Pod => "pod",
                Self::Bet => "bet",
                Self::Company => "company",
                Self::Wing => "wing",
            }
        }

        fn parse(s: &str) -> Self {
            match s {
                "pod" => Self::Pod,
                "bet" => Self::Bet,
                "company" => Self::Company,
                "wing" => Self::Wing,
                _ => Self::Person,
            }
        }
    }

    // ── the room record ───────────────────────────────────────────────────

    #[derive(Clone, Debug)]
    pub struct Grant {
        pub subject: String,
        pub capability: String,
        pub granted_by: String,
        pub revoked: bool,
    }

    #[derive(Clone, Debug)]
    pub struct Run {
        pub id: String,
        pub room_id: String,
        pub arc: String,
        pub claim: String,
        pub parent_run_id: String,
        pub status: RunStatus,
        pub started_at: u64,
        pub finished_at: u64,
        pub cost_cents: u64,
        pub summary: String,
        pub train_id: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RunStatus {
        Running,
        Succeeded,
        Failed,
        Aborted,
    }

    impl RunStatus {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Running => "running",
                Self::Succeeded => "succeeded",
                Self::Failed => "failed",
                Self::Aborted => "aborted",
            }
        }

        fn parse(s: &str) -> Self {
            match s {
                "succeeded" => Self::Succeeded,
                "failed" => Self::Failed,
                "aborted" => Self::Aborted,
                _ => Self::Running,
            }
        }
    }

    #[derive(Clone, Debug)]
    pub struct Decision {
        pub id: String,
        pub kind: String,
        pub text: String,
        pub at: u64,
    }

    #[derive(Clone, Debug)]
    pub struct Finding {
        pub id: String,
        pub run_id: String,
        pub text: String,
        pub at: u64,
    }

    #[derive(Clone, Debug)]
    pub struct Correction {
        pub id: String,
        pub run_id: String,
        pub text: String,
        pub at: u64,
    }

    // ── the drawer — verbatim content, content-addressed ──────────────────

    /// One drawer's manifest row. The **body is not here**: `id` is the BLAKE3
    /// of the verbatim bytes and the bytes live once under `drawers/<id>` in
    /// the store, so the same body filed in two rooms is one object. Reading a
    /// manifest therefore costs no content bytes — which is what lets a scoped
    /// search prune a subtree without opening it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Drawer {
        /// The content address — BLAKE3 of the body, hex. Dedup by hash.
        pub id: String,
        pub room_id: String,
        pub title: String,
        pub run_id: String,
        pub at: u64,
        /// The recorded keyword mask of the body — the prune gate. A term
        /// present in the body always has its bit set here, so a zero AND
        /// *proves* absence.
        pub mask: u64,
        pub len: u64,
    }

    /// The recorded bounds of a subtree's drawers — the only thing a prune is
    /// allowed to read. `min_at`/`max_at` are the endpoint test; `mask` is the
    /// keyword gate.
    ///
    /// `merge` is min/max/OR: associative, commutative, **and idempotent**, so
    /// the fold is order-free and replaying it is free. The empty stat is the
    /// natural zero (`min_at = u64::MAX`, `max_at = 0`) — but no caller needs
    /// it, because [`DrawerStats::of`] seeds from the first value.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DrawerStats {
        pub min_at: u64,
        pub max_at: u64,
        pub mask: u64,
    }

    impl Default for DrawerStats {
        fn default() -> Self {
            Self {
                min_at: u64::MAX,
                max_at: 0,
                mask: 0,
            }
        }
    }

    impl DrawerStats {
        /// The seed — one drawer's own bounds. First value seeds; no identity
        /// is needed to start a fold.
        pub fn of(at: u64, mask: u64) -> Self {
            Self {
                min_at: at,
                max_at: at,
                mask,
            }
        }

        /// The order-free combine. Associative, commutative, idempotent.
        #[must_use]
        pub fn merge(self, other: Self) -> Self {
            Self {
                min_at: self.min_at.min(other.min_at),
                max_at: self.max_at.max(other.max_at),
                mask: self.mask | other.mask,
            }
        }

        /// No drawer has ever been folded in. The interval is inverted, which
        /// is exactly what makes every endpoint test below reject it.
        pub fn is_empty(self) -> bool {
            self.min_at > self.max_at
        }
    }

    /// The keyword mask width. 64 buckets, one `u64`. Collisions cost bytes
    /// read, never a wrong answer: the mask is a superset of the term set, so
    /// a clear bit proves the term is absent and a set bit proves nothing.
    pub const MASK_BITS: u32 = 64;

    fn tokens(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase)
            .collect()
    }

    fn term_bit(term: &str) -> u64 {
        let h = hashtrinity::crypto::blake3(term.as_bytes());
        1u64 << (u32::from(h[0]) % MASK_BITS)
    }

    /// The recorded mask of a body — OR over its tokens.
    pub fn text_mask(text: &str) -> u64 {
        tokens(text).iter().fold(0u64, |m, t| m | term_bit(t))
    }

    /// The mask of a query — OR over its terms. `mask & query_mask == 0`
    /// proves no term occurs anywhere under the partition (Gates: SELECT is
    /// AND, and the gate here is AND-is-zero).
    pub fn query_mask(terms: &[String]) -> u64 {
        terms.iter().fold(0u64, |m, t| m | text_mask(t))
    }

    // ── the query is data ─────────────────────────────────────────────────

    /// One scoped retrieval, expressed entirely as data. Scope, predicate,
    /// window, and both boosts are parameters — there is no second code path
    /// for "keyword search" versus "recent search"; setting a weight to zero
    /// turns that term off.
    #[derive(Clone, Debug, Default)]
    pub struct DrawerQuery {
        /// The ref namespace root — a wing id or a room id. The search never
        /// leaves this subtree.
        pub scope: String,
        /// The predicate. Empty means "everything in the window".
        pub terms: Vec<String>,
        /// Inclusive window. `0` is unbounded on that side.
        pub since: u64,
        pub until: u64,
        /// The reference point for the temporal-proximity boost.
        pub now: u64,
        /// The boost halves every `half_life`. `0` disables the boost.
        pub half_life: u64,
        pub recency_weight: u64,
        pub keyword_weight: u64,
        /// When set, every room is additionally gated by the monotone rule:
        /// `check(room, subject, capability)`. A room the subject cannot reach
        /// is pruned whole — and soundly, because the rule already guarantees
        /// no descendant can reach it either.
        pub subject: String,
        pub capability: String,
        /// `0` returns every hit.
        pub limit: usize,
    }

    #[derive(Clone, Debug)]
    pub struct DrawerHit {
        pub drawer: Drawer,
        pub score: u64,
    }

    /// What a scoped search returns — the hits, and the receipts that prove
    /// the pruned subtrees were never opened.
    #[derive(Clone, Debug, Default)]
    pub struct ScopedSearch {
        pub hits: Vec<DrawerHit>,
        /// Subtree roots proven unable to match, from recorded stats alone.
        pub pruned: Vec<String>,
        /// Room heads read — the recorded partition metadata, never content.
        pub heads_read: usize,
        /// Drawer manifests read. A pruned subtree contributes none.
        pub manifests_read: usize,
        /// Verbatim bodies read. A pruned subtree contributes none.
        pub bodies_read: usize,
    }

    /// A room's head — `room.tsv` only. Identity, place in the tree, and the
    /// rolled-up bounds of every drawer in its subtree. This is the partition
    /// metadata a prune is allowed to read.
    #[derive(Clone, Debug)]
    pub struct RoomHead {
        pub id: String,
        pub title: String,
        pub kind: RoomKind,
        pub parent_id: String,
        pub stats: DrawerStats,
    }

    #[derive(Clone, Debug)]
    pub struct KeyEntry {
        pub name: String,
        pub value: String,
    }

    #[derive(Clone, Debug)]
    pub struct Cron {
        pub id: String,
        pub schedule: String,
        pub command: String,
    }

    #[derive(Clone, Debug)]
    pub struct InstalledTool {
        pub id: String,
        pub version: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TrainStatus {
        Scheduled,
        Arrived,
    }

    impl TrainStatus {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Scheduled => "scheduled",
                Self::Arrived => "arrived",
            }
        }

        fn parse(s: &str) -> Self {
            match s {
                "arrived" => Self::Arrived,
                _ => Self::Scheduled,
            }
        }
    }

    /// The release train — the kairos and arete instruments. Runs board a
    /// train; the train arrives on its date; the Ship gate closes when the
    /// run's train has arrived and the claim survived the refuter.
    #[derive(Clone, Debug)]
    pub struct Train {
        pub id: String,
        pub date: u64,
        pub status: TrainStatus,
        pub finished_at: u64,
    }

    /// One durable scope — a node in the org tree.
    #[derive(Clone, Debug)]
    pub struct Room {
        pub id: String,
        pub title: String,
        pub kind: RoomKind,
        pub parent_id: String,
        pub grants: Table<String, Grant>,
        pub runs: Table<String, Run>,
        pub decisions: Table<String, Decision>,
        pub findings: Table<String, Finding>,
        pub corrections: Table<String, Correction>,
        pub keychain: Table<String, KeyEntry>,
        pub crons: Table<String, Cron>,
        pub tools: Table<String, InstalledTool>,
        pub trains: Table<String, Train>,
        /// The drawer manifest — metadata only. The verbatim bodies live
        /// content-addressed in the store, one object per distinct body.
        pub drawers: Table<String, Drawer>,
        /// The rolled-up bounds of every drawer in this room *and every room
        /// below it*. Maintained by the fold in `put_drawer`, read by the
        /// prune in `scoped_search`.
        pub stats: DrawerStats,
    }

    impl Room {
        pub fn new(id: String, title: String, kind: RoomKind, parent_id: String) -> Self {
            Self {
                id,
                title,
                kind,
                parent_id,
                drawers: Table::new(),
                stats: DrawerStats::default(),
                grants: Table::new(),
                runs: Table::new(),
                decisions: Table::new(),
                findings: Table::new(),
                corrections: Table::new(),
                keychain: Table::new(),
                crons: Table::new(),
                tools: Table::new(),
                trains: Table::new(),
            }
        }
    }

    // ── the session ───────────────────────────────────────────────────────

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SessionKind {
        Arc,
        Refuter,
        Operator,
        Agent,
    }

    impl SessionKind {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Arc => "arc",
                Self::Refuter => "refuter",
                Self::Operator => "operator",
                Self::Agent => "agent",
            }
        }

        fn parse(s: &str) -> Self {
            match s {
                "refuter" => Self::Refuter,
                "operator" => Self::Operator,
                "agent" => Self::Agent,
                _ => Self::Arc,
            }
        }
    }

    #[derive(Clone, Debug)]
    pub struct Session {
        pub room_id: String,
        pub run_id: String,
        pub kind: SessionKind,
        pub opened_at: u64,
    }

    /// What a session receives at open — the record, never the working context.
    #[derive(Clone, Debug)]
    pub struct RoomRecord {
        pub room: Room,
    }

    #[derive(Clone, Debug)]
    pub struct SessionRecord {
        pub session: Session,
        pub record: RoomRecord,
    }

    // ── the store ─────────────────────────────────────────────────────────

    pub fn default_data_dir() -> PathBuf {
        plane_data_dir("rooms")
    }

    #[derive(Debug)]
    pub enum RoomError {
        Io(io::Error),
        NotFound(String),
        MonotoneDenied {
            subject: String,
            capability: String,
            room_id: String,
        },
        AmbiguousRun(String),
        MissingRun(String),
        SessionOpen(String),
        PromotionDenied(String),
        SeedDenied(String),
        DrawerDenied(String),
    }

    impl std::fmt::Display for RoomError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Io(e) => write!(f, "{e}"),
                Self::NotFound(id) => write!(f, "no room or run named {id}"),
                Self::MonotoneDenied { subject, capability, room_id } => {
                    write!(
                        f,
                        "monotone rule: {capability} is not effective at parent of {room_id}; grant to {subject} refused"
                    )
                }
                Self::AmbiguousRun(prefix) => write!(f, "run_id prefix {prefix} matches more than one run"),
                Self::MissingRun(id) => write!(f, "no run resolves from {id}"),
                Self::SessionOpen(room_id) => write!(f, "cannot open a session in {room_id}: {room_id} has no company or bet room in its chain"),
                Self::PromotionDenied(gates) => write!(f, "promotion refused: {gates}"),
                Self::SeedDenied(reason) => write!(f, "seed refused: {reason}"),
                Self::DrawerDenied(reason) => write!(f, "drawer refused: {reason}"),
            }
        }
    }

    impl From<io::Error> for RoomError {
        fn from(e: io::Error) -> Self {
            Self::Io(e)
        }
    }

    /// The room store — one directory of room files under the data root.
    pub struct RoomStore {
        data_dir: PathBuf,
    }

    // ── section 7.2: the promotion gates ──

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PromotionGate {
        RunResolves,
        ClaimSurvivedRefuter,
        LineageNamesSource,
        LevelGrantsMove,
    }

    impl PromotionGate {
        pub fn label(self) -> &'static str {
            match self {
                Self::RunResolves => "run resolves",
                Self::ClaimSurvivedRefuter => "claim survived the refuter",
                Self::LineageNamesSource => "lineage names the source run",
                Self::LevelGrantsMove => "the level grants the move",
            }
        }
    }

    #[derive(Clone, Debug)]
    pub struct PromotionVerdict {
        pub pass: bool,
        pub failed: Vec<PromotionGate>,
    }

    impl RoomStore {
        pub fn open(data_dir: PathBuf) -> Self {
            Self { data_dir }
        }

        pub fn data_dir(&self) -> &PathBuf {
            &self.data_dir
        }

        fn room_dir(&self, id: &str) -> PathBuf {
            self.data_dir.join("rooms").join(id)
        }

        pub fn create_room(
            &mut self,
            id: String,
            title: String,
            kind: RoomKind,
            parent_id: String,
        ) -> Result<Room, RoomError> {
            let room = Room::new(id, title, kind, parent_id);
            self.save_room(&room)?;
            Ok(room)
        }

        /// Read a room's head — `room.tsv` and nothing else. Identity, place
        /// in the tree, and the rolled-up drawer bounds. This is the recorded
        /// partition metadata `scoped_search` prunes from; it touches no
        /// manifest and no verbatim byte.
        pub fn load_head(&self, id: &str) -> Result<RoomHead, RoomError> {
            let line = fs::read_to_string(self.room_dir(id).join("room.tsv"))
                .map_err(RoomError::Io)?
                .lines()
                .next()
                .map(split_line)
                .unwrap_or_default();
            Ok(RoomHead {
                id: field(&line, 0).unwrap_or(id).to_string(),
                title: field(&line, 1).unwrap_or(id).to_string(),
                kind: RoomKind::parse(field(&line, 2).unwrap_or("person")),
                parent_id: field(&line, 3).unwrap_or("").to_string(),
                stats: DrawerStats {
                    min_at: field(&line, 4)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(u64::MAX),
                    max_at: parse_u64(field(&line, 5)),
                    mask: parse_u64(field(&line, 6)),
                },
            })
        }

        pub fn load_room(&self, id: &str) -> Result<Room, RoomError> {
            let dir = self.room_dir(id);
            let head = self.load_head(id)?;
            let mut room = Room::new(head.id, head.title, head.kind, head.parent_id);
            room.stats = head.stats;
            for row in read_rows(&dir.join("drawers.tsv"))? {
                let drawer = Drawer {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    room_id: field(&row, 1).unwrap_or(id).to_string(),
                    title: field(&row, 2).unwrap_or("").to_string(),
                    run_id: field(&row, 3).unwrap_or("").to_string(),
                    at: parse_u64(field(&row, 4)),
                    mask: parse_u64(field(&row, 5)),
                    len: parse_u64(field(&row, 6)),
                };
                if !drawer.id.is_empty() {
                    // The merge is idempotent, so re-folding the local manifest
                    // on every load is free — and it keeps the recorded bounds a
                    // true over-approximation even if a head was written by an
                    // older build that had no stats columns.
                    room.stats = room.stats.merge(DrawerStats::of(drawer.at, drawer.mask));
                    room.drawers.put(drawer.id.clone(), drawer);
                }
            }
            for row in read_rows(&dir.join("grants.tsv"))? {
                let grant = Grant {
                    subject: field(&row, 0).unwrap_or("").to_string(),
                    capability: field(&row, 1).unwrap_or("").to_string(),
                    granted_by: field(&row, 2).unwrap_or("").to_string(),
                    revoked: parse_bool(field(&row, 3)),
                };
                if !grant.subject.is_empty() && !grant.capability.is_empty() {
                    room.grants.put(grant_identity(&grant), grant);
                }
            }
            for row in read_rows(&dir.join("runs.tsv"))? {
                let run = Run {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    room_id: field(&row, 1).unwrap_or(id).to_string(),
                    arc: field(&row, 2).unwrap_or("").to_string(),
                    claim: field(&row, 3).unwrap_or("").to_string(),
                    parent_run_id: field(&row, 4).unwrap_or("").to_string(),
                    status: RunStatus::parse(field(&row, 5).unwrap_or("running")),
                    started_at: parse_u64(field(&row, 6)),
                    finished_at: parse_u64(field(&row, 7)),
                    cost_cents: parse_u64(field(&row, 8)),
                    summary: field(&row, 9).unwrap_or("").to_string(),
                    train_id: field(&row, 10).unwrap_or("").to_string(),
                };
                if !run.id.is_empty() {
                    room.runs.put(run.id.clone(), run);
                }
            }
            for row in read_rows(&dir.join("decisions.tsv"))? {
                let decision = Decision {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    kind: field(&row, 1).unwrap_or("").to_string(),
                    text: field(&row, 2).unwrap_or("").to_string(),
                    at: parse_u64(field(&row, 3)),
                };
                if !decision.id.is_empty() {
                    room.decisions.put(decision.id.clone(), decision);
                }
            }
            for row in read_rows(&dir.join("findings.tsv"))? {
                let finding = Finding {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    run_id: field(&row, 1).unwrap_or("").to_string(),
                    text: field(&row, 2).unwrap_or("").to_string(),
                    at: parse_u64(field(&row, 3)),
                };
                if !finding.id.is_empty() {
                    room.findings.put(finding.id.clone(), finding);
                }
            }
            for row in read_rows(&dir.join("corrections.tsv"))? {
                let correction = Correction {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    run_id: field(&row, 1).unwrap_or("").to_string(),
                    text: field(&row, 2).unwrap_or("").to_string(),
                    at: parse_u64(field(&row, 3)),
                };
                if !correction.id.is_empty() {
                    room.corrections.put(correction.id.clone(), correction);
                }
            }
            for row in read_rows(&dir.join("keychain.tsv"))? {
                let entry = KeyEntry {
                    name: field(&row, 0).unwrap_or("").to_string(),
                    value: field(&row, 1).unwrap_or("").to_string(),
                };
                if !entry.name.is_empty() {
                    room.keychain.put(entry.name.clone(), entry);
                }
            }
            for row in read_rows(&dir.join("crons.tsv"))? {
                let cron = Cron {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    schedule: field(&row, 1).unwrap_or("").to_string(),
                    command: field(&row, 2).unwrap_or("").to_string(),
                };
                if !cron.id.is_empty() {
                    room.crons.put(cron.id.clone(), cron);
                }
            }
            for row in read_rows(&dir.join("tools.tsv"))? {
                let tool = InstalledTool {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    version: field(&row, 1).unwrap_or("").to_string(),
                };
                if !tool.id.is_empty() {
                    room.tools.put(tool.id.clone(), tool);
                }
            }
            for row in read_rows(&dir.join("trains.tsv"))? {
                let train = Train {
                    id: field(&row, 0).unwrap_or("").to_string(),
                    date: parse_u64(field(&row, 1)),
                    status: TrainStatus::parse(field(&row, 2).unwrap_or("scheduled")),
                    finished_at: parse_u64(field(&row, 3)),
                };
                if !train.id.is_empty() {
                    room.trains.put(train.id.clone(), train);
                }
            }
            Ok(room)
        }

        pub fn save_room(&self, room: &Room) -> Result<(), RoomError> {
            let dir = self.room_dir(&room.id);
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("room.tsv"),
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    enc(&room.id),
                    enc(&room.title),
                    enc(room.kind.as_str()),
                    enc(&room.parent_id),
                    room.stats.min_at,
                    room.stats.max_at,
                    room.stats.mask
                ),
            )?;
            write_rows(
                &dir.join("drawers.tsv"),
                room.drawers.iter().map(|(_, d)| {
                    vec![
                        d.id.clone(),
                        d.room_id.clone(),
                        d.title.clone(),
                        d.run_id.clone(),
                        d.at.to_string(),
                        d.mask.to_string(),
                        d.len.to_string(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("grants.tsv"),
                room.grants.iter().map(|(_, g)| {
                    vec![
                        g.subject.clone(),
                        g.capability.clone(),
                        g.granted_by.clone(),
                        bool_s(g.revoked).to_string(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("runs.tsv"),
                room.runs.iter().map(|(_, r)| {
                    vec![
                        r.id.clone(),
                        r.room_id.clone(),
                        r.arc.clone(),
                        r.claim.clone(),
                        r.parent_run_id.clone(),
                        r.status.as_str().to_string(),
                        r.started_at.to_string(),
                        r.finished_at.to_string(),
                        r.cost_cents.to_string(),
                        r.summary.clone(),
                        r.train_id.clone(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("decisions.tsv"),
                room.decisions.iter().map(|(_, d)| {
                    vec![
                        d.id.clone(),
                        d.kind.clone(),
                        d.text.clone(),
                        d.at.to_string(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("findings.tsv"),
                room.findings.iter().map(|(_, f)| {
                    vec![
                        f.id.clone(),
                        f.run_id.clone(),
                        f.text.clone(),
                        f.at.to_string(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("corrections.tsv"),
                room.corrections.iter().map(|(_, c)| {
                    vec![
                        c.id.clone(),
                        c.run_id.clone(),
                        c.text.clone(),
                        c.at.to_string(),
                    ]
                }),
            )?;
            write_rows(
                &dir.join("keychain.tsv"),
                room.keychain
                    .iter()
                    .map(|(_, k)| vec![k.name.clone(), k.value.clone()]),
            )?;
            write_rows(
                &dir.join("crons.tsv"),
                room.crons
                    .iter()
                    .map(|(_, c)| vec![c.id.clone(), c.schedule.clone(), c.command.clone()]),
            )?;
            write_rows(
                &dir.join("tools.tsv"),
                room.tools
                    .iter()
                    .map(|(_, t)| vec![t.id.clone(), t.version.clone()]),
            )?;
            write_rows(
                &dir.join("trains.tsv"),
                room.trains.iter().map(|(_, t)| {
                    vec![
                        t.id.clone(),
                        t.date.to_string(),
                        t.status.as_str().to_string(),
                        t.finished_at.to_string(),
                    ]
                }),
            )?;
            Ok(())
        }

        // ── item 2: the monotone permission rule ──

        /// True when `subject` holds `capability` at `room_id` and at every
        /// ancestor. The child cannot widen the parent: a local grant counts
        /// only inside the parent's envelope, and nothing flows down uninvited.
        ///
        /// One rule, one implementation — the wing level is not a second code
        /// path, it is one more link in the same parent chain. Reads the head
        /// and `grants.tsv` only, so gating a scoped search on this never
        /// opens a drawer manifest (let alone a body).
        ///
        /// Corollary the prune leans on: because the rule is a conjunction
        /// over the whole chain, a subject that fails here fails at *every*
        /// descendant, so a denied room can be skipped as a whole subtree.
        pub fn check(&self, room_id: &str, subject: &str, capability: &str) -> Result<bool, RoomError> {
            if room_id.is_empty() {
                return Ok(false);
            }
            let head = self.load_head(room_id)?;
            let mut local = false;
            for row in read_rows(&self.room_dir(room_id).join("grants.tsv"))? {
                if field(&row, 0) == Some(subject) && field(&row, 1) == Some(capability) {
                    local = !parse_bool(field(&row, 3));
                    break;
                }
            }
            if !local {
                return Ok(false);
            }
            if head.parent_id.is_empty() {
                Ok(true)
            } else {
                self.check(&head.parent_id, subject, capability)
            }
        }

        /// Grant `capability` to `subject` at `room_id`, enforcing the
        /// monotone rule. The grant is refused when the parent does not
        /// already hold the capability effective.
        pub fn grant(
            &mut self,
            room_id: &str,
            subject: &str,
            capability: &str,
            granted_by: &str,
        ) -> Result<Grant, RoomError> {
            let parent_holds = {
                let room = self.load_room(room_id)?;
                if room.parent_id.is_empty() {
                    true
                } else {
                    self.check(&room.parent_id, subject, capability)?
                }
            };
            if !parent_holds {
                return Err(RoomError::MonotoneDenied {
                    subject: subject.to_string(),
                    capability: capability.to_string(),
                    room_id: room_id.to_string(),
                });
            }
            let mut room = self.load_room(room_id)?;
            let grant = Grant {
                subject: subject.to_string(),
                capability: capability.to_string(),
                granted_by: granted_by.to_string(),
                revoked: false,
            };
            room.grants.put(grant_identity(&grant), grant.clone());
            self.save_room(&room)?;
            Ok(grant)
        }

        pub fn revoke(
            &mut self,
            room_id: &str,
            subject: &str,
            capability: &str,
            revoked_by: &str,
        ) -> Result<Grant, RoomError> {
            let mut room = self.load_room(room_id)?;
            let key = grant_identity(&Grant {
                subject: subject.to_string(),
                capability: capability.to_string(),
                granted_by: revoked_by.to_string(),
                revoked: false,
            });
            let mut grant =
                room.grants.get(&key).cloned().ok_or_else(|| {
                    RoomError::NotFound(format!("{subject} {capability} in {room_id}"))
                })?;
            grant.revoked = true;
            room.grants.put(key, grant.clone());
            self.save_room(&room)?;
            Ok(grant)
        }

        // ── item 1: the run entity and the run_id resolver ──

        pub fn create_run(
            &mut self,
            room_id: &str,
            arc: &str,
            claim: &str,
            parent_run_id: &str,
            at: u64,
        ) -> Result<Run, RoomError> {
            let mut room = self.load_room(room_id)?;
            let id = format!("run-{arc}-{at}");
            let run = Run {
                id: id.clone(),
                room_id: room_id.to_string(),
                arc: arc.to_string(),
                claim: claim.to_string(),
                parent_run_id: parent_run_id.to_string(),
                status: RunStatus::Running,
                started_at: at,
                finished_at: 0,
                cost_cents: 0,
                summary: String::new(),
                train_id: String::new(),
            };
            room.runs.put(id, run.clone());
            self.save_room(&room)?;
            Ok(run)
        }

        pub fn finish_run(
            &mut self,
            run_id: &str,
            ok: bool,
            summary: &str,
            cost_cents: u64,
            at: u64,
        ) -> Result<Run, RoomError> {
            let run = self.resolve_run(run_id)?;
            let mut room = self.load_room(&run.room_id)?;
            let mut run = room
                .runs
                .get(&run.id)
                .cloned()
                .ok_or_else(|| RoomError::MissingRun(run_id.to_string()))?;
            run.status = if ok {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed
            };
            run.finished_at = at;
            run.summary = summary.to_string();
            run.cost_cents = cost_cents;
            room.runs.put(run.id.clone(), run.clone());
            self.save_room(&room)?;
            Ok(run)
        }

        /// The Steward's instrument. Resolve a `run_id` or a unique prefix of
        /// one across the whole store. Ambiguity and absence are errors.
        pub fn resolve_run(&self, id_or_prefix: &str) -> Result<Run, RoomError> {
            let mut matches: Vec<Run> = Vec::new();
            let rooms_dir = self.data_dir.join("rooms");
            let entries = match fs::read_dir(&rooms_dir) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(RoomError::MissingRun(id_or_prefix.to_string()))
                }
                Err(e) => return Err(RoomError::Io(e)),
            };
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let room = match self.load_room(entry.file_name().to_string_lossy().as_ref()) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                for (_, run) in room.runs.iter() {
                    if run.id == id_or_prefix {
                        return Ok(run.clone());
                    }
                    if run.id.starts_with(id_or_prefix) {
                        matches.push(run.clone());
                    }
                }
            }
            match matches.len() {
                0 => Err(RoomError::MissingRun(id_or_prefix.to_string())),
                1 => Ok(matches.remove(0)),
                _ => Err(RoomError::AmbiguousRun(id_or_prefix.to_string())),
            }
        }

        pub fn record(&self, room_id: &str) -> Result<RoomRecord, RoomError> {
            Ok(RoomRecord {
                room: self.load_room(room_id)?,
            })
        }

        // ── item 4: the fresh-arc session bootstrap ──

        /// Open a session against a room. The bootstrap opens a fresh run for
        /// the arc (item 1) and returns the room record. The working context
        /// does not come down — the record only. The kind (section 8.3) names
        /// the budget rule; the guard decides the budget itself.
        pub fn open_session(
            &mut self,
            room_id: &str,
            arc: &str,
            parent_run_id: &str,
            kind: SessionKind,
            at: u64,
        ) -> Result<SessionRecord, RoomError> {
            let room = self.load_room(room_id)?;
            if room.kind != RoomKind::Company && room.kind != RoomKind::Bet {
                return Err(RoomError::SessionOpen(room_id.to_string()));
            }
            let run = self.create_run(room_id, arc, "", parent_run_id, at)?;
            let record = self.record(room_id)?;
            Ok(SessionRecord {
                session: Session {
                    room_id: room_id.to_string(),
                    run_id: run.id,
                    kind,
                    opened_at: at,
                },
                record,
            })
        }

        /// The close rule. Commit a finding to the room; the commit carries a
        /// `run_id`.
        pub fn commit_finding(
            &mut self,
            session: &Session,
            text: &str,
            at: u64,
        ) -> Result<Finding, RoomError> {
            let mut room = self.load_room(&session.room_id)?;
            if room.runs.get(&session.run_id).is_none() {
                return Err(RoomError::MissingRun(session.run_id.clone()));
            }
            let id = format!("finding-{}-{}", session.run_id, at);
            let finding = Finding {
                id: id.clone(),
                run_id: session.run_id.clone(),
                text: text.to_string(),
                at,
            };
            room.findings.put(id, finding.clone());
            self.save_room(&room)?;
            Ok(finding)
        }

        pub fn record_decision(
            &mut self,
            room_id: &str,
            kind: &str,
            text: &str,
            at: u64,
        ) -> Result<Decision, RoomError> {
            let mut room = self.load_room(room_id)?;
            let id = format!("decision-{kind}-{at}");
            let decision = Decision {
                id: id.clone(),
                kind: kind.to_string(),
                text: text.to_string(),
                at,
            };
            room.decisions.put(id, decision.clone());
            self.save_room(&room)?;
            Ok(decision)
        }

        /// The four gates a finding must pass to move up a level. The run
        /// resolves. The claim survives the refuter. The lineage names the
        /// source run. The level grants the move. The company accepts only
        /// findings with runs.
        pub fn promotion_gates(
            &self,
            finding: &Finding,
            to_room_id: &str,
        ) -> Result<PromotionVerdict, RoomError> {
            let mut failed = Vec::new();
            let run = match self.resolve_run(&finding.run_id) {
                Ok(run) => run,
                Err(_) => {
                    failed.push(PromotionGate::RunResolves);
                    return Ok(PromotionVerdict {
                        pass: false,
                        failed,
                    });
                }
            };
            if run.status != RunStatus::Succeeded {
                failed.push(PromotionGate::ClaimSurvivedRefuter);
            }
            if run.parent_run_id.is_empty() || self.resolve_run(&run.parent_run_id).is_err() {
                failed.push(PromotionGate::LineageNamesSource);
            }
            if !self.check(to_room_id, &run.room_id, "promote")? {
                failed.push(PromotionGate::LevelGrantsMove);
            }
            Ok(PromotionVerdict {
                pass: failed.is_empty(),
                failed,
            })
        }

        /// Promote a finding to the room above. All four gates must pass. The
        /// copy keeps the run_id — the company accepts only findings with
        /// runs. The move is recorded as a decision in the target room.
        pub fn promote_finding(
            &mut self,
            finding_id: &str,
            to_room_id: &str,
            at: u64,
        ) -> Result<Finding, RoomError> {
            let (source, finding) = self
                .find_finding(finding_id)
                .ok_or_else(|| RoomError::NotFound(finding_id.to_string()))?;
            let verdict = self.promotion_gates(&finding, to_room_id)?;
            if !verdict.pass {
                let labels: Vec<&str> = verdict.failed.iter().map(|g| g.label()).collect();
                return Err(RoomError::PromotionDenied(labels.join(", ")));
            }
            let mut target = self.load_room(to_room_id)?;
            target.findings.put(finding.id.clone(), finding.clone());
            self.save_room(&target)?;
            self.record_decision(
                to_room_id,
                "promotion",
                &format!("finding {} from room {source}", finding.id),
                at,
            )?;
            Ok(finding)
        }

        /// Find a finding by id across every room in the store.
        pub fn find_finding(&self, finding_id: &str) -> Option<(String, Finding)> {
            let rooms_dir = self.data_dir.join("rooms");
            let entries = fs::read_dir(&rooms_dir).ok()?;
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let id = entry.file_name().to_string_lossy().to_string();
                let room = match self.load_room(&id) {
                    Ok(room) => room,
                    Err(_) => continue,
                };
                if let Some(finding) = room.findings.get(&finding_id.to_string()) {
                    return Some((id, finding.clone()));
                }
            }
            None
        }

        pub fn record_correction(
            &mut self,
            session: &Session,
            text: &str,
            at: u64,
        ) -> Result<Correction, RoomError> {
            let mut room = self.load_room(&session.room_id)?;
            if room.runs.get(&session.run_id).is_none() {
                return Err(RoomError::MissingRun(session.run_id.clone()));
            }
            let id = format!("correction-{}-{}", session.run_id, at);
            let correction = Correction {
                id: id.clone(),
                run_id: session.run_id.clone(),
                text: text.to_string(),
                at,
            };
            room.corrections.put(id, correction.clone());
            self.save_room(&room)?;
            Ok(correction)
        }
    }

    fn grant_identity(grant: &Grant) -> String {
        format!("{}#{}", grant.subject, grant.capability)
    }

    // ── wings, drawers, and scoped retrieval ──────────────────────────────
    //
    // MemPalace's three levels, built on the three faces already here. The
    // wing is a room — the STORE face, one more named ref in the same tree.
    // The drawer is the STORE face too, keyed by its own content hash so the
    // same body is one object. The scoped search is SELECT over that ref
    // namespace with a prune in front of it, and the stats rollup that makes
    // the prune possible is FOLD.

    /// The content address of a body — BLAKE3, hex. The same bytes always
    /// name the same object, so a drawer filed twice is stored once.
    pub fn content_address(bytes: &[u8]) -> String {
        hashtrinity::crypto::blake3(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// `canPrunePartition` — prove from the **recorded** bounds alone that a
    /// partition cannot match, and skip its bytes. Every clause is an
    /// endpoint test or a gate, never a point estimate:
    ///
    /// - the interval is inverted → nothing was ever folded in;
    /// - `max_at < since` / `min_at > until` → the whole subtree lies outside
    ///   the window, from its endpoints;
    /// - `mask & query_mask == 0` → not one query term can occur anywhere
    ///   under this partition, because a present term always sets its bit.
    ///
    /// Every clause is one-sided: a prune is a proof of absence, and a
    /// collision only ever costs bytes read.
    pub fn can_prune(stats: DrawerStats, q: &DrawerQuery, qm: u64) -> bool {
        if stats.is_empty() {
            return true;
        }
        if q.since != 0 && stats.max_at < q.since {
            return true;
        }
        if q.until != 0 && stats.min_at > q.until {
            return true;
        }
        qm != 0 && stats.mask & qm == 0
    }

    /// The temporal-proximity boost — halve every `half_life`. A weight or a
    /// half-life of zero turns the term off; that is the parameter, not a
    /// branch in the caller.
    fn recency_boost(at: u64, q: &DrawerQuery) -> u64 {
        if q.half_life == 0 || q.recency_weight == 0 {
            return 0;
        }
        let halvings = q.now.saturating_sub(at) / q.half_life;
        if halvings >= 63 {
            0
        } else {
            q.recency_weight >> halvings
        }
    }

    /// Guard against a malformed parent chain (a cycle written by hand).
    const MAX_DEPTH: usize = 64;

    impl RoomStore {
        /// Create a wing — a person or a project. A wing is a room; the only
        /// thing that differs is the kind, and what the kind buys is the
        /// level discipline (`put_drawer` refuses a wing) and a coarser
        /// partition for the prune to reject in one test.
        pub fn create_wing(
            &mut self,
            id: String,
            title: String,
            parent_id: String,
        ) -> Result<Room, RoomError> {
            self.create_room(id, title, RoomKind::Wing, parent_id)
        }

        /// Where a drawer's verbatim bytes live — one file per distinct body,
        /// named by its own hash.
        fn drawer_path(&self, drawer_id: &str) -> PathBuf {
            self.data_dir.join("drawers").join(drawer_id)
        }

        /// File content in a room's drawer, **verbatim**. The body is stored
        /// byte-for-byte, never summarized and never re-encoded — the TSV
        /// escaping applies to the manifest row, not to the object.
        ///
        /// Immutable and deduped: the id is the content hash, so re-filing the
        /// same body writes nothing and yields the same drawer.
        ///
        /// Folds the new bounds into this room and every ancestor at O(depth)
        /// — the streaming law. `key(rest ++ flaw) = key rest + key flaw`
        /// holds because the merge is min/max/OR, so the rest is certified
        /// once and never re-scanned.
        pub fn put_drawer(
            &mut self,
            room_id: &str,
            title: &str,
            body: &str,
            run_id: &str,
            at: u64,
        ) -> Result<Drawer, RoomError> {
            let mut room = self.load_room(room_id)?;
            if room.kind == RoomKind::Wing {
                return Err(RoomError::DrawerDenied(format!(
                    "{room_id} is a wing; drawers file in rooms, not wings"
                )));
            }
            let id = content_address(body.as_bytes());
            let objects = self.data_dir.join("drawers");
            fs::create_dir_all(&objects)?;
            let path = objects.join(&id);
            if !path.exists() {
                fs::write(&path, body.as_bytes())?;
            }
            let drawer = Drawer {
                id: id.clone(),
                room_id: room_id.to_string(),
                title: title.to_string(),
                run_id: run_id.to_string(),
                at,
                mask: text_mask(body),
                len: body.len() as u64,
            };
            let seed = DrawerStats::of(at, drawer.mask);
            room.drawers.put(id, drawer.clone());
            room.stats = room.stats.merge(seed);
            let mut parent = room.parent_id.clone();
            self.save_room(&room)?;
            for _ in 0..MAX_DEPTH {
                if parent.is_empty() {
                    break;
                }
                let mut up = self.load_room(&parent)?;
                up.stats = up.stats.merge(seed);
                parent = up.parent_id.clone();
                self.save_room(&up)?;
            }
            Ok(drawer)
        }

        /// Read a drawer's verbatim body. The **only** path in this module
        /// that touches content bytes — which is what makes the prune
        /// receipts in [`ScopedSearch`] mean something.
        pub fn drawer_body(&self, drawer_id: &str) -> Result<String, RoomError> {
            fs::read_to_string(self.drawer_path(drawer_id)).map_err(RoomError::Io)
        }

        /// Every room's head — the recorded partition metadata, no manifests
        /// and no bodies.
        pub fn heads(&self) -> Result<Vec<RoomHead>, RoomError> {
            let rooms_dir = self.data_dir.join("rooms");
            let entries = match fs::read_dir(&rooms_dir) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(RoomError::Io(e)),
            };
            let mut out = Vec::new();
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                if let Ok(head) = self.load_head(entry.file_name().to_string_lossy().as_ref()) {
                    out.push(head);
                }
            }
            out.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(out)
        }

        /// The scoped search — SELECT over one subtree of the ref namespace,
        /// with `can_prune` in front of every descent.
        ///
        /// The scope is what MemPalace's numbers come from: the corpus is
        /// never flat, the search starts at a wing or a room and cannot leave
        /// it. What it reads is receipted — a subtree the recorded stats
        /// reject contributes nothing to `manifests_read` or `bodies_read`.
        ///
        /// Ranking is the FOLD face: `acc[drawer] = acc[drawer] + boost`, and
        /// `+` is associative and commutative, so the order rooms are visited
        /// in cannot change a score. The first boost seeds the entry; there is
        /// no identity to supply and no last-write-wins.
        pub fn scoped_search(&self, q: &DrawerQuery) -> Result<ScopedSearch, RoomError> {
            let heads = self.heads()?;
            let mut out = ScopedSearch {
                heads_read: heads.len(),
                ..Default::default()
            };
            let root = heads
                .iter()
                .find(|h| h.id == q.scope)
                .ok_or_else(|| RoomError::NotFound(q.scope.clone()))?
                .clone();

            let qm = query_mask(&q.terms);
            let want: Vec<String> = q.terms.iter().flat_map(|t| tokens(t)).collect();
            let mut acc: Table<String, DrawerHit> = Table::new();
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                // Endpoint test on the ROLLED-UP stats: rejecting a wing here
                // rejects every room under it, because the rollup dominates
                // each descendant's bounds.
                if can_prune(node.stats, q, qm) {
                    out.pruned.push(node.id);
                    continue;
                }
                // The monotone rule as a prune. Denied at this node ⇒ denied
                // at every descendant, so the whole subtree is skipped and its
                // manifests stay closed.
                if !q.subject.is_empty() && !self.check(&node.id, &q.subject, &q.capability)? {
                    out.pruned.push(node.id);
                    continue;
                }
                let room = self.load_room(&node.id)?;
                out.manifests_read += 1;
                for (_, drawer) in room.drawers.iter() {
                    // The same gate one level down — a drawer the manifest
                    // alone rules out never has its body opened.
                    if can_prune(DrawerStats::of(drawer.at, drawer.mask), q, qm) {
                        continue;
                    }
                    let body = self.drawer_body(&drawer.id)?;
                    out.bodies_read += 1;
                    let body_tokens = tokens(&body);
                    let hits: u64 = want
                        .iter()
                        .map(|w| body_tokens.iter().filter(|t| *t == w).count() as u64)
                        .sum();
                    if !want.is_empty() && hits == 0 {
                        continue;
                    }
                    let boost = q.keyword_weight * hits + recency_boost(drawer.at, q);
                    let score = acc
                        .get(&drawer.id)
                        .map_or(boost, |prior| prior.score + boost);
                    acc.put(
                        drawer.id.clone(),
                        DrawerHit {
                            drawer: drawer.clone(),
                            score,
                        },
                    );
                }
                for child in heads.iter().filter(|h| h.parent_id == node.id) {
                    stack.push(child.clone());
                }
            }

            out.pruned.sort();
            out.hits = acc.iter().map(|(_, h)| h.clone()).collect();
            out.hits.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| a.drawer.id.cmp(&b.drawer.id))
            });
            if q.limit != 0 {
                out.hits.truncate(q.limit);
            }
            Ok(out)
        }

        /// Recompute a subtree's bounds by re-reading every manifest under it.
        /// The operating mode is the O(depth) fold in [`RoomStore::put_drawer`];
        /// this exists to *prove* the fold agrees with the re-scan, not to be
        /// called on the hot path.
        pub fn rescan_stats(&self, room_id: &str) -> Result<DrawerStats, RoomError> {
            let heads = self.heads()?;
            let mut acc = DrawerStats::default();
            let mut stack = vec![room_id.to_string()];
            while let Some(id) = stack.pop() {
                let room = self.load_room(&id)?;
                for (_, drawer) in room.drawers.iter() {
                    acc = acc.merge(DrawerStats::of(drawer.at, drawer.mask));
                }
                for child in heads.iter().filter(|h| h.parent_id == id) {
                    stack.push(child.id.clone());
                }
            }
            Ok(acc)
        }
    }

    // ── json renderers ────────────────────────────────────────────────────

    fn esc(s: &str) -> String {
        json_escape(s)
    }

    pub fn render_run(run: &Run) -> String {
        format!(
            r#"{{"id":"{}","room_id":"{}","arc":"{}","claim":"{}","parent_run_id":"{}","status":"{}","started_at":{},"finished_at":{},"cost_cents":{},"summary":"{}"}}"#,
            esc(&run.id),
            esc(&run.room_id),
            esc(&run.arc),
            esc(&run.claim),
            esc(&run.parent_run_id),
            esc(run.status.as_str()),
            run.started_at,
            run.finished_at,
            run.cost_cents,
            esc(&run.summary)
        )
    }

    /// The room record — what a session receives and what the Steward audits.
    pub fn render_json(room: &Room) -> String {
        let runs: Vec<String> = room.runs.iter().map(|(_, r)| render_run(r)).collect();
        let findings: Vec<String> = room
            .findings
            .iter()
            .map(|(_, f)| {
                format!(
                    r#"{{"id":"{}","run_id":"{}","text":"{}","at":{}}}"#,
                    esc(&f.id),
                    esc(&f.run_id),
                    esc(&f.text),
                    f.at
                )
            })
            .collect();
        let decisions: Vec<String> = room
            .decisions
            .iter()
            .map(|(_, d)| {
                format!(
                    r#"{{"id":"{}","kind":"{}","text":"{}","at":{}}}"#,
                    esc(&d.id),
                    esc(&d.kind),
                    esc(&d.text),
                    d.at
                )
            })
            .collect();
        let corrections: Vec<String> = room
            .corrections
            .iter()
            .map(|(_, c)| {
                format!(
                    r#"{{"id":"{}","run_id":"{}","text":"{}","at":{}}}"#,
                    esc(&c.id),
                    esc(&c.run_id),
                    esc(&c.text),
                    c.at
                )
            })
            .collect();
        let grants: Vec<String> = room
            .grants
            .iter()
            .map(|(_, g)| {
                format!(
                    r#"{{"subject":"{}","capability":"{}","granted_by":"{}","revoked":{}}}"#,
                    esc(&g.subject),
                    esc(&g.capability),
                    esc(&g.granted_by),
                    g.revoked
                )
            })
            .collect();
        let keychain: Vec<String> = room
            .keychain
            .iter()
            .map(|(_, k)| format!(r#"{{"name":"{}"}}"#, esc(&k.name)))
            .collect();
        let crons: Vec<String> = room
            .crons
            .iter()
            .map(|(_, c)| {
                format!(
                    r#"{{"id":"{}","schedule":"{}"}}"#,
                    esc(&c.id),
                    esc(&c.schedule)
                )
            })
            .collect();
        let tools: Vec<String> = room
            .tools
            .iter()
            .map(|(_, t)| {
                format!(
                    r#"{{"id":"{}","version":"{}"}}"#,
                    esc(&t.id),
                    esc(&t.version)
                )
            })
            .collect();
        // The drawer manifest, never the bodies — the record names what is
        // filed and where to fetch it from, and the fetch is `drawer_body`.
        let mut drawers: Vec<String> = room
            .drawers
            .iter()
            .map(|(_, d)| {
                format!(
                    r#"{{"id":"{}","title":"{}","run_id":"{}","at":{},"len":{}}}"#,
                    esc(&d.id),
                    esc(&d.title),
                    esc(&d.run_id),
                    d.at,
                    d.len
                )
            })
            .collect();
        drawers.sort();
        format!(
            r#"{{"id":"{}","title":"{}","kind":"{}","parent_id":"{}","runs":[{}],"findings":[{}],"decisions":[{}],"corrections":[{}],"grants":[{}],"keychain":[{}],"crons":[{}],"tools":[{}],"drawers":[{}]}}"#,
            esc(&room.id),
            esc(&room.title),
            esc(room.kind.as_str()),
            esc(&room.parent_id),
            runs.join(","),
            findings.join(","),
            decisions.join(","),
            corrections.join(","),
            grants.join(","),
            keychain.join(","),
            crons.join(","),
            tools.join(","),
            drawers.join(",")
        )
    }

    pub fn render_session_json(sr: &SessionRecord) -> String {
        format!(
            r#"{{"session":{{"room_id":"{}","run_id":"{}","kind":"{}","opened_at":{}}},"record":{}}}"#,
            esc(&sr.session.room_id),
            esc(&sr.session.run_id),
            esc(sr.session.kind.as_str()),
            sr.session.opened_at,
            render_json(&sr.record.room)
        )
    }

    // ── tsv helpers (mirrors of company.rs) ────────────────────────────────

    fn read_rows(path: &Path) -> io::Result<Vec<Vec<String>>> {
        match fs::read_to_string(path) {
            Ok(s) => Ok(s.lines().map(split_line).collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn split_line(line: &str) -> Vec<String> {
        line.split('\t').map(dec).collect()
    }

    fn field<'a>(row: &'a [String], i: usize) -> Option<&'a str> {
        row.get(i).map(String::as_str)
    }

    fn enc(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        out
    }

    fn dec(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    fn bool_s(v: bool) -> &'static str {
        if v {
            "true"
        } else {
            "false"
        }
    }

    fn parse_bool(v: Option<&str>) -> bool {
        matches!(v, Some("true" | "1" | "yes"))
    }

    fn parse_u64(v: Option<&str>) -> u64 {
        v.and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    fn write_rows<I>(path: &Path, rows: I) -> io::Result<()>
    where
        I: IntoIterator,
        I::Item: IntoIterator<Item = String>,
    {
        let mut lines: Vec<String> = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|f| enc(&f))
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        lines.sort();
        lines.push(String::new());
        fs::write(path, lines.join("\n"))
    }

    // ── tests ─────────────────────────────────────────────────────────────

    #[cfg(test)]
    mod tests {
        use super::*;

        struct TempDir(std::path::PathBuf);

        impl TempDir {
            fn new(tag: &str) -> Self {
                let unique = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let dir = std::env::temp_dir().join(format!("roomtest-{tag}-{unique}"));
                fs::create_dir_all(&dir).expect("create temp dir");
                TempDir(dir)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn temp_store(tag: &str) -> (TempDir, RoomStore) {
            let dir = TempDir::new(tag);
            let store = RoomStore::open(dir.0.clone());
            (dir, store)
        }

        fn seed(mut store: &mut RoomStore) {
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_room(
                    "pod-a".into(),
                    "Pod A".into(),
                    RoomKind::Pod,
                    "company".into(),
                )
                .unwrap();
            store
                .create_room(
                    "bet-1".into(),
                    "Bet 1".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
        }

        #[test]
        fn monotone_denies_child_widening() {
            let (_dir, mut store) = temp_store("monotone");
            seed(&mut store);
            store.grant("company", "alice", "run", "steward").unwrap();
            store.grant("pod-a", "alice", "run", "steward").unwrap();
            let err = store
                .grant("pod-a", "alice", "train", "steward")
                .unwrap_err();
            match err {
                RoomError::MonotoneDenied { capability, .. } => assert_eq!(capability, "train"),
                other => panic!("expected monotone deny, got {other:?}"),
            }
        }

        #[test]
        fn parent_capability_does_not_flow_down() {
            let (_dir, mut store) = temp_store("noflow");
            seed(&mut store);
            store.grant("company", "alice", "run", "steward").unwrap();
            assert!(store.check("company", "alice", "run").unwrap());
            assert!(!store.check("pod-a", "alice", "run").unwrap());
            store.grant("pod-a", "alice", "run", "steward").unwrap();
            assert!(store.check("pod-a", "alice", "run").unwrap());
        }

        #[test]
        fn revoke_denies() {
            let (_dir, mut store) = temp_store("revoke");
            seed(&mut store);
            store.grant("company", "bob", "train", "steward").unwrap();
            assert!(store.check("company", "bob", "train").unwrap());
            store.revoke("company", "bob", "train", "steward").unwrap();
            assert!(!store.check("company", "bob", "train").unwrap());
        }

        #[test]
        fn resolve_run_unique_and_ambiguous() {
            let (_dir, mut store) = temp_store("resolve");
            seed(&mut store);
            let r1 = store
                .create_run("bet-1", "arc-a", "claim a", "", 1000)
                .unwrap();
            let r2 = store
                .create_run("bet-1", "arc-b", "claim b", "", 1001)
                .unwrap();
            assert_eq!(store.resolve_run(&r1.id).unwrap().id, r1.id);
            let pref = &r1.id[..r1.id.len() - 2];
            let hit = store.resolve_run(pref).unwrap();
            assert_eq!(hit.id, r1.id);
            let r3 = store
                .create_run("bet-1", "arc-a", "claim c", "", 1002)
                .unwrap();
            assert!(r1.id.starts_with("run-arc-a-1"));
            assert!(r3.id.starts_with("run-arc-a-1"));
            assert!(matches!(
                store.resolve_run("run-arc-a-1").unwrap_err(),
                RoomError::AmbiguousRun(_)
            ));
        }

        #[test]
        fn lineage_links_parent_run() {
            let (_dir, mut store) = temp_store("lineage");
            seed(&mut store);
            let parent = store
                .create_run("bet-1", "arc-root", "claim", "", 100)
                .unwrap();
            let child = store
                .create_run("bet-1", "arc-child", "claim", &parent.id, 101)
                .unwrap();
            assert_eq!(child.parent_run_id, parent.id);
        }

        #[test]
        fn session_open_is_fresh_and_record_only() {
            let (_dir, mut store) = temp_store("session");
            seed(&mut store);
            store.grant("company", "steward", "run", "root").unwrap();
            let sr = store
                .open_session("bet-1", "arc-1", "", SessionKind::Arc, 2000)
                .expect("open bet session");
            assert_eq!(sr.session.room_id, "bet-1");
            assert!(sr.session.run_id.starts_with("run-arc-1-"));
            let run = store.resolve_run(&sr.session.run_id).unwrap();
            assert_eq!(run.status, RunStatus::Running);
            assert_eq!(sr.record.room.runs.len(), 1);
            let f = store
                .commit_finding(&sr.session, "the claim survived", 2001)
                .unwrap();
            assert_eq!(f.run_id, sr.session.run_id);
            let room = store.load_room("bet-1").unwrap();
            assert_eq!(room.findings.len(), 1);
            store
                .finish_run(&sr.session.run_id, true, "shipped", 0, 2002)
                .unwrap();
            assert_eq!(
                store.resolve_run(&sr.session.run_id).unwrap().status,
                RunStatus::Succeeded
            );
        }

        #[test]
        fn session_denied_outside_company_and_bet() {
            let (_dir, mut store) = temp_store("sessiondeny");
            seed(&mut store);
            let err = store
                .open_session("pod-a", "arc-1", "", SessionKind::Arc, 2000)
                .unwrap_err();
            assert!(matches!(err, RoomError::SessionOpen(_)));
        }

        #[test]
        fn room_record_survives_roundtrip() {
            let (_dir, mut store) = temp_store("roundtrip");
            seed(&mut store);
            let sr = store
                .open_session("bet-1", "arc-1", "", SessionKind::Arc, 3000)
                .unwrap();
            store
                .commit_finding(&sr.session, "finding one", 3001)
                .unwrap();
            store
                .record_decision("bet-1", "scope", "bounded to one artifact", 3002)
                .unwrap();
            let loaded = store.load_room("bet-1").unwrap();
            assert_eq!(loaded.findings.len(), 1);
            assert_eq!(loaded.decisions.len(), 1);
            assert_eq!(loaded.runs.len(), 1);
            assert_eq!(loaded.kind, RoomKind::Bet);
            assert_eq!(loaded.parent_id, "company");
        }

        #[test]
        fn commit_refuses_unknown_run() {
            let (_dir, mut store) = temp_store("nocommit");
            seed(&mut store);
            let session = Session {
                room_id: "bet-1".into(),
                run_id: "run-ghost-1".into(),
                kind: SessionKind::Arc,
                opened_at: 0,
            };
            let err = store.commit_finding(&session, "x", 1).unwrap_err();
            assert!(matches!(err, RoomError::MissingRun(_)));
        }

        #[test]
        fn promotion_requires_all_four_gates() {
            let (_dir, mut store) = temp_store("promo");
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_room(
                    "bet-2".into(),
                    "Bet Two".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
            let parent = store
                .create_run("company", "arc-root", "root claim", "", 10)
                .unwrap();
            store
                .finish_run(&parent.id, true, "root shipped", 0, 11)
                .unwrap();
            store
                .create_room(
                    "bet-3".into(),
                    "Bet Three".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
            let run = store
                .create_run("bet-3", "arc-child", "child claim", &parent.id, 20)
                .unwrap();
            store
                .finish_run(&run.id, true, "child shipped", 0, 21)
                .unwrap();
            let session = Session {
                room_id: "bet-3".into(),
                run_id: run.id.clone(),
                kind: SessionKind::Arc,
                opened_at: 20,
            };
            let finding = store
                .commit_finding(&session, "the claim survived", 22)
                .unwrap();

            let v = store.promotion_gates(&finding, "company").unwrap();
            assert_eq!(v.failed.len(), 1, "only the level grant is missing");
            assert!(v.failed.contains(&PromotionGate::LevelGrantsMove));

            store
                .grant("company", "bet-3", "promote", "steward")
                .unwrap();
            let v = store.promotion_gates(&finding, "company").unwrap();
            assert!(v.pass, "all four gates now pass");

            let promoted = store.promote_finding(&finding.id, "company", 23).unwrap();
            assert_eq!(promoted.run_id, run.id);
            let company = store.load_room("company").unwrap();
            assert_eq!(
                company.findings.get(&finding.id).map(|f| f.run_id.as_str()),
                Some(run.id.as_str())
            );
            assert_eq!(company.decisions.len(), 1);
        }

        #[test]
        fn promotion_refuses_ghost_run_and_unsucceeded_claim() {
            let (_dir, mut store) = temp_store("promodeny");
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_room(
                    "bet-4".into(),
                    "Bet Four".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
            store
                .grant("company", "bet-4", "promote", "steward")
                .unwrap();
            let ghost = Finding {
                id: "finding-ghost-1".into(),
                run_id: "run-ghost-1".into(),
                text: "x".into(),
                at: 0,
            };
            let v = store.promotion_gates(&ghost, "company").unwrap();
            assert!(!v.pass);
            assert!(v.failed.contains(&PromotionGate::RunResolves));

            let run = store
                .create_run("bet-4", "arc-x", "claim x", "", 30)
                .unwrap();
            let session = Session {
                room_id: "bet-4".into(),
                run_id: run.id.clone(),
                kind: SessionKind::Arc,
                opened_at: 30,
            };
            let finding = store
                .commit_finding(&session, "unfinished claim", 31)
                .unwrap();
            let v = store.promotion_gates(&finding, "company").unwrap();
            assert!(!v.pass);
            assert!(v.failed.contains(&PromotionGate::ClaimSurvivedRefuter));
            assert!(v.failed.contains(&PromotionGate::LineageNamesSource));
            assert!(matches!(
                store
                    .promote_finding(&finding.id, "company", 32)
                    .unwrap_err(),
                RoomError::PromotionDenied(_)
            ));
        }

        #[test]
        fn session_kind_roundtrips_through_open() {
            let (_dir, mut store) = temp_store("kind");
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_room(
                    "bet-5".into(),
                    "Bet Five".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
            let sr = store
                .open_session("bet-5", "arc-1", "", SessionKind::Refuter, 40)
                .unwrap();
            assert_eq!(sr.session.kind, SessionKind::Refuter);
            assert_eq!(
                SessionKind::parse(sr.session.kind.as_str()),
                SessionKind::Refuter
            );
            assert_eq!(SessionKind::parse("operator"), SessionKind::Operator);
            assert_eq!(SessionKind::parse("agent"), SessionKind::Agent);
            assert_eq!(SessionKind::parse("arc"), SessionKind::Arc);
            assert_eq!(SessionKind::parse("nonsense"), SessionKind::Arc);
        }

        // ── wings, drawers, and scoped retrieval ──────────────────────────

        /// company
        /// ├── wing-ada          (a person)
        /// │   ├── room-rust     (a topic)
        /// │   └── room-infra
        /// └── wing-proj         (a project)
        ///     └── room-billing
        fn seed_wings(store: &mut RoomStore) {
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_wing("wing-ada".into(), "Ada".into(), "company".into())
                .unwrap();
            store
                .create_wing("wing-proj".into(), "Proj".into(), "company".into())
                .unwrap();
            store
                .create_room(
                    "room-rust".into(),
                    "Rust".into(),
                    RoomKind::Pod,
                    "wing-ada".into(),
                )
                .unwrap();
            store
                .create_room(
                    "room-infra".into(),
                    "Infra".into(),
                    RoomKind::Pod,
                    "wing-ada".into(),
                )
                .unwrap();
            store
                .create_room(
                    "room-billing".into(),
                    "Billing".into(),
                    RoomKind::Pod,
                    "wing-proj".into(),
                )
                .unwrap();
        }

        fn ids(search: &ScopedSearch) -> Vec<String> {
            search.hits.iter().map(|h| h.drawer.title.clone()).collect()
        }

        #[test]
        fn scoped_search_returns_only_in_scope_drawers() {
            let (_dir, mut store) = temp_store("scope");
            seed_wings(&mut store);
            store
                .put_drawer(
                    "room-rust",
                    "ada-rust",
                    "the borrow checker refused the alias",
                    "",
                    100,
                )
                .unwrap();
            store
                .put_drawer(
                    "room-infra",
                    "ada-infra",
                    "the borrow of a node in the cluster",
                    "",
                    110,
                )
                .unwrap();
            store
                .put_drawer(
                    "room-billing",
                    "proj-billing",
                    "the borrow was billed twice",
                    "",
                    120,
                )
                .unwrap();

            let q = |scope: &str| DrawerQuery {
                scope: scope.to_string(),
                terms: vec!["borrow".into()],
                keyword_weight: 1,
                ..Default::default()
            };

            let mut in_wing = ids(&store.scoped_search(&q("wing-ada")).unwrap());
            in_wing.sort();
            assert_eq!(
                in_wing,
                vec!["ada-infra", "ada-rust"],
                "the wing scope stops at the wing; the other wing's drawer is out of scope"
            );

            let in_room = ids(&store.scoped_search(&q("room-rust")).unwrap());
            assert_eq!(in_room, vec!["ada-rust"], "a room scope is one room");

            let mut whole = ids(&store.scoped_search(&q("company")).unwrap());
            whole.sort();
            assert_eq!(whole.len(), 3, "the company scope sees every wing");

            assert!(matches!(
                store.scoped_search(&q("wing-ghost")).unwrap_err(),
                RoomError::NotFound(_)
            ));
        }

        #[test]
        fn monotone_rule_holds_across_wing_room_and_drawer() {
            let (_dir, mut store) = temp_store("monotone3");
            seed_wings(&mut store);

            // The same rule, one level deeper: nothing flows down uninvited.
            store.grant("company", "ada", "read", "steward").unwrap();
            assert!(store.check("company", "ada", "read").unwrap());
            assert!(!store.check("wing-ada", "ada", "read").unwrap());
            store.grant("wing-ada", "ada", "read", "steward").unwrap();
            assert!(store.check("wing-ada", "ada", "read").unwrap());
            assert!(!store.check("room-rust", "ada", "read").unwrap());
            store.grant("room-rust", "ada", "read", "steward").unwrap();
            assert!(store.check("room-rust", "ada", "read").unwrap());

            // A wing bounds its rooms exactly as a room bounds its children:
            // wing-proj never held `read`, so no room under it may take it.
            let err = store
                .grant("room-billing", "ada", "read", "steward")
                .unwrap_err();
            match err {
                RoomError::MonotoneDenied {
                    room_id,
                    capability,
                    ..
                } => {
                    assert_eq!(room_id, "room-billing");
                    assert_eq!(capability, "read");
                }
                other => panic!("expected monotone deny, got {other:?}"),
            }

            // The drawer inherits the room's envelope — a subject-gated search
            // returns only what the chain admits.
            store
                .put_drawer("room-rust", "granted", "the alias survived", "", 100)
                .unwrap();
            store
                .put_drawer("room-infra", "ungranted", "the alias survived", "", 101)
                .unwrap();
            let q = DrawerQuery {
                scope: "company".into(),
                terms: vec!["alias".into()],
                keyword_weight: 1,
                subject: "ada".into(),
                capability: "read".into(),
                ..Default::default()
            };
            let hit = store.scoped_search(&q).unwrap();
            assert_eq!(ids(&hit), vec!["granted"], "room-infra has no local grant");
            assert!(hit.pruned.contains(&"room-infra".to_string()));

            // Withdraw the wing's grant and the room below it goes dark too —
            // the child cannot widen the parent.
            store.revoke("wing-ada", "ada", "read", "steward").unwrap();
            assert!(!store.check("room-rust", "ada", "read").unwrap());
            let dark = store.scoped_search(&q).unwrap();
            assert!(dark.hits.is_empty(), "the whole wing is denied at the wing");
            assert!(dark.pruned.contains(&"wing-ada".to_string()));
            assert_eq!(
                dark.manifests_read, 1,
                "only the company's own manifest opened; the denied wing subtree stayed shut"
            );
        }

        #[test]
        fn pruned_subtree_is_never_read() {
            let (_dir, mut store) = temp_store("prune");
            seed_wings(&mut store);
            let old = store
                .put_drawer(
                    "room-billing",
                    "old",
                    "the invoice reconciled cleanly",
                    "",
                    100,
                )
                .unwrap();
            store
                .put_drawer("room-rust", "recent", "the invoice parser landed", "", 5000)
                .unwrap();

            // Delete the pruned subtree's verbatim bytes. If the search still
            // answers, it demonstrably never opened them.
            let body_path = store.data_dir().join("drawers").join(&old.id);
            fs::remove_file(&body_path).unwrap();

            let q = DrawerQuery {
                scope: "company".into(),
                terms: vec!["invoice".into()],
                since: 4000,
                keyword_weight: 1,
                ..Default::default()
            };
            let found = store.scoped_search(&q).unwrap();
            assert_eq!(ids(&found), vec!["recent"]);
            assert!(
                found.pruned.contains(&"wing-proj".to_string()),
                "max_at 100 < since 4000 rejects the wing from its recorded endpoint alone"
            );
            assert!(
                !found.pruned.contains(&"room-billing".to_string()),
                "the room was never even visited — its parent was rejected whole"
            );
            assert_eq!(
                found.bodies_read, 1,
                "one body opened: the one that could match"
            );
            assert!(
                found.pruned.contains(&"room-infra".to_string()),
                "an empty room is an inverted interval: rejected without being opened"
            );
            assert_eq!(
                found.manifests_read, 3,
                "company, wing-ada, room-rust — never wing-proj, room-billing, or empty room-infra"
            );

            // The keyword gate prunes the same way, and from the mask alone.
            let q = DrawerQuery {
                scope: "company".into(),
                terms: vec!["kubernetes".into()],
                keyword_weight: 1,
                ..Default::default()
            };
            let none = store.scoped_search(&q).unwrap();
            assert!(none.hits.is_empty());
            assert_eq!(
                none.pruned,
                vec!["company".to_string()],
                "no term bit anywhere under the root: the whole store is one AND-is-zero away"
            );
            assert_eq!(none.manifests_read, 0);
            assert_eq!(none.bodies_read, 0);

            // A drawer the manifest rules out never has its body opened either.
            let q = DrawerQuery {
                scope: "wing-ada".into(),
                terms: vec!["invoice".into()],
                until: 1000,
                keyword_weight: 1,
                ..Default::default()
            };
            let out_of_window = store.scoped_search(&q).unwrap();
            assert!(out_of_window.hits.is_empty());
            assert_eq!(out_of_window.bodies_read, 0);
        }

        #[test]
        fn drawer_is_verbatim_and_content_addressed() {
            let (_dir, mut store) = temp_store("verbatim");
            seed_wings(&mut store);
            let body = "line one\twith a tab\nline two \\ backslash\nΔ unicode Δ\n";
            let a = store
                .put_drawer("room-rust", "as filed", body, "run-1", 100)
                .unwrap();
            let b = store
                .put_drawer("room-billing", "same bytes, other wing", body, "run-2", 200)
                .unwrap();
            assert_eq!(a.id, b.id, "the id is the content address");
            assert_eq!(a.id, content_address(body.as_bytes()));
            assert_eq!(
                fs::read_dir(store.data_dir().join("drawers"))
                    .unwrap()
                    .count(),
                1,
                "the same body twice is one immutable object"
            );
            assert_eq!(
                store.drawer_body(&a.id).unwrap(),
                body,
                "byte-for-byte, never summarized"
            );
            assert_eq!(a.len, body.len() as u64);

            // The manifest round-trips through the TSV without touching the body.
            let loaded = store.load_room("room-rust").unwrap();
            assert_eq!(loaded.drawers.get(&a.id), Some(&a));

            // Drawers file in rooms, not wings.
            assert!(matches!(
                store.put_drawer("wing-ada", "t", "x", "", 1).unwrap_err(),
                RoomError::DrawerDenied(_)
            ));
        }

        #[test]
        fn drawer_stats_merge_is_order_free() {
            let a = DrawerStats::of(10, 0b0001);
            let b = DrawerStats::of(30, 0b0010);
            let c = DrawerStats::of(20, 0b0100);
            assert_eq!(a.merge(b).merge(c), c.merge(a).merge(b), "commutative");
            assert_eq!(a.merge(b.merge(c)), a.merge(b).merge(c), "associative");
            assert_eq!(a.merge(a), a, "idempotent — replaying a fold is free");
            // First value seeds: no identity is needed to start.
            assert_eq!(DrawerStats::default().merge(a), a);
            assert!(DrawerStats::default().is_empty());
            let all = a.merge(b).merge(c);
            assert_eq!((all.min_at, all.max_at, all.mask), (10, 30, 0b0111));
        }

        #[test]
        fn folded_stats_equal_a_full_rescan() {
            let (_dir, mut store) = temp_store("streaming");
            seed_wings(&mut store);
            store
                .put_drawer("room-rust", "one", "alpha beta", "", 100)
                .unwrap();
            store
                .put_drawer("room-infra", "two", "gamma delta", "", 300)
                .unwrap();
            store
                .put_drawer("room-billing", "three", "epsilon", "", 200)
                .unwrap();
            for room in ["company", "wing-ada", "wing-proj", "room-rust"] {
                assert_eq!(
                    store.load_head(room).unwrap().stats,
                    store.rescan_stats(room).unwrap(),
                    "{room}: the O(depth) fold agrees with the full re-scan"
                );
            }
            let company = store.load_head("company").unwrap().stats;
            assert_eq!((company.min_at, company.max_at), (100, 300));

            // Certify the rest once, fold the new item at O(Δ).
            store
                .put_drawer("room-rust", "four", "zeta", "", 900)
                .unwrap();
            assert_eq!(
                store.load_head("company").unwrap().stats,
                store.rescan_stats("company").unwrap()
            );
            assert_eq!(store.load_head("company").unwrap().stats.max_at, 900);
        }

        #[test]
        fn ranking_is_a_parameter_not_a_code_path() {
            let (_dir, mut store) = temp_store("rank");
            seed_wings(&mut store);
            store
                .put_drawer("room-rust", "dense", "cache cache cache cache", "", 100)
                .unwrap();
            store
                .put_drawer("room-infra", "fresh", "cache", "", 1000)
                .unwrap();

            let base = DrawerQuery {
                scope: "wing-ada".into(),
                terms: vec!["cache".into()],
                now: 1000,
                keyword_weight: 10,
                ..Default::default()
            };
            assert_eq!(
                ids(&store.scoped_search(&base).unwrap()),
                vec!["dense", "fresh"],
                "keyword boost alone ranks the denser drawer first"
            );

            // Same code path, different data: turn the temporal boost on.
            let temporal = DrawerQuery {
                half_life: 300,
                recency_weight: 1000,
                ..base.clone()
            };
            assert_eq!(
                ids(&store.scoped_search(&temporal).unwrap()),
                vec!["fresh", "dense"],
                "temporal proximity outweighs it once the weight says so"
            );

            let capped = DrawerQuery {
                limit: 1,
                ..temporal.clone()
            };
            assert_eq!(ids(&store.scoped_search(&capped).unwrap()), vec!["fresh"]);

            // No terms at all: the window selects, recency ranks.
            let windowed = DrawerQuery {
                terms: Vec::new(),
                since: 500,
                ..temporal
            };
            assert_eq!(ids(&store.scoped_search(&windowed).unwrap()), vec!["fresh"]);
        }

        #[test]
        fn keyword_mask_never_hides_a_present_term() {
            // The gate is one-sided: a set term bit is always present in the
            // body's mask, so `mask & query == 0` proves absence.
            let body = "the borrow checker refused the alias";
            let mask = text_mask(body);
            for term in ["borrow", "checker", "ALIAS", "The"] {
                let qm = query_mask(&[term.to_string()]);
                assert_ne!(
                    mask & qm,
                    0,
                    "{term} is in the body; the gate must not prune"
                );
            }
            let q = DrawerQuery {
                terms: vec!["borrow".into()],
                ..Default::default()
            };
            let qm = query_mask(&q.terms);
            assert!(!can_prune(DrawerStats::of(1, mask), &q, qm));
            assert!(can_prune(DrawerStats::default(), &q, qm), "empty prunes");
            assert!(
                can_prune(DrawerStats::of(1, 0), &q, qm),
                "no bits, no match"
            );
        }
    }

}

pub mod ops {
    //! The record write paths, the train, the seed, and the ship gate —
    //! SPEC.md sections 2.4, 3, 7.2, and 8.1. Methods on `RoomStore`, kept in
    //! their own module so the room model file stays the model file.
    //!
    //! The train is the kairos and arete instrument. Runs board a train; the
    //! train arrives on its date; the Ship gate closes when the run's train
    //! has arrived and the claim survived the refuter.
    //!
    //! Down is a seed. The room record comes down; the working context does
    //! not. The source must be an ancestor of the target.

    use std::fs;

    use crate::room::core::{Cron, InstalledTool, KeyEntry, RoomError, RoomStore, Run, Train, TrainStatus};

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::room::core::{RoomKind, Session, SessionKind};
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDir(std::path::PathBuf);

        impl TempDir {
            fn new(tag: &str) -> Self {
                let unique = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let dir = std::env::temp_dir().join(format!("roomopstest-{tag}-{unique}"));
                std::fs::create_dir_all(&dir).expect("create temp dir");
                TempDir(dir)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn seed(mut store: &mut RoomStore) {
            store
                .create_room(
                    "company".into(),
                    "The Company".into(),
                    RoomKind::Company,
                    String::new(),
                )
                .unwrap();
            store
                .create_room(
                    "pod-a".into(),
                    "Pod A".into(),
                    RoomKind::Pod,
                    "company".into(),
                )
                .unwrap();
            store
                .create_room(
                    "bet-1".into(),
                    "Bet One".into(),
                    RoomKind::Bet,
                    "company".into(),
                )
                .unwrap();
        }

        #[test]
        fn train_boards_runs_and_ships() {
            let dir = TempDir::new("train");
            let mut store = RoomStore::open(dir.0.clone());
            seed(&mut store);
            let run = store
                .create_run("bet-1", "arc-1", "claim", "", 100)
                .unwrap();
            store.finish_run(&run.id, true, "done", 0, 101).unwrap();
            let train = store.train_add("bet-1", 200).unwrap();
            assert_eq!(train.status, TrainStatus::Scheduled);
            let boarded = store.train_board(&run.id, &train.id).unwrap();
            assert_eq!(boarded.train_id, train.id);
            assert!(
                !store.ship_gate(&run.id).unwrap(),
                "scheduled train does not ship"
            );

            let err = store.train_board("run-ghost-1", &train.id).unwrap_err();
            assert!(matches!(err, RoomError::MissingRun(_)));
            let err = store.train_board(&run.id, "train-999").unwrap_err();
            assert!(matches!(err, RoomError::NotFound(_)));

            let arrived = store.train_ship(&train.id, 201).unwrap();
            assert_eq!(arrived.status, TrainStatus::Arrived);
            assert!(
                store.ship_gate(&run.id).unwrap(),
                "arrived train ships the run"
            );

            let loaded = store.load_room("bet-1").unwrap();
            assert_eq!(loaded.trains.len(), 1);
            assert_eq!(
                loaded.trains.get(&train.id).map(|t| t.status),
                Some(TrainStatus::Arrived)
            );
        }

        #[test]
        fn ship_gate_requires_succeeded_run() {
            let dir = TempDir::new("shipdeny");
            let mut store = RoomStore::open(dir.0.clone());
            seed(&mut store);
            let run = store
                .create_run("bet-1", "arc-2", "claim", "", 300)
                .unwrap();
            let train = store.train_add("bet-1", 400).unwrap();
            store.train_board(&run.id, &train.id).unwrap();
            store.train_ship(&train.id, 401).unwrap();
            assert!(
                !store.ship_gate(&run.id).unwrap(),
                "a run the refuter never passed does not ship"
            );
        }

        #[test]
        fn seed_copies_the_record_down_only() {
            let dir = TempDir::new("seed");
            let mut store = RoomStore::open(dir.0.clone());
            seed(&mut store);
            store
                .grant("company", "bet-1", "promote", "steward")
                .unwrap();
            let parent = store
                .create_run("company", "arc-root", "root claim", "", 10)
                .unwrap();
            store
                .finish_run(&parent.id, true, "root shipped", 0, 11)
                .unwrap();
            let run = store
                .create_run("bet-1", "arc-child", "child claim", &parent.id, 20)
                .unwrap();
            store
                .finish_run(&run.id, true, "child shipped", 0, 21)
                .unwrap();
            let session = Session {
                room_id: "bet-1".into(),
                run_id: run.id.clone(),
                kind: SessionKind::Arc,
                opened_at: 20,
            };
            let finding = store
                .commit_finding(&session, "the claim survived", 22)
                .unwrap();
            store.promote_finding(&finding.id, "company", 23).unwrap();

            let count = store.seed_room("company", "pod-a", 24).unwrap();
            assert!(count >= 1, "the record comes down");

            let pod = store.load_room("pod-a").unwrap();
            assert_eq!(
                pod.findings.get(&finding.id).map(|f| f.run_id.as_str()),
                Some(run.id.as_str()),
                "the seeded finding keeps its run_id"
            );
            assert_eq!(
                pod.runs.get(&parent.id).map(|r| r.arc.as_str()),
                Some("arc-root"),
                "run summaries come down"
            );

            let err = store.seed_room("pod-a", "company", 25).unwrap_err();
            assert!(matches!(err, RoomError::SeedDenied(_)), "up is not a seed");
            let err = store.seed_room("company", "company", 26).unwrap_err();
            assert!(matches!(err, RoomError::SeedDenied(_)));
        }

        #[test]
        fn record_write_paths_roundtrip() {
            let dir = TempDir::new("record");
            let mut store = RoomStore::open(dir.0.clone());
            seed(&mut store);
            store.keychain_set("bet-1", "dialkey", "secret").unwrap();
            let cron = store.cron_add("bet-1", "0 6 * * *", "train_ship").unwrap();
            store.tool_install("bet-1", "librarian", "1.0").unwrap();
            let loaded = store.load_room("bet-1").unwrap();
            assert_eq!(loaded.keychain.len(), 1);
            assert_eq!(
                loaded
                    .keychain
                    .get(&"dialkey".to_string())
                    .map(|k| k.value.as_str()),
                Some("secret")
            );
            assert_eq!(loaded.crons.len(), 1);
            assert_eq!(
                loaded.crons.get(&cron.id).map(|c| c.command.as_str()),
                Some("train_ship")
            );
            assert_eq!(loaded.tools.len(), 1);
            assert_eq!(
                loaded
                    .tools
                    .get(&"librarian".to_string())
                    .map(|t| t.version.as_str()),
                Some("1.0")
            );
        }
    }

    impl RoomStore {
        // ── the record write paths (section 8.1) ──

        pub fn keychain_set(
            &mut self,
            room_id: &str,
            name: &str,
            value: &str,
        ) -> Result<KeyEntry, RoomError> {
            let mut room = self.load_room(room_id)?;
            let entry = KeyEntry {
                name: name.to_string(),
                value: value.to_string(),
            };
            room.keychain.put(name.to_string(), entry.clone());
            self.save_room(&room)?;
            Ok(entry)
        }

        pub fn cron_add(
            &mut self,
            room_id: &str,
            schedule: &str,
            command: &str,
        ) -> Result<Cron, RoomError> {
            let mut room = self.load_room(room_id)?;
            let id = format!("cron-{}-{}", schedule, room.crons.len());
            let cron = Cron {
                id: id.clone(),
                schedule: schedule.to_string(),
                command: command.to_string(),
            };
            room.crons.put(id, cron.clone());
            self.save_room(&room)?;
            Ok(cron)
        }

        pub fn tool_install(
            &mut self,
            room_id: &str,
            id: &str,
            version: &str,
        ) -> Result<InstalledTool, RoomError> {
            let mut room = self.load_room(room_id)?;
            let tool = InstalledTool {
                id: id.to_string(),
                version: version.to_string(),
            };
            room.tools.put(id.to_string(), tool.clone());
            self.save_room(&room)?;
            Ok(tool)
        }

        // ── the train (sections 2.4, 3) ──

        pub fn train_add(&mut self, room_id: &str, date: u64) -> Result<Train, RoomError> {
            let mut room = self.load_room(room_id)?;
            let id = format!("train-{date}");
            let train = Train {
                id: id.clone(),
                date,
                status: TrainStatus::Scheduled,
                finished_at: 0,
            };
            room.trains.put(id, train.clone());
            self.save_room(&room)?;
            Ok(train)
        }

        /// Board a run on a train. The run rides the train to ship.
        pub fn train_board(&mut self, run_id: &str, train_id: &str) -> Result<Run, RoomError> {
            let run = self.resolve_run(run_id)?;
            let mut room = self.load_room(&run.room_id)?;
            if room.trains.get(&train_id.to_string()).is_none() {
                return Err(RoomError::NotFound(format!("train {train_id}")));
            }
            let mut run = room
                .runs
                .get(&run.id)
                .cloned()
                .ok_or_else(|| RoomError::MissingRun(run_id.to_string()))?;
            run.train_id = train_id.to_string();
            room.runs.put(run.id.clone(), run.clone());
            self.save_room(&room)?;
            Ok(run)
        }

        /// The train arrives. The Ship gate may then close for its runs.
        pub fn train_ship(&mut self, train_id: &str, at: u64) -> Result<Train, RoomError> {
            let (room_id, train) = self.resolve_train(train_id)?;
            let mut room = self.load_room(&room_id)?;
            let mut train = room
                .trains
                .get(&train_id.to_string())
                .cloned()
                .ok_or_else(|| RoomError::NotFound(train_id.to_string()))?;
            train.status = TrainStatus::Arrived;
            train.finished_at = at;
            room.trains.put(train_id.to_string(), train.clone());
            self.save_room(&room)?;
            Ok(train)
        }

        fn resolve_train(&self, train_id: &str) -> Result<(String, Train), RoomError> {
            let rooms_dir = self.data_dir().join("rooms");
            let entries =
                fs::read_dir(&rooms_dir).map_err(|_| RoomError::NotFound(train_id.to_string()))?;
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let id = entry.file_name().to_string_lossy().to_string();
                let room = match self.load_room(&id) {
                    Ok(room) => room,
                    Err(_) => continue,
                };
                if let Some(train) = room.trains.get(&train_id.to_string()) {
                    return Ok((id, train.clone()));
                }
            }
            Err(RoomError::NotFound(train_id.to_string()))
        }

        /// The Ship gate — section 2.4. The train date arrives: the run's
        /// train has arrived and the claim survived the refuter.
        pub fn ship_gate(&self, run_id: &str) -> Result<bool, RoomError> {
            let run = self.resolve_run(run_id)?;
            if run.status != crate::room::core::RunStatus::Succeeded {
                return Ok(false);
            }
            if run.train_id.is_empty() {
                return Ok(false);
            }
            let (_, train) = self.resolve_train(&run.train_id)?;
            Ok(train.status == TrainStatus::Arrived)
        }

        // ── section 7.2: the seed (down) ──

        /// Down is a seed. The room record comes down; the working context
        /// does not. Copy the record of the source room into a lower room:
        /// findings, decisions, and run summaries, each keeping its run_id.
        /// The source must be an ancestor of the target.
        pub fn seed_room(
            &mut self,
            from_room_id: &str,
            to_room_id: &str,
            at: u64,
        ) -> Result<usize, RoomError> {
            if from_room_id == to_room_id {
                return Err(RoomError::SeedDenied(
                    "the seed target is the source itself".to_string(),
                ));
            }
            if !self.is_ancestor(from_room_id, to_room_id)? {
                return Err(RoomError::SeedDenied(format!(
                    "{from_room_id} is not an ancestor of {to_room_id}"
                )));
            }
            let source = self.load_room(from_room_id)?;
            let mut target = self.load_room(to_room_id)?;
            let mut count = 0;
            for (_, finding) in source.findings.iter() {
                if target.findings.get(&finding.id.to_string()).is_none() {
                    target.findings.put(finding.id.clone(), finding.clone());
                    count += 1;
                }
            }
            for (_, decision) in source.decisions.iter() {
                if target.decisions.get(&decision.id.to_string()).is_none() {
                    target.decisions.put(decision.id.clone(), decision.clone());
                    count += 1;
                }
            }
            for (_, run) in source.runs.iter() {
                if target.runs.get(&run.id.to_string()).is_none() {
                    target.runs.put(run.id.clone(), run.clone());
                    count += 1;
                }
            }
            self.save_room(&target)?;
            self.record_decision(
                to_room_id,
                "seed",
                &format!("record seeded from {from_room_id}"),
                at,
            )?;
            Ok(count)
        }

        /// True when `ancestor` is `room` or an ancestor of `room` in the
        /// org tree.
        pub fn is_ancestor(&self, ancestor: &str, room: &str) -> Result<bool, RoomError> {
            let mut current = room.to_string();
            loop {
                if current == ancestor {
                    return Ok(true);
                }
                let r = self.load_room(&current)?;
                if r.parent_id.is_empty() {
                    return Ok(false);
                }
                current = r.parent_id;
            }
        }
    }
}
