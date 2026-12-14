//! `memoryfold::landscape_tree` — the **repo-level PageIndex tree**.
//!
//! `landscape` is a flat BM25 index over 30-line windows: it answers "which file
//! mentions this?" and nothing else. That is why it scored 2/10 — it had no notion of
//! *place*. A query about a capability matched whatever window happened to share
//! vocabulary, and a duplicate checkout of the right repo outranked the real one.
//!
//! This module is the structural arm of the PageIndex algorithm that
//! [`crate::memory::doctree`] already implements for a single document, lifted one level:
//!
//! ```text
//! corpus
//!  └── repo                       summary = first sentence of its README + crate descriptions
//!      ├── crate                  summary = Cargo `description` + `keywords`
//!      │   └── doc section        summary = first sentence of the section + crate description
//!      └── doc section            (repo-level docs: README.md, AGENTS.md, CLAUDE.md)
//! ```
//!
//! Every node carries a **file:line reference** and a summary. The walk is
//! [`DocTree::search_trace`] — the same beam walk, the same `tree_optimize` cost laws,
//! the same BM25 index. There is no second retrieval engine here: this module *builds a
//! tree* and then asks `doctree` to walk it.
//!
//! ## Summaries are deterministic, and that is the point
//!
//! PageIndex's reference implementation calls an LLM to write each node's summary. We do
//! not: a summary is the **first sentence of the section**, concatenated with the owning
//! crate's `Cargo.toml` description. That is a pure function of bytes on disk, so the tree
//! is byte-reproducible, cacheable, and free. The memory notes on this substrate record
//! that an LLM-free walk over our own structure was already adequate; this module is that
//! claim, made mechanical. An LLM summariser can be layered on later by overriding
//! [`TreeConfig::summarise`] — the tree shape does not change.
//!
//! ## What is excluded, and why it is not just a denylist
//!
//! `~/projects` contains git worktrees of repos that also live there. A worktree copy of
//! `telos` is byte-identical to the main checkout, so a lexical index cannot prefer one —
//! it ranks them by insertion order and the copy wins. Exclusion is therefore structural:
//!
//! - path fragments (`-worktrees`, `/worktrees`, `.claude/worktrees`) — the by-shape rule,
//! - `git worktree list` in each repo — the by-fact rule, the main checkout excepted,
//! - untracked scratch by name (`.agent-work`, `scratch`, `.scratch*`, `_archive`,
//!   `attic`) — never homes.
//!
//! Every rule is asserted by a negative-control test that plants a decoy and fails if the
//! decoy is reachable.

use crate::memory::doctree::{DocNode, DocTree, PageRange, WalkParams};
use std::path::{Path, PathBuf};

// ── exclusion rules ────────────────────────────────────────────────────────────────────────────

/// Path fragments that mark a duplicate or derived checkout. Matched against the path
/// **components** below the corpus root, so a repo legitimately named `workfold` or
/// `framefold` is untouched while `telos-worktrees/telos` is not.
pub const WORKTREE_FRAGMENTS: &[&str] = &["-worktrees", "worktrees", ".claude/worktrees"];

/// Directory names that are untracked scratch on this corpus, never a home.
pub const SCRATCH_DIRS: &[&str] = &["scratch", "attic", "output", "cache"];

/// Directory-name prefixes that are untracked scratch. `.agent-work`, `.scratch*`.
pub const SCRATCH_PREFIXES: &[&str] = &[".scratch", ".agent-work"];

/// Never indexed. Build output, vendored deps, VCS and data trees.
pub const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".fastembed_cache",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
    "dist",
    "build",
    ".cache",
    "vendor",
    ".git",
];

/// Descriptive docs indexed per crate / repo. Any `.md` file under a `docs/` tree is
/// indexed as well; this list is the set indexed at (or near) a crate root.
pub const DOC_NAMES: &[&str] = &["readme.md", "agents.md", "claude.md", "index.md", "readme"];

/// Directories worth descending into below a repo root.
pub const DESCEND_NAMES: &[&str] = &["docs", "doc", "crates", "members", "packages"];

/// The prose memory corpus, which is commentary about capabilities rather than a home.
pub const MEMORY_REPO: &str = "memory";

/// The synthetic root's `repo` name. Not a repo on disk; it exists so the root node has a
/// name in [`NodeRef`] and `repos()` never reports an empty string.
pub const CORPUS_REPO: &str = "corpus";

// ── config ──────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct TreeConfig {
    /// Root of the repo corpus.
    pub root: PathBuf,
    /// Markdown notes folded in as a pseudo-repo, or `None` to skip them.
    pub memory_dir: Option<PathBuf>,
    /// Files larger than this are skipped whole.
    pub max_file_bytes: u64,
    /// Hard depth limit below a repo root.
    pub max_depth: usize,
    /// Sections kept per document, deepest-last. A README with 200 headings is a
    /// navigation index, not a capability description; the first N are the real ones.
    pub max_sections_per_doc: usize,
    /// Hard ceiling on tree nodes. Hit once, reported in [`TreeStats::nodes_capped`].
    pub max_nodes: usize,
    /// Ask `git worktree list` in each repo. On by default; the only reliable way to tell
    /// a main checkout from a linked worktree.
    pub use_git_worktrees: bool,
}

impl Default for TreeConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            memory_dir: Some(PathBuf::from(".landscape/memory")),
            max_file_bytes: 512 * 1024,
            max_depth: 3,
            max_sections_per_doc: 40,
            max_nodes: 60_000,
            use_git_worktrees: true,
        }
    }
}

impl TreeConfig {
    /// Walk parameters for the PageIndex descent.
    ///
    /// `beam` and `max_hits` are the structural knobs; `trigger_pages` counts **lines**,
    /// not pages, because a repo tree's span unit is a section's line range. Five lines is
    /// a section too short to be worth collapsing.
    #[must_use]
    pub fn walk(&self, beam: usize, max_hits: usize) -> WalkParams {
        WalkParams {
            beam: beam.max(1),
            max_hits,
            ..WalkParams::default()
        }
    }
}

// ── the repo-level lexical arm ─────────────────────────────────────────────────────────────────
//
// The PageIndex walk ranks *sections* by BM25 over summaries, and on a corpus where a
// dozen repos each own tens of thousands of lines of prose the biggest repo wins every
// query — the walk is answering "which document mentions this", which is the failure mode
// `landscape` already had. A capability question wants the opposite: *which repo's own
// name, crate names and manifest descriptions say this is what they are for*.
//
// So the tree carries a second, much smaller index — one **card** per crate plus one per
// repo — and the query fuses the two arms. Nothing here reads the filesystem: the cards
// are derived from the tree's own node titles and summaries, so the cache format is
// untouched and a warm start produces byte-identical cards.
//
// Three properties the walk does not have:
//
// 1. **Word boundaries.** Tokens are alphanumeric runs, so `claim` matches `completion
//    claim` and never `reclaim`. BM25 over a document window has no boundary to preserve.
// 2. **Field weighting.** A word in a `Cargo.toml` `description` is a statement of purpose
//    the author wrote about itself; the same word somewhere in the body of a large README
//    is a passing mention. A card scores the first higher, by construction.
// 3. **Best crate, not the whole workspace.** A repo's score is the score of its single
//    best crate card, plus a fraction of its second-best. A 40-crate workspace cannot win
//    by surface area: `hosting-runtime` has to have *one* crate whose description is about
//    your query, not forty crates that between them mention every word.
//
// Tokens are stored as FNV-1a hashes, so a card is three small hash sets and the whole arm
// costs a few hundred lookups per query.

/// Weight of an exact, word-boundary match in each field. The order is the claim: the
/// repo's own name beats its crates' names, which beat the descriptions those crates
/// write about themselves, which beat the README's opening sentence.
const W_NAME_EXACT: f32 = 3.0;
const W_CRATE_EXACT: f32 = 2.4;
const W_DESC_EXACT: f32 = 2.0;
const W_LEAD_EXACT: f32 = 0.7;
/// How much of a **prose** card's own score counts.
///
/// A repo card is a card per crate *manifest* plus a card per document *section*, and the
/// two are not the same kind of statement. A manifest `description` is the author writing
/// down what the crate is for. A README section is prose that happens to sit under a crate
/// name, and its summary also carries that crate's description — so a section card
/// repeats its crate's identity claim and then adds whatever the section happened to say.
/// Counting a section at the same weight as a manifest let a long README restate one
/// crate's purpose six times and outrank a repo that *is* the answer, which is the
/// surface-area win this arm exists to prevent. A section still counts — it is real
/// evidence, and for a repo with no manifest prose it may be the only evidence there is —
/// but it is prose.
const W_SECTION_SCALE: f32 = 0.45;
/// A prefix-stem match (see [`stem_key`]) is worth less than an exact one: it is how
/// `verify` reaches `verification` and `signed` reaches `signature`, and it is also how
/// `plane` reaches `plant`, so it never scores full weight.
const STEM_FACTOR: f32 = 0.55;
/// Two adjacent query words landing in the *same* field is evidence that the field is
/// talking about the query and not about two unrelated things.
const W_BIGRAM: f32 = 0.30;
/// How much of a repo's best crate card the second and third best crates are worth. A
/// repo whose `worker`, `evidence` and `verification` crates are each about the query has
/// answered three quarters of it even though no single crate did — but the weights fall
/// fast, so breadth never overtakes focus.
const SECOND_CRATE_FACTOR: [f32; 2] = [0.30, 0.15];
/// Share of the lexical score carried by idf rather than plain coverage. Rarity breaks
/// ties between repos that answer the same number of words; it never carries a match.
const RARITY_SHARE: f32 = 0.25;
/// How many repos the lexical arm may admit that the walk never returned. These are
/// answers the walk pruned; without this the arm could only reorder, never rescue.
pub const LEX_ONLY_REPOS: usize = 6;
/// How much of the fused score is the PageIndex walk, normalised against the best walk hit
/// in the result. The lexical arm leads — a repo whose own manifest describes the query
/// must outrank a bigger repo that merely mentions it — and the walk breaks ties. The
/// lexical score is a 0..1 coverage, so this is on the same scale: the walk can lift a
/// zero-coverage hit into contention but cannot outvote a card that answers the question.
pub const WALK_WEIGHT: f64 = 0.35;

/// Tokens shorter than this are dropped: they are noise and they are all stopwords.
const MIN_TOKEN: usize = 2;

const STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "of", "for", "to", "in", "on", "with", "as", "by", "at", "from",
    "is", "it", "its", "that", "this", "be", "are", "was", "were", "not", "but", "so", "if", "no",
    "do", "does", "did", "has", "have", "had", "own", "one", "two", "per", "via", "than", "then",
    "into", "over", "under", "also", "any", "all", "can", "will", "each", "more", "most", "some",
    "such", "only", "other", "same", "very", "you", "your", "we", "our", "they", "them", "their",
    "there", "here", "when", "where", "what", "which", "who", "how", "why", "up", "out", "off",
    "about", "after", "before", "between", "through", "during", "down", "again", "further", "once",
    "because", "while", "until", "against", "both", "few", "nor", "too", "s", "t",
];

fn is_stopword(t: &str) -> bool {
    STOPWORDS.contains(&t)
}

/// Alphanumeric runs, lowercased, stopword-free. Splitting on everything that is not
/// `[a-z0-9]` is what gives the token stream its word boundaries.
#[must_use]
pub fn lex_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= MIN_TOKEN && !is_stopword(t))
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The stem key for a token: its first [`STEM_LEN`] characters once it is long enough to
/// carry an inflection. Short tokens are their own key, so `claim` and `reclaim` stay
/// distinct however they are cased or hyphenated.
const STEM_LEN: usize = 4;
const STEM_MIN: usize = 6;

fn stem_key(t: &str) -> u32 {
    if t.len() >= STEM_MIN {
        fnv1a(&t[..STEM_LEN])
    } else {
        fnv1a(t)
    }
}

/// One field of a card: exact tokens plus their stem keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FieldSet {
    exact: std::collections::HashSet<u32>,
    stem: std::collections::HashSet<u32>,
    /// The tokens as text. Never read when scoring; kept so the negative controls can
    /// assert what a card does and does not hold.
    text: Vec<String>,
}

impl FieldSet {
    fn absorb(&mut self, text: &str) {
        for t in lex_tokens(text) {
            self.text.push(t.clone());
            let e = fnv1a(&t);
            self.exact.insert(e);
            let k = stem_key(&t);
            if k != e {
                self.stem.insert(k);
            }
        }
    }

    /// Full weight on an exact token, [`STEM_FACTOR`] of it on a stem hit, zero otherwise.
    fn weight(&self, exact: u32, stem: u32) -> f32 {
        if self.exact.contains(&exact) {
            1.0
        } else if self.stem.contains(&stem) {
            STEM_FACTOR
        } else {
            0.0
        }
    }
}

/// A query token, resolved once: its exact hash, its stem hash and its idf.
#[derive(Clone, Copy)]
struct QTok {
    exact: u32,
    stem: u32,
    idf: f32,
}

/// One crate's card: what the crate calls itself and what its manifest says it is for.
/// Whether a card is a statement of purpose or a passage of prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKind {
    /// From a crate's `Cargo.toml`: the crate's own name and the `description` (+ `keywords`)
    /// the author wrote about it.
    Manifest,
    /// From a document section, which carries its crate's description plus the section's
    /// first sentence. Prose, and scored as prose.
    Section,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrateCard {
    pub repo: String,
    pub krate: String,
    /// Node id of the crate node — the manifest the description was read from.
    pub node: usize,
    pub kind: CardKind,
    name: FieldSet,
    desc: FieldSet,
}

impl CrateCard {
    fn new(repo: &str, krate: &str, node: usize, summary: &str, kind: CardKind) -> Self {
        let mut name = FieldSet::default();
        name.absorb(krate);
        let mut desc = FieldSet::default();
        desc.absorb(summary);
        Self {
            repo: repo.to_string(),
            krate: krate.to_string(),
            node,
            kind,
            name,
            desc,
        }
    }

    /// How much of this card counts. A manifest is a statement of purpose; a section is
    /// prose. See [`W_SECTION_SCALE`].
    fn scale(&self) -> f32 {
        match self.kind {
            CardKind::Manifest => 1.0,
            CardKind::Section => W_SECTION_SCALE,
        }
    }

    fn token_weight(&self, q: &QTok) -> f32 {
        (self.name.weight(q.exact, q.stem) * W_CRATE_EXACT)
            .max(self.desc.weight(q.exact, q.stem) * W_DESC_EXACT)
            * self.scale()
    }

    /// Both words of a pair in the same field of this crate.
    fn both_in(&self, a: u32, b: u32) -> bool {
        let pair = |f: &FieldSet| f.exact.contains(&a) && f.exact.contains(&b);
        pair(&self.name) || pair(&self.desc)
    }

    fn score(&self, toks: &[QTok], idf_sum: f32) -> f32 {
        coverage_score(
            toks,
            idf_sum,
            |q| self.token_weight(q),
            |a, b| self.both_in(a, b),
        ) * self.scale()
    }
}

/// What one repo says about itself: its own name, its README's opening sentence, and the
/// cards of its crates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoCard {
    pub repo: String,
    name: FieldSet,
    lead: FieldSet,
    pub crates: Vec<CrateCard>,
    /// Node id of the repo node — where a lexical-only answer points.
    pub primary: usize,
}

impl RepoCard {
    fn new(repo: &str, primary: usize) -> Self {
        let mut name = FieldSet::default();
        name.absorb(repo);
        Self {
            repo: repo.to_string(),
            name,
            lead: FieldSet::default(),
            crates: Vec::new(),
            primary,
        }
    }

    fn token_weight(&self, q: &QTok) -> f32 {
        (self.name.weight(q.exact, q.stem) * W_NAME_EXACT)
            .max(self.lead.weight(q.exact, q.stem) * W_LEAD_EXACT)
    }

    fn both_in(&self, a: u32, b: u32) -> bool {
        let pair = |f: &FieldSet| f.exact.contains(&a) && f.exact.contains(&b);
        pair(&self.name) || pair(&self.lead)
    }

    /// The repo's own opening words, as the card holds them. Read by the negative control
    /// that asserts a repo with no README has none of its own.
    #[must_use]
    pub fn lead_tokens(&self) -> Vec<String> {
        self.lead.text.clone()
    }
}

/// The repo-level term from its crate cards: the best one at full weight, the second and
/// third at [`SECOND_CRATE_FACTOR`]. A 40-crate workspace cannot win by surface area — it
/// would take *one* crate whose description is about the query — but a repo whose
/// `worker`, `evidence` and `verification` crates each answer part of the question is
/// right for a reason a single crate is not.
fn crate_term(best: &[f32; 3]) -> f32 {
    best.iter()
        .zip(std::iter::once(1.0).chain(SECOND_CRATE_FACTOR.iter().copied()))
        .map(|(s, w)| s * w)
        .sum()
}

/// The scoring rule both card kinds share.
///
/// It is **coverage**, not a bag of idf mass. `matched` is the field weight of every query
/// word the card accounts for; `ceiling` is every query word weighted at [`W_NAME_EXACT`],
/// the best any field can do. So a card scores high for answering *most of the question*,
/// which is what a capability description does. Weighting by idf alone — the obvious thing
/// — lets one ultra-rare word carry a whole query: a repo literally named `*-verify` would
/// beat a repo whose crates are `worker`, `evidence` and `verification` and which therefore
/// matches three of the six words. Rarity still counts, as [`RARITY_SHARE`] of the score,
/// but it cannot carry a match on its own.
fn coverage_score(
    toks: &[QTok],
    idf_sum: f32,
    weight: impl Fn(&QTok) -> f32,
    both_in: impl Fn(u32, u32) -> bool,
) -> f32 {
    let ceiling = toks.len() as f32 * W_NAME_EXACT;
    // No field weight at all is a degenerate configuration, not a card that answers
    // everything. Without this guard the coverage below is 0/0, and `min` hands back 1.0.
    if ceiling <= 0.0 {
        return 0.0;
    }
    let mut matched = 0.0f32;
    let mut matched_idf = 0.0f32;
    for q in toks {
        let w = weight(q);
        if w > 0.0 {
            matched += w;
            matched_idf += w * q.idf;
        }
    }
    for w in toks.windows(2) {
        if both_in(w[0].exact, w[1].exact) {
            // A phrase in one field is worth a fraction of a word, capped so a long query
            // cannot stack its bigrams into a fake perfect score.
            matched += W_BIGRAM * W_NAME_EXACT;
            matched_idf += W_BIGRAM * w[0].idf.min(w[1].idf) * W_NAME_EXACT;
        }
    }
    let coverage = (matched / ceiling).min(1.0);
    let rarity = if idf_sum > 0.0 {
        matched_idf / (idf_sum * W_NAME_EXACT)
    } else {
        0.0
    };
    (1.0 - RARITY_SHARE) * coverage + RARITY_SHARE * rarity.min(1.0)
}

/// The whole lexical arm: one card per repo and per crate, plus the idf table both are
/// scored with.
#[derive(Clone, Debug, Default)]
pub struct LexIndex {
    pub cards: Vec<RepoCard>,
    df: std::collections::HashMap<u32, usize>,
    /// token -> repos whose *own* name or lead sentence carries it.
    post_repo: std::collections::HashMap<u32, Vec<u32>>,
    /// token -> `(repo, crate position)` for every crate card that carries it.
    post_crate: std::collections::HashMap<u32, Vec<(u32, u32)>>,
}

impl LexIndex {
    /// Derive the cards from a built tree. No filesystem access: the repo name and the
    /// README's lead sentence come from the repo node's title and summary, and a crate's
    /// name and description come from the crate node's title and summary (which are the
    /// manifest `name` and `description` + `keywords`). A warm start therefore rebuilds
    /// the arm exactly, with no change to the cache format.
    #[must_use]
    pub fn from_tree(tree: &DocTree, refs: &[NodeRef]) -> Self {
        let mut cards: Vec<RepoCard> = Vec::new();
        let mut idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (id, r) in refs.iter().enumerate() {
            if r.repo.is_empty() || r.repo == CORPUS_REPO {
                continue;
            }
            let next = cards.len();
            let pos = *idx.entry(r.repo.clone()).or_insert_with(|| {
                cards.push(RepoCard::new(&r.repo, id));
                next
            });
            let Some(node) = tree.node(id) else { continue };
            let card = &mut cards[pos];
            match &r.krate {
                Some(k) => {
                    // A manifest is a statement of purpose; a document section is prose.
                    // They are the same shape of card and they are not the same kind of
                    // claim, so the card records which one it is.
                    let kind = match r.path.as_deref() {
                        Some(p) if p.ends_with("Cargo.toml") => CardKind::Manifest,
                        _ => CardKind::Section,
                    };
                    card.crates
                        .push(CrateCard::new(&r.repo, k, id, &node.summary, kind));
                }
                None => {
                    card.primary = id;
                    if r.repo != MEMORY_REPO {
                        // The repo's OWN opening prose, not the repo node's summary: that
                        // summary is the README's first sentence followed by every crate
                        // description in the workspace, truncated to 60 words, so feeding it
                        // to the lead field handed a 35-crate workspace 35 crates' worth of
                        // vocabulary at lead weight. `lead` is the README, or nothing.
                        if let Some(lead) = &r.lead {
                            card.lead.absorb(lead);
                        }
                    }
                }
            }
        }
        // Document frequency is counted over *repos*, not over cards: a word that appears
        // in forty crates of one workspace is not rare, it is that workspace's word.
        let mut df: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
        let mut post_repo: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        let mut post_crate: std::collections::HashMap<u32, Vec<(u32, u32)>> =
            std::collections::HashMap::new();
        for (ri, c) in cards.iter().enumerate() {
            let ri32 = ri as u32;
            for f in [&c.name, &c.lead] {
                for t in &f.exact {
                    *df.entry(*t).or_insert(0) += 1;
                    post_repo.entry(*t).or_default().push(ri32);
                }
                for t in &f.stem {
                    post_repo.entry(*t).or_default().push(ri32);
                }
            }
            for (ci, k) in c.crates.iter().enumerate() {
                for f in [&k.name, &k.desc] {
                    for t in &f.exact {
                        *df.entry(*t).or_insert(0) += 1;
                        post_crate.entry(*t).or_default().push((ri32, ci as u32));
                    }
                    for t in &f.stem {
                        post_crate.entry(*t).or_default().push((ri32, ci as u32));
                    }
                }
            }
        }
        Self {
            cards,
            df,
            post_repo,
            post_crate,
        }
    }

    /// Inverse document frequency over repos. A word only three repos use counts for much
    /// more than a word forty do; a word no repo uses cannot vote at all.
    fn idf(&self, token: u32) -> f32 {
        let n = self.cards.len().max(1) as f32;
        let df = *self.df.get(&token).unwrap_or(&0) as f32;
        ((n + 1.0) / (df + 1.0)).ln().max(0.20)
    }

    fn query_tokens(&self, query: &str) -> (Vec<QTok>, f32) {
        let toks: Vec<QTok> = lex_tokens(query)
            .iter()
            .map(|t| {
                let e = fnv1a(t);
                QTok {
                    exact: e,
                    stem: stem_key(t),
                    idf: self.idf(e),
                }
            })
            .collect();
        let idf_sum = toks.iter().map(|q| q.idf).sum();
        (toks, idf_sum)
    }

    /// Score every card against `query`, best first, on a 0..1 coverage scale.
    ///
    /// Only the cards the postings lists name are scored. A card that carries none of the
    /// query's words scores zero by construction, so skipping it costs nothing and turns
    /// the arm from a sweep over every crate in the corpus into a few hundred lookups.
    #[must_use]
    pub fn score(&self, query: &str) -> Vec<(String, f32)> {
        let (toks, idf_sum) = self.query_tokens(query);
        if toks.is_empty() || idf_sum <= 0.0 || self.cards.is_empty() {
            return Vec::new();
        }
        // Candidates: repos whose own words match, and repos with a matching crate card.
        let mut repos: Vec<u32> = Vec::new();
        let mut crates: Vec<(u32, u32)> = Vec::new();
        for q in &toks {
            if let Some(v) = self.post_repo.get(&q.exact) {
                repos.extend_from_slice(v);
            }
            if let Some(v) = self.post_repo.get(&q.stem) {
                repos.extend_from_slice(v);
            }
            if let Some(v) = self.post_crate.get(&q.exact) {
                crates.extend_from_slice(v);
            }
            if let Some(v) = self.post_crate.get(&q.stem) {
                crates.extend_from_slice(v);
            }
        }
        repos.sort_unstable();
        repos.dedup();
        crates.sort_unstable();
        crates.dedup();
        // Best three crate cards per repo, with the falloff weights.
        let mut per_repo: Vec<[f32; 3]> = vec![[0.0; 3]; self.cards.len()];
        for (ri, ci) in crates {
            let Some(c) = self.cards.get(ri as usize) else {
                continue;
            };
            let Some(k) = c.crates.get(ci as usize) else {
                continue;
            };
            let s = k.score(&toks, idf_sum);
            if s <= 0.0 {
                continue;
            }
            let slot = &mut per_repo[ri as usize];
            // Insert into the descending top-3, shifting the rest down.
            for i in 0..3 {
                if s > slot[i] {
                    for j in (i + 1..3).rev() {
                        slot[j] = slot[j - 1];
                    }
                    slot[i] = s;
                    break;
                }
            }
        }
        let mut out: Vec<(String, f32)> = self
            .cards
            .iter()
            .enumerate()
            .filter(|(ri, _)| {
                repos.contains(&(*ri as u32)) || per_repo[*ri].iter().any(|s| *s > 0.0)
            })
            .filter_map(|(ri, c)| {
                let s = coverage_score(
                    &toks,
                    idf_sum,
                    |q| c.token_weight(q),
                    |a, b| c.both_in(a, b),
                )
                .max(crate_term(&per_repo[ri]));
                (s > 0.0).then(|| (c.repo.clone(), s))
            })
            .collect();
        out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        out
    }
}

// ── the tree ────────────────────────────────────────────────────────────────────────────────────

/// Where a node lives on disk. Indexed by node id; `path` is `None` for the corpus root,
/// repo nodes and crate nodes, which are containers rather than places.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NodeRef {
    pub repo: String,
    pub krate: Option<String>,
    pub path: Option<String>,
    /// Inclusive 1-based line range in `path`.
    pub lines: (usize, usize),
    /// The repo's own opening prose, carried separately from the node summary.
    ///
    /// The repo node's summary is the README's first sentence *followed by every crate
    /// description in the workspace*, truncated to 60 words. That is the right text for the
    /// walk to route on and the wrong text for a card's `lead` field: without this the
    /// lexical arm read a workspace's crate descriptions as though its README had said
    /// them. Set on the repo node, `None` everywhere else.
    pub lead: Option<String>,
}

/// One answer from the walk.
#[derive(Clone, Debug, PartialEq)]
pub struct TreeHit {
    pub repo: String,
    pub krate: Option<String>,
    pub path: String,
    pub lines: (usize, usize),
    pub snippet: String,
    /// The node's own deterministic summary — the same text the walk routed on.
    pub summary: String,
    /// PageIndex `structure`: repo → crate → heading path.
    pub structure: Vec<String>,
    /// The fused ranking score: the repo-level lexical arm plus [`WALK_WEIGHT`] times the
    /// PageIndex walk's own score, normalised against the best walk hit in this result.
    pub score: f64,
    /// The PageIndex walk's score for this hit, before fusion. Reported so a caller can
    /// see what the tree thought before the lexical arm spoke.
    pub walk_score: f64,
    /// The repo card's lexical score for the query, before fusion.
    pub lex_score: f64,
    /// True for the prose memory corpus.
    pub memory: bool,
    /// True when the walk returned the node whole rather than descending into it.
    pub collapsed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TreeStats {
    pub repos: usize,
    pub crates: usize,
    pub files_read: usize,
    pub nodes: usize,
    pub bytes_read: u64,
    pub skipped_oversize: usize,
    pub memory_files: usize,
    /// Repos and paths removed by the worktree rules.
    pub worktrees_excluded: usize,
    /// Repos and paths removed by the scratch rules.
    pub scratch_excluded: usize,
    /// Sections dropped by `max_sections_per_doc`.
    pub sections_truncated: usize,
    /// `1` when `max_nodes` was reached.
    pub nodes_capped: usize,
    pub build_ms: u64,
}

impl TreeStats {
    #[must_use]
    pub fn corpus_mb(&self) -> f64 {
        self.bytes_read as f64 / (1024.0 * 1024.0)
    }
}

/// The repo-level tree plus its per-node provenance.
pub struct RepoTree {
    tree: DocTree,
    refs: Vec<NodeRef>,
    stats: TreeStats,
    worktree_paths: Vec<String>,
    /// The repo-level lexical arm. Derived from `tree` + `refs`, never from disk.
    lex: LexIndex,
}

impl RepoTree {
    /// Build the tree from the corpus. Streaming: one file open at a time.
    #[must_use]
    pub fn build(config: &TreeConfig) -> Self {
        let started = std::time::Instant::now();
        let worktree_paths = config.worktree_paths();
        let mut b = Builder {
            config,
            worktree_paths: &worktree_paths,
            nodes: Vec::new(),
            refs: Vec::new(),
            stats: TreeStats::default(),
            node_budget: config.max_nodes,
        };
        b.push_node(
            None,
            "Corpus".to_string(),
            format!("Every repo under {}", config.root.display()),
            (1, 1),
        );
        self::set_ref(
            &mut b.refs,
            0,
            NodeRef {
                repo: CORPUS_REPO.to_string(),
                ..NodeRef::default()
            },
        );
        let mut repos: Vec<PathBuf> = Vec::new();
        if config.root.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&config.root) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        repos.push(e.path());
                    }
                }
            }
        }
        repos.sort();
        for repo_dir in &repos {
            let name = repo_dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            // A top-level entry that is a duplicate checkout, untracked scratch or a
            // derived tree is not a repo. Admitting it would put a container node in the
            // tree for a directory that holds no capability at all.
            if let Some(reason) = b.excluded(repo_dir, &name) {
                match reason {
                    Exclusion::Worktree => b.stats.worktrees_excluded += 1,
                    Exclusion::Scratch => b.stats.scratch_excluded += 1,
                    Exclusion::Skip => {}
                }
                continue;
            }
            if is_skipped_dir(&name) {
                b.stats.scratch_excluded += 1;
                continue;
            }
            b.ingest_repo(repo_dir);
        }
        if let Some(mem) = &config.memory_dir {
            b.ingest_memory(mem);
        }
        let stats = b.stats.clone();
        let nodes = std::mem::take(&mut b.nodes);
        let refs = std::mem::take(&mut b.refs);
        let mut out = Self {
            tree: DocTree::from_structure(String::new(), nodes),
            refs,
            stats,
            worktree_paths,
            lex: LexIndex::default(),
        };
        out.lex = LexIndex::from_tree(&out.tree, &out.refs);
        out.stats.build_ms = started.elapsed().as_millis() as u64;
        out
    }

    /// Walk the tree top-down, returning up to `k` answers, best first.
    ///
    /// One hit per **file**: three sections of one README are not three answers to "what
    /// already exists for X?". The walk collects a wider candidate set than `k` and the
    /// file-level dedupe happens here, before truncation.
    #[must_use]
    pub fn search(&self, query: &str, k: usize, beam: usize) -> Vec<TreeHit> {
        let (hits, _) = self.search_trace(query, k, beam);
        hits
    }

    /// Walk, fuse with the lexical arm, and report what the walk cost.
    ///
    /// Two arms, one ranking. The PageIndex walk supplies the candidate nodes — where the
    /// evidence lives — and the repo cards supply the prior over *which repo*. The walk is
    /// normalised against the best hit it returned and enters the fused score at
    /// [`WALK_WEIGHT`], so a repo whose own manifest describes the query beats a larger
    /// repo that merely mentions it, and a tie falls to the tree.
    #[must_use]
    pub fn search_trace(
        &self,
        query: &str,
        k: usize,
        beam: usize,
    ) -> (Vec<TreeHit>, crate::memory::doctree::WalkResult) {
        if k == 0 || query.trim().is_empty() {
            return (
                Vec::new(),
                crate::memory::doctree::WalkResult {
                    hits: Vec::new(),
                    nodes_visited: 0,
                    nodes_total: self.tree.nodes().len(),
                    collapsed_hits: 0,
                },
            );
        }
        let params = self.config_walk(beam, (k * 8).max(48));
        let trace = self.tree.search_trace(query, params);
        // Over-fetch: the fusion reorders candidates, and dedupe below throws hits away.
        let candidates = self.hits_from(&trace.hits, self.rerank_pool(k));
        (self.rerank(query, candidates, k), trace)
    }

    /// How many distinct files the fusion may look at before truncation. Bigger than `k` so
    /// that a reordering has something to reorder.
    fn rerank_pool(&self, k: usize) -> usize {
        k.saturating_mul(8).max(64)
    }

    /// Fuse the walk's candidates with the repo cards, and take one hit per **repo**.
    ///
    /// Repo-level dedupe is the honest answer shape for "where does this already exist?":
    /// three sections of one README are one answer, not three, and reporting them as the
    /// top three makes the hit rate look better than the routing is.
    fn rerank(&self, query: &str, mut cands: Vec<TreeHit>, k: usize) -> Vec<TreeHit> {
        let scored = self.lex.score(query);
        if std::env::var("LANDSCAPE_DEBUG_RANK").as_deref() == Ok("1") {
            for (r, s) in scored.iter().take(12) {
                eprintln!("lex {s:8.3} {r}");
            }
        }
        let lex: std::collections::HashMap<&str, f32> =
            scored.iter().map(|(r, s)| (r.as_str(), *s)).collect();
        let mut max_walk = cands.iter().map(|c| c.score).fold(0.0f64, f64::max);
        // Admit the best repos the walk never returned. Without this the arm could only
        // reorder what the walk already chose, and the walk's whole failure mode is
        // pruning the repo whose *name* is the answer.
        let present: std::collections::HashSet<String> =
            cands.iter().map(|c| c.repo.clone()).collect();
        let mut admitted = 0usize;
        for (repo, _l) in scored.iter().take(LEX_ONLY_REPOS * 4) {
            if admitted >= LEX_ONLY_REPOS {
                break;
            }
            if present.contains(repo) {
                continue;
            }
            let Some(card) = self.lex.cards.iter().find(|c| c.repo == *repo) else {
                continue;
            };
            let Some(hit) = self.primary_hit(card) else {
                continue;
            };
            admitted += 1;
            max_walk = max_walk.max(hit.walk_score);
            cands.push(hit);
        }
        let max_walk = max_walk.max(f64::MIN_POSITIVE);
        for c in &mut cands {
            let l = lex.get(c.repo.as_str()).copied().unwrap_or(0.0);
            let w = c.score / max_walk;
            c.lex_score = f64::from(l);
            c.walk_score = c.score;
            c.score = f64::from(l) + WALK_WEIGHT * w;
        }
        cands.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out: Vec<TreeHit> = Vec::with_capacity(k);
        for c in cands {
            if !seen.insert(c.repo.clone()) {
                continue;
            }
            out.push(c);
            if out.len() >= k {
                break;
            }
        }
        for h in &mut out {
            if h.snippet.is_empty() {
                h.snippet = snippet_for(&h.path, h.lines);
            }
        }
        out
    }

    /// The hit a lexically-admitted repo is represented by: the repo node itself, which is
    /// the README and its opening sentence. `None` for a repo with neither a README nor a
    /// crate node — nothing on disk to point at, so nothing to claim.
    fn primary_hit(&self, card: &RepoCard) -> Option<TreeHit> {
        // The repo node when it owns a README; otherwise the crate node, whose manifest is
        // the file the card's description was read from.
        let id = match self.refs.get(card.primary) {
            Some(r) if r.path.is_some() => card.primary,
            _ => *card.crates.first().map(|c| &c.node)?,
        };
        let r = self.refs.get(id)?;
        let node = self.tree.node(id);
        Some(TreeHit {
            repo: r.repo.clone(),
            krate: r.krate.clone(),
            path: r.path.clone()?,
            lines: r.lines,
            snippet: String::new(),
            summary: node.map(|n| n.summary.clone()).unwrap_or_default(),
            structure: self.structure_of(id),
            score: 0.0,
            walk_score: 0.0,
            lex_score: 0.0,
            memory: r.repo == MEMORY_REPO,
            collapsed: node.is_some_and(|n| !n.is_leaf()),
        })
    }

    /// The lexical arm on its own, best first. Exposed so the negative-control test can
    /// exercise the boost without the walk in the way.
    #[must_use]
    pub fn lex_score(&self, query: &str) -> Vec<(String, f32)> {
        self.lex.score(query)
    }

    /// The cards the lexical arm scores.
    #[must_use]
    pub fn cards(&self) -> &[RepoCard] {
        &self.lex.cards
    }

    fn config_walk(&self, beam: usize, max_hits: usize) -> WalkParams {
        WalkParams {
            beam: beam.max(1),
            max_hits,
            ..WalkParams::default()
        }
    }

    fn hits_from(&self, walked: &[crate::memory::doctree::TreeHit], k: usize) -> Vec<TreeHit> {
        let mut out: Vec<TreeHit> = Vec::new();
        let mut seen_files: Vec<String> = Vec::new();
        for w in walked {
            let Some(r) = self.refs.get(w.node_id) else {
                continue;
            };
            let Some(path) = r.path.clone() else {
                // A container node (repo / crate). It answers "which repo", not "where",
                // and a caller that gets a container has to ask again to get a place.
                continue;
            };
            if seen_files.contains(&path) {
                continue;
            }
            seen_files.push(path.clone());
            let node = self.tree.node(w.node_id);
            let structure = self.structure_of(w.node_id);
            out.push(TreeHit {
                repo: r.repo.clone(),
                krate: r.krate.clone(),
                path: path.clone(),
                lines: r.lines,
                // Snippets read a file from disk. A fusion pool is 64 candidates and the
                // answer is three of them, so the read happens in `rerank`, after the
                // truncation, and only for what is actually returned.
                snippet: String::new(),
                summary: node.map(|n| n.summary.clone()).unwrap_or_default(),
                structure,
                score: w.score,
                walk_score: w.score,
                lex_score: 0.0,
                memory: r.repo == MEMORY_REPO,
                collapsed: node.is_some_and(|n| !n.is_leaf()),
            });
            if out.len() >= k {
                break;
            }
        }
        out
    }

    /// PageIndex `structure`: repo → crate → heading path, outermost first.
    fn structure_of(&self, id: usize) -> Vec<String> {
        let mut parts = self.tree.heading_path(id);
        if let Some(r) = self.refs.get(id) {
            if r.repo != MEMORY_REPO && !parts.contains(&r.repo) {
                parts.insert(0, r.repo.clone());
            }
            if let Some(k) = &r.krate {
                if !parts.contains(k) {
                    parts.insert(1, k.clone());
                }
            }
        }
        parts
    }

    #[must_use]
    pub fn stats(&self) -> &TreeStats {
        &self.stats
    }

    #[must_use]
    pub fn tree(&self) -> &DocTree {
        &self.tree
    }

    #[must_use]
    pub fn refs(&self) -> &[NodeRef] {
        &self.refs
    }

    #[must_use]
    pub fn node_ref(&self, id: usize) -> Option<&NodeRef> {
        self.refs.get(id)
    }

    #[must_use]
    pub fn repos(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .refs
            .iter()
            .map(|r| r.repo.clone())
            .filter(|r| r != CORPUS_REPO && !r.is_empty())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Every path the walk is allowed to open. Exposed so the grep baseline can be handed
    /// exactly the same corpus — a comparison over a different file set is not a comparison.
    #[must_use]
    pub fn indexed_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for r in &self.refs {
            if let Some(p) = &r.path {
                v.push(p.clone());
            }
        }
        v.sort();
        v.dedup();
        v
    }

    /// Paths excluded as duplicate worktrees / scratch. Reported so the exclusion is
    /// visible rather than silent.
    #[must_use]
    pub fn worktree_paths(&self) -> &[String] {
        &self.worktree_paths
    }

    pub fn to_value(&self) -> crate::memory::json_compat::Value {
        let s = &self.stats;
        crate::memory::json_compat::jobj(vec![
            ("repos", crate::memory::json_compat::num_to_term(s.repos)),
            ("crates", crate::memory::json_compat::num_to_term(s.crates)),
            (
                "files_read",
                crate::memory::json_compat::num_to_term(s.files_read),
            ),
            ("nodes", crate::memory::json_compat::num_to_term(s.nodes)),
            (
                "build_ms",
                crate::memory::json_compat::num_to_term(s.build_ms),
            ),
            (
                "worktrees_excluded",
                crate::memory::json_compat::num_to_term(s.worktrees_excluded),
            ),
            (
                "scratch_excluded",
                crate::memory::json_compat::num_to_term(s.scratch_excluded),
            ),
        ])
    }
}

impl TreeHit {
    /// The MCP wire shape. `lines` / `lines_end` are the inclusive 1-based range.
    #[must_use]
    pub fn to_value(&self) -> crate::memory::json_compat::Value {
        use crate::memory::json_compat::{jstr, num_to_term};
        crate::memory::json_compat::jobj(vec![
            ("repo", jstr(&self.repo)),
            (
                "crate",
                crate::memory::json_compat::jopt(self.krate.as_deref().map(jstr)),
            ),
            ("path", jstr(&self.path)),
            ("lines", num_to_term(self.lines.0)),
            ("lines_end", num_to_term(self.lines.1)),
            ("snippet", jstr(&self.snippet)),
            ("summary", jstr(&self.summary)),
            (
                "structure",
                crate::memory::json_compat::jarr(
                    self.structure.iter().map(jstr).collect::<Vec<_>>(),
                ),
            ),
            ("score", num_to_term(self.score)),
            ("walk_score", num_to_term(self.walk_score)),
            ("lex_score", num_to_term(self.lex_score)),
            ("source", jstr(if self.memory { "memory" } else { "repo" })),
        ])
    }
}

// ── the builder ─────────────────────────────────────────────────────────────────────────────────

/// Assign a node's provenance, padding `refs` so `id` is always addressable.
fn set_ref(refs: &mut Vec<NodeRef>, id: usize, r: NodeRef) {
    while refs.len() <= id {
        refs.push(NodeRef::default());
    }
    refs[id] = r;
}
struct Builder<'a> {
    config: &'a TreeConfig,
    worktree_paths: &'a [String],
    nodes: Vec<DocNode>,
    refs: Vec<NodeRef>,
    stats: TreeStats,
    node_budget: usize,
}

/// A crate manifest found on disk: the two fields that carry what a crate is *for*.
struct CrateManifest {
    name: String,
    description: String,
    keywords: String,
}

impl<'a> Builder<'a> {
    fn out_of_budget(&self) -> bool {
        self.nodes.len() >= self.node_budget
    }

    /// Append a node and return its id. `parent` `None` makes it the root.
    fn push_node(
        &mut self,
        parent: Option<usize>,
        title: String,
        summary: String,
        lines: (usize, usize),
    ) -> usize {
        let id = self.nodes.len();
        let depth = parent.map_or(0, |p| self.nodes[p].depth + 1);
        self.nodes.push(DocNode {
            id,
            parent,
            children: Vec::new(),
            title,
            depth,
            // A non-empty summary is a precondition of `DocTree::from_structure`: the
            // extractive fallback reads section text, and a structural tree has none.
            summary,
            // The span unit is lines. `(1, 1)` marks a container that owns no lines of
            // its own — the cost laws then read its span as its children's sum.
            page_range: PageRange {
                start: lines.0.max(1),
                end: lines.1.max(1),
            },
            byte_range: (0, 0),
            text_range: (0, 0),
            subtree_pages: 1,
        });
        if let Some(p) = parent {
            self.nodes[p].children.push(id);
        }
        id
    }

    fn push_ref(&mut self, id: usize, r: NodeRef) {
        set_ref(&mut self.refs, id, r);
    }

    fn ingest_repo(&mut self, repo_dir: &Path) {
        if self.out_of_budget() {
            return;
        }
        let repo_name = repo_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| repo_dir.display().to_string());
        if let Some(reason) = self.excluded(repo_dir, &repo_name) {
            match reason {
                Exclusion::Worktree => self.stats.worktrees_excluded += 1,
                Exclusion::Scratch => self.stats.scratch_excluded += 1,
                Exclusion::Skip => {}
            }
            return;
        }
        self.stats.repos += 1;

        // Collect first, then build: a repo node's summary needs to know its crates, and a
        // crate node needs to know which docs belong to it.
        let (manifests, docs) = self.scan_repo(repo_dir);

        let mut crate_summaries: Vec<String> = Vec::new();
        for (_, m) in &manifests {
            let s = crate_summary(m);
            if !s.trim().is_empty() {
                crate_summaries.push(s);
            }
        }
        let repo_doc = docs.iter().find(|d| d.krate.is_none() && d.is_primary);
        let repo_summary = match repo_doc {
            Some(d) => {
                let first = self.first_sentence_of(d);
                if first.trim().is_empty() {
                    crate_summaries.join(". ")
                } else {
                    format!("{first}. {}", crate_summaries.join(". "))
                }
            }
            None => crate_summaries.join(". "),
        };
        // The repo node names the repo's own README as its place. A repo whose subtree is
        // too small to be worth descending into is then still a citable answer rather than
        // a node the walk has to throw away.
        let repo_lines = repo_doc.map_or((1, 1), |d| (1, line_count_of(d)));
        let repo_path = repo_doc.map(|d| d.path.display().to_string());
        let repo_node = self.push_node(
            Some(0),
            repo_name.clone(),
            trim_words(&repo_summary, 60),
            repo_lines,
        );
        self.push_ref(
            repo_node,
            NodeRef {
                repo: repo_name.clone(),
                krate: None,
                path: repo_path,
                lines: repo_lines,
                lead: repo_doc
                    .map(|d| self.first_sentence_of(d))
                    .filter(|s| !s.trim().is_empty()),
            },
        );

        // Crate nodes, in scan order (path-sorted, so deterministic). Each names its own
        // `Cargo.toml` — which is exactly where the description the walk routed on lives.
        let mut crate_nodes: Vec<(String, usize)> = Vec::new();
        for (manifest_path, m) in &manifests {
            if self.out_of_budget() {
                break;
            }
            self.stats.crates += 1;
            let lines = manifest_lines(manifest_path);
            let id = self.push_node(
                Some(repo_node),
                m.name.clone(),
                trim_words(&crate_summary(m), 60),
                lines,
            );
            self.push_ref(
                id,
                NodeRef {
                    repo: repo_name.clone(),
                    krate: Some(m.name.clone()),
                    path: Some(manifest_path.display().to_string()),
                    lines,
                    lead: None,
                },
            );
            crate_nodes.push((m.name.clone(), id));
        }

        // Doc sections, attached to their crate when they live inside one.
        for d in &docs {
            if self.out_of_budget() {
                break;
            }
            let owner = d
                .krate
                .as_ref()
                .and_then(|k| crate_nodes.iter().find(|(n, _)| n == k).map(|(_, id)| *id))
                .unwrap_or(repo_node);
            let desc = d
                .krate
                .as_ref()
                .and_then(|k| manifests.iter().find(|(_, m)| &m.name == k))
                .map(|(_, m)| m.description.clone())
                .unwrap_or_default();
            self.ingest_sections(&repo_name, owner, d, &desc);
        }
    }

    /// Every crate manifest and descriptive doc under a repo, path-sorted.
    fn scan_repo(&self, repo_dir: &Path) -> (Vec<(PathBuf, CrateManifest)>, Vec<RepoDoc>) {
        let mut manifests: Vec<(PathBuf, CrateManifest)> = Vec::new();
        let mut docs: Vec<RepoDoc> = Vec::new();
        let mut queue: std::collections::VecDeque<(PathBuf, Option<String>, usize)> =
            std::collections::VecDeque::new();
        queue.push_back((repo_dir.to_path_buf(), None, 0));
        while let Some((dir, krate, depth)) = queue.pop_front() {
            if depth >= self.config.max_depth {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            children.sort();
            for path in children {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if path.is_dir() {
                    if self.dir_excluded(&path, &name) {
                        continue;
                    }
                    if depth > 0
                        && !DESCEND_NAMES.contains(&name.to_ascii_lowercase().as_str())
                        && !path.join("Cargo.toml").is_file()
                    {
                        continue;
                    }
                    let next_crate = read_manifest(&path).map(|m| m.name).or(krate.clone());
                    queue.push_back((path, next_crate, depth + 1));
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if lower == "cargo.toml" {
                    if let Some(m) = read_manifest(path.parent().unwrap_or(&dir)) {
                        manifests.push((path.clone(), m));
                    }
                } else if DOC_NAMES.contains(&lower.as_str()) || lower.ends_with(".md") {
                    docs.push(RepoDoc {
                        path: path.clone(),
                        krate: krate.clone(),
                        is_primary: DOC_NAMES.contains(&lower.as_str()),
                    });
                }
            }
        }
        manifests.sort_by(|a, b| a.0.cmp(&b.0));
        docs.sort_by(|a, b| a.path.cmp(&b.path));
        (manifests, docs)
    }

    /// Build the section nodes for one doc by reusing `doctree`'s markdown heading
    /// detection, then re-parenting the result under `owner`.
    ///
    /// This is the join between the two halves of the task: heading detection, nesting and
    /// line ranges come from the doctree that already exists; the repo/crate provenance
    /// and the deterministic summary come from here.
    fn ingest_sections(&mut self, repo: &str, owner: usize, doc: &RepoDoc, desc: &str) {
        let Ok(md) = std::fs::metadata(&doc.path) else {
            return;
        };
        if md.len() > self.config.max_file_bytes {
            self.stats.skipped_oversize += 1;
            return;
        }
        let Ok(text) = std::fs::read_to_string(&doc.path) else {
            return;
        };
        self.stats.files_read += 1;
        self.stats.bytes_read += md.len();
        let path_s = doc.path.display().to_string();
        let inner = crate::memory::doctree::DocTree::from_markdown(&text);
        // Depth-limited: a heading's own text plus its direct children is what a reader
        // sees without descending. Anything deeper is reachable through its parent.
        let keep: Vec<&crate::memory::doctree::DocNode> = inner
            .nodes()
            .iter()
            .filter(|n| n.depth > 0 && n.depth <= 2)
            .collect();
        if keep.is_empty() {
            // A doc with no headings at all is still a section — index it whole, under its
            // own file name, so a one-paragraph README is not invisible.
            let lines = line_count(&text);
            let summary = section_summary(&text, desc);
            let id = self.push_node(
                Some(owner),
                doc.path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path_s.clone()),
                trim_words(&summary, 80),
                (1, lines),
            );
            self.push_ref(
                id,
                NodeRef {
                    repo: repo.to_string(),
                    krate: doc.krate.clone(),
                    path: Some(path_s),
                    lines: (1, lines),
                    lead: None,
                },
            );
            return;
        }
        if keep.len() > self.config.max_sections_per_doc {
            self.stats.sections_truncated += keep.len() - self.config.max_sections_per_doc;
        }
        // Map: inner node id -> the repo-tree node it became, so nesting is preserved and
        // depth is capped at 2 under `owner`.
        let mut mapped: Vec<Option<usize>> = vec![None; inner.len()];
        for n in &keep {
            if self.out_of_budget() {
                self.stats.nodes_capped = 1;
                break;
            }
            // A kept node whose parent was dropped attaches to the nearest kept ancestor;
            // with `depth <= 2` the only such case is a dropped preamble.
            let parent = n
                .parent
                .and_then(|p| mapped[p])
                .or(if n.depth == 1 { Some(owner) } else { None })
                .unwrap_or(owner);
            let (start, end) = inner_line_range(n);
            let summary = section_summary(inner.section_text(n.id), desc);
            let id = self.push_node(
                Some(parent),
                n.title.clone(),
                trim_words(&summary, 80),
                (start, end),
            );
            mapped[n.id] = Some(id);
            self.push_ref(
                id,
                NodeRef {
                    repo: repo.to_string(),
                    krate: doc.krate.clone(),
                    path: Some(path_s.clone()),
                    lines: (start, end),
                    lead: None,
                },
            );
        }
    }

    fn ingest_memory(&mut self, mem_dir: &Path) {
        if self.out_of_budget() || !mem_dir.is_dir() {
            return;
        }
        let Ok(rd) = std::fs::read_dir(mem_dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();
        if files.is_empty() {
            return;
        }
        let node = self.push_node(
            Some(0),
            MEMORY_REPO.to_string(),
            "Prose notes about what exists — commentary, not a home.".to_string(),
            (1, 1),
        );
        self.push_ref(
            node,
            NodeRef {
                repo: MEMORY_REPO.to_string(),
                ..NodeRef::default()
            },
        );
        for f in files {
            if self.out_of_budget() {
                break;
            }
            self.stats.memory_files += 1;
            let Ok(md) = std::fs::metadata(&f) else {
                continue;
            };
            if md.len() > self.config.max_file_bytes {
                self.stats.skipped_oversize += 1;
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&f) else {
                continue;
            };
            self.stats.files_read += 1;
            self.stats.bytes_read += md.len();
            let lines = line_count(&text);
            let path_s = f.display().to_string();
            let title = f
                .file_stem()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path_s.clone());
            let id = self.push_node(
                Some(node),
                title,
                trim_words(&section_summary(&text, ""), 80),
                (1, lines),
            );
            self.push_ref(
                id,
                NodeRef {
                    repo: MEMORY_REPO.to_string(),
                    krate: None,
                    path: Some(path_s),
                    lines: (1, lines),
                    lead: None,
                },
            );
        }
    }

    /// The first sentence of a doc's leading prose, for the repo node's summary.
    fn first_sentence_of(&self, doc: &RepoDoc) -> String {
        let Ok(text) = std::fs::read_to_string(&doc.path) else {
            return String::new();
        };
        leading_prose(&text)
    }

    /// Is this path a duplicate checkout or untracked scratch?
    fn excluded(&self, path: &Path, name: &str) -> Option<Exclusion> {
        let full = path.display().to_string();
        if self
            .worktree_paths
            .iter()
            .any(|w| w == &full || full.starts_with(&format!("{w}/")))
        {
            return Some(Exclusion::Worktree);
        }
        if path_components_match(path, WORKTREE_FRAGMENTS) {
            return Some(Exclusion::Worktree);
        }
        if is_scratch_name(name) {
            return Some(Exclusion::Scratch);
        }
        None
    }

    /// Should the walk descend into this directory at all?
    fn dir_excluded(&self, path: &Path, name: &str) -> bool {
        if self.excluded(path, name).is_some() {
            return true;
        }
        is_skipped_dir(name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)] // each variant is named for what it removes; the doc adds nothing
enum Exclusion {
    Worktree,
    Scratch,
    /// A denylisted derived directory (`target`, `node_modules`, a dot dir). Counted
    /// nowhere: these are not interesting enough to report.
    #[allow(dead_code)] // matched for its exclusion; never produced, so nothing constructs it
    Skip,
}

/// A doc file found under a repo.
#[derive(Clone, Debug)]
struct RepoDoc {
    path: PathBuf,
    krate: Option<String>,
    is_primary: bool,
}

impl TreeConfig {
    /// Ask git, once per repo, for the worktrees linked to it.
    ///
    /// `git worktree list --porcelain` prints the main checkout first, then every linked
    /// worktree with a `worktree <path>` line. The first entry is the main checkout; the
    /// rest are duplicates of something already on disk and are excluded.
    fn worktree_paths(&self) -> Vec<String> {
        if !self.use_git_worktrees {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return out;
        };
        let mut repos: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".git").exists())
            .collect();
        repos.sort();
        for repo in repos {
            let Ok(spawned) = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["worktree", "list", "--porcelain"])
                .output()
            else {
                continue;
            };
            if !spawned.status.success() {
                continue;
            }
            let Ok(text) = String::from_utf8(spawned.stdout) else {
                continue;
            };
            let mut first = true;
            for line in text.lines() {
                let Some(rest) = line.strip_prefix("worktree ") else {
                    continue;
                };
                if first {
                    // The main checkout is the home, not a duplicate.
                    first = false;
                    continue;
                }
                out.push(rest.trim().to_string());
            }
        }
        out
    }
}

/// Does any path component below the corpus root match a worktree fragment?
///
/// Fragment matching is per component; a fragment that *starts* with `-` is a container
/// suffix (`telos-worktrees`), not a whole component. A joined fragment (`.claude/worktrees`)
/// is matched against the full path. A repo named `framefold` or `workfold` is untouched;
/// `telos-worktrees/telos` is not.
fn path_components_match(path: &Path, fragments: &[&str]) -> bool {
    let joined = path.display().to_string();
    for frag in fragments {
        if frag.contains('/') {
            if joined.contains(frag) {
                return true;
            }
        } else if let Some(suffix) = frag.strip_prefix('-') {
            if path
                .components()
                .any(|c| c.as_os_str().to_string_lossy().ends_with(suffix))
            {
                return true;
            }
        } else if path
            .components()
            .any(|c| c.as_os_str().to_string_lossy() == *frag)
        {
            return true;
        }
    }
    false
}

/// Untracked scratch by name. Never a home for a capability.
fn is_scratch_name(name: &str) -> bool {
    SCRATCH_DIRS.contains(&name)
        || SCRATCH_PREFIXES.iter().any(|p| name.starts_with(p))
        || name.starts_with(".scratch")
        || name == "_archive"
        || name == "attic"
}

/// Derived trees, by shape: hidden, underscore-prefixed, or on the denylist.
fn is_skipped_dir(name: &str) -> bool {
    if SKIP_DIRS.contains(&name) {
        return true;
    }
    if name.starts_with('.') || name.starts_with('_') {
        return true;
    }
    is_scratch_name(name)
}

// ── deterministic summaries ─────────────────────────────────────────────────────────────────────

/// A crate node's summary: the manifest's own `description`, then its `keywords`.
///
/// This is the text that made a capability query find `parquetfold` before anything was
/// indexed from its README: the manifest is written to say what the crate is *for*.
fn crate_summary(m: &CrateManifest) -> String {
    let mut out = m.description.trim().to_string();
    if !m.keywords.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(m.keywords.trim());
    }
    if out.is_empty() {
        out = format!("crate {}", m.name);
    }
    out
}

/// A section node's summary: **the first sentence of the section**, plus the owning
/// crate's description.
///
/// The second half is deliberate and it is what makes the walk work. A README section is
/// usually about structure ("## Layout"), while the crate description says what the crate
/// is *for*. Carrying it down means a query phrased as a capability reaches a section that
/// never used the word.
fn section_summary(section_text: &str, crate_desc: &str) -> String {
    let first = first_sentence(section_text);
    let desc = crate_desc.trim();
    match (first.is_empty(), desc.is_empty()) {
        (true, true) => String::new(),
        (true, false) => desc.to_string(),
        (false, true) => first,
        (false, false) => format!("{first}. {desc}"),
    }
}

/// The first sentence of a block of prose, without an LLM, **terminator excluded**.
///
/// Heading lines, badges, HTML comments and front-matter are skipped: a summary that opens
/// with `[![build](…)](…)` routes the walk to the badge. The sentence ends at the first
/// `.`/`?`/`!` that is followed by whitespace or end of text, so `e.g.` and `v1.0` do not
/// cut it short. Callers re-add the terminator, which is what keeps
/// `"{first}. {description}"` from reading `directories.. A parquet reader.`.
fn first_sentence(text: &str) -> String {
    let cleaned = strip_headings(text);
    for line in cleaned.lines() {
        let t = line.trim();
        if t.is_empty() || is_furniture(t) {
            continue;
        }
        if let Some(s) = cut_at_sentence_end(t) {
            if s.len() >= 3 {
                return s;
            }
        }
    }
    String::new()
}

/// Leading prose of a document: heading lines and furniture dropped, blank-line separated
/// so the first surviving block is the abstract.
fn leading_prose(text: &str) -> String {
    let cleaned = strip_headings(text);
    let mut block = String::new();
    for line in cleaned.lines() {
        let t = line.trim();
        if is_furniture(t) {
            if !block.is_empty() {
                break;
            }
            continue;
        }
        block.push_str(t);
        block.push(' ');
    }
    first_sentence(&block)
}

/// Drop markdown headings, HTML comments and fenced-code openers.
fn strip_headings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_comment = false;
    let mut in_fence = false;
    for line in text.lines() {
        let t = line.trim();
        if in_comment {
            if t.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if t.starts_with("<!--") {
            in_comment = !t.contains("-->");
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if t.starts_with('#') || t.starts_with("|") || t.starts_with("---") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A line that carries no capability signal: badges, bare links, HTML, list bullets of
/// navigation, YAML front-matter keys.
fn is_furniture(t: &str) -> bool {
    if t.is_empty() {
        return true;
    }
    if t.starts_with('<') || t.starts_with("![") || t.starts_with("[!") {
        return true;
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        return true;
    }
    if t.starts_with("- [") || t.starts_with("* [") || t.starts_with("+ [") {
        return true;
    }
    if t.ends_with(']') && t.contains("](") && !t.contains(' ') {
        return true;
    }
    if t.contains("]:") && !t.contains(' ') {
        return true;
    }
    if t.starts_with("[package]") || t.starts_with("[dependencies]") {
        return true;
    }
    false
}

/// Cut at the first real sentence end. Abbreviations and decimals do not end a sentence.
fn cut_at_sentence_end(t: &str) -> Option<String> {
    let bytes: Vec<char> = t.chars().collect();
    for (i, c) in bytes.iter().enumerate() {
        if !matches!(c, '.' | '?' | '!') {
            continue;
        }
        let next = bytes.get(i + 1).copied();
        let ends = match next {
            None => true,
            Some(n) => n.is_whitespace(),
        };
        if !ends {
            continue;
        }
        let before: String = bytes[..i].iter().collect();
        let tail: String = bytes[..=i].iter().collect();
        // `e.g.` `i.e.` `v1.` `node.rs` — a sentence end needs a word before it.
        let last_word = before.split_whitespace().next_back().unwrap_or("");
        let abbrev = matches!(
            last_word.to_ascii_lowercase().as_str(),
            "e.g" | "i.e" | "etc" | "vs" | "cf" | "approx" | "no" | "fig" | "al"
        ) || last_word.ends_with(|c: char| c.is_ascii_digit()) && last_word.len() == 1;
        if abbrev {
            continue;
        }
        if last_word.chars().count() <= 1 && i > 0 {
            continue;
        }
        let candidate: String = tail
            .trim_end()
            .trim_end_matches(['.', '?', '!'])
            .to_string();
        if candidate.chars().count() < 12 {
            continue;
        }
        return Some(candidate);
    }
    None
}

fn trim_words(text: &str, max: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let words: Vec<&str> = collapsed.split(' ').collect();
    if words.len() <= max {
        return collapsed;
    }
    format!("{}…", words[..max].join(" "))
}

fn line_count(text: &str) -> usize {
    text.lines().count().max(1)
}

/// Line count of a file on disk, 1 if it cannot be read. Used for a container node's span.
fn line_count_of(doc: &RepoDoc) -> usize {
    std::fs::read_to_string(&doc.path).map_or(1, |t| line_count(&t))
}

/// The line range a `Cargo.toml` crate node points at: the `[package]` table, which is
/// where `name` and `description` actually live.
fn manifest_lines(path: &Path) -> (usize, usize) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (1, 1);
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim() == "[package]")
        .map_or(0, |i| i + 1);
    let end = lines
        .iter()
        .skip(start)
        .position(|l| l.trim_start().starts_with('['))
        .map_or(lines.len(), |off| start + off.saturating_sub(1));
    (start + 1, end.max(start + 1))
}

/// Inclusive 1-based line range of a `doctree` node inside its own document.
fn inner_line_range(n: &crate::memory::doctree::DocNode) -> (usize, usize) {
    let (s, e) = n.text_range;
    let start = s + 1;
    let end = if e > s { e } else { s + 1 };
    (start, end)
}

// ── manifest parsing ────────────────────────────────────────────────────────────────────────────

/// Read `[package] name`, `description` and `keywords` from a directory's `Cargo.toml`.
///
/// Hand-rolled, like `landscape`'s: the crate deliberately takes no TOML dependency for
/// three string fields.
fn read_manifest(dir: &Path) -> Option<CrateManifest> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let name = toml_package_field(&text, "name")?;
    Some(CrateManifest {
        name,
        description: toml_package_field(&text, "description").unwrap_or_default(),
        keywords: toml_keywords(&text),
    })
}

fn toml_package_field(text: &str, field: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = t.strip_prefix(field) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let v = rest.trim().trim_matches('"').trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

fn toml_keywords(text: &str) -> String {
    for line in text.lines() {
        let t = line.trim();
        if !t.starts_with("keywords") {
            continue;
        }
        let Some(open) = t.find('[') else { continue };
        let Some(close) = t.rfind(']') else { continue };
        if close <= open {
            continue;
        }
        return t[open + 1..close]
            .split(',')
            .map(|s| s.trim().trim_matches('"').trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

// ── snippets ────────────────────────────────────────────────────────────────────────────────────

/// Read a file's line range for a hit's snippet.
///
/// Read at query time, not build time: the tree stores references, not copies, so a warm
/// query costs one `open`/`seek`/`read` and the cache stays small. A file that has since
/// been deleted is a missing snippet, never a panic.
fn snippet_for(path: &str, lines: (usize, usize)) -> String {
    let (start, end) = lines;
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let body: String = text
        .lines()
        .skip(start.saturating_sub(1))
        .take(end.saturating_sub(start) + 1)
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 320 {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(320).collect();
    format!("{}…", cut.trim_end())
}

// ── cache ───────────────────────────────────────────────────────────────────────────────────────

// The cache stores the *tree*, not postings: title, summary, parent, children, span and
// provenance per node. A warm start rebuilds the BM25 index from that and never touches
// the filesystem walk. Magic + version; a mismatch is a miss, never an error.
const CACHE_MAGIC: &[u8; 8] = b"MFPTREE2";

impl RepoTree {
    /// Serialize to a cache file. Returns the byte count written.
    pub fn save_to(&self, path: &Path) -> std::io::Result<u64> {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(CACHE_MAGIC);
        put_u64(&mut out, self.nodes_len() as u64);
        for id in 0..self.nodes_len() {
            let n = &self.tree.nodes()[id];
            let r = self.refs.get(id).cloned().unwrap_or_default();
            put_u64(&mut out, n.parent.map_or(u64::MAX, |p| p as u64));
            put_str(&mut out, Some(&n.title));
            put_str(&mut out, Some(&n.summary));
            put_u64(&mut out, n.page_range.start as u64);
            put_u64(&mut out, n.page_range.end as u64);
            put_str(&mut out, Some(&r.repo));
            put_str(&mut out, r.krate.as_deref());
            put_str(&mut out, r.path.as_deref());
            put_u64(&mut out, r.lines.0 as u64);
            put_u64(&mut out, r.lines.1 as u64);
            put_str(&mut out, r.lead.as_deref());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, &out)?;
        std::fs::rename(&tmp, path)?;
        Ok(out.len() as u64)
    }

    /// Load from a cache file. `Ok(None)` on any mismatch or truncation.
    #[must_use]
    pub fn load_from(path: &Path, build_ms: u64) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() < 16 || &bytes[..8] != CACHE_MAGIC {
            return None;
        }
        let mut cur = 8usize;
        let n = get_u64(&bytes, &mut cur)? as usize;
        if n == 0 || n > 5_000_000 {
            return None;
        }
        let mut nodes: Vec<DocNode> = Vec::with_capacity(n);
        let mut refs: Vec<NodeRef> = Vec::with_capacity(n);
        for id in 0..n {
            let parent_raw = get_u64(&bytes, &mut cur)?;
            let parent = if parent_raw == u64::MAX {
                None
            } else {
                let p = parent_raw as usize;
                if p >= id {
                    // A parent must precede its child; anything else is a corrupt cache.
                    return None;
                }
                Some(p)
            };
            let title = get_str(&bytes, &mut cur)?.unwrap_or_default();
            let summary = get_str(&bytes, &mut cur)?.unwrap_or_default();
            let start = get_u64(&bytes, &mut cur)? as usize;
            let end = get_u64(&bytes, &mut cur)? as usize;
            let repo = get_str(&bytes, &mut cur)?.unwrap_or_default();
            let krate = get_str(&bytes, &mut cur)?;
            let p = get_str(&bytes, &mut cur)?;
            let l0 = get_u64(&bytes, &mut cur)? as usize;
            let l1 = get_u64(&bytes, &mut cur)? as usize;
            let lead = get_str(&bytes, &mut cur)?;
            nodes.push(DocNode {
                id,
                parent,
                children: Vec::new(),
                title,
                depth: parent.map_or(0, |p| nodes[p].depth + 1),
                summary,
                page_range: PageRange { start, end },
                byte_range: (0, 0),
                text_range: (0, 0),
                subtree_pages: 1,
            });
            refs.push(NodeRef {
                repo,
                krate,
                path: p,
                lines: (l0, l1),
                lead,
            });
        }
        for id in 0..n {
            if let Some(p) = nodes[id].parent {
                nodes[p].children.push(id);
            }
        }
        let mut repos: Vec<String> = refs.iter().map(|r| r.repo.clone()).collect();
        repos.sort();
        repos.dedup();
        let stats = TreeStats {
            repos: repos.len(),
            crates: refs.iter().filter(|r| r.krate.is_some()).count(),
            files_read: refs.iter().filter(|r| r.path.is_some()).count(),
            nodes: n,
            build_ms,
            ..TreeStats::default()
        };
        let tree = DocTree::from_structure(String::new(), nodes);
        let lex = LexIndex::from_tree(&tree, &refs);
        Some(Self {
            tree,
            refs,
            stats,
            worktree_paths: Vec::new(),
            lex,
        })
    }

    fn nodes_len(&self) -> usize {
        self.tree.nodes().len()
    }
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, v: Option<&str>) {
    match v {
        None => out.extend_from_slice(&(-1i64).to_le_bytes()),
        Some(s) => {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
    }
}

fn get_u64(bytes: &[u8], cur: &mut usize) -> Option<u64> {
    let end = cur.checked_add(8)?;
    let a: [u8; 8] = bytes.get(*cur..end)?.try_into().ok()?;
    *cur = end;
    Some(u64::from_le_bytes(a))
}

fn get_str(bytes: &[u8], cur: &mut usize) -> Option<Option<String>> {
    let len = get_u64(bytes, cur)? as i64;
    if len < 0 {
        return Some(None);
    }
    let end = cur.checked_add(len as usize)?;
    let s = std::str::from_utf8(bytes.get(*cur..end)?).ok()?.to_string();
    *cur = end;
    Some(Some(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn cfg(root: &Path) -> TreeConfig {
        TreeConfig {
            root: root.to_path_buf(),
            memory_dir: None,
            use_git_worktrees: false,
            ..TreeConfig::default()
        }
    }

    /// A three-repo corpus: the capability lives in exactly one of them, and the decoy is
    /// walked *first* so an implementation that returns insertion order fails.
    fn corpus() -> TempDir {
        let t = TempDir::new().unwrap();
        let mk = |dir: &str, readme: &str, cargo: Option<&str>| {
            let d = t.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("README.md"), readme).unwrap();
            if let Some(c) = cargo {
                std::fs::write(d.join("Cargo.toml"), c).unwrap();
            }
        };
        mk(
            "aaa-notes",
            "# notes\n\nA log of meetings about lunch scheduling and quarterly usage figures.\n",
            None,
        );
        mk(
            "zzz-parquet",
            "# zzz-parquet\n\nA columnar file format toolkit.\n",
            Some("[package]\nname = \"parquetfold\"\ndescription = \"Sovereign, zero-third-party-dependency Apache Parquet reader and writer\"\nkeywords = [\"parquet\", \"thrift\"]\n"),
        );
        t
    }

    #[test]
    fn a_crate_description_routes_the_walk_to_its_repo() {
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let hits = tree.search("zero dependency parquet reader and writer", 3, 8);
        assert!(
            !hits.is_empty(),
            "expected a hit; tree had {} nodes",
            tree.stats().nodes
        );
        assert_eq!(
            hits.first().map(|h| h.repo.as_str()),
            Some("zzz-parquet"),
            "the capability-bearing repo did not rank first; got {hits:?}"
        );
        assert_eq!(
            hits.first().and_then(|h| h.krate.clone()).as_deref(),
            Some("parquetfold"),
            "the crate node should carry the capability"
        );
    }

    #[test]
    fn a_hit_names_a_place_not_a_container() {
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let hits = tree.search("parquet columnar format", 3, 8);
        let h = hits.first().expect("a hit");
        assert!(
            h.path.ends_with("Cargo.toml") || h.path.ends_with("README.md"),
            "{h:?}"
        );
        assert!(h.lines.0 >= 1 && h.lines.1 >= h.lines.0);
        assert!(
            !h.snippet.trim().is_empty(),
            "a hit must carry its own text"
        );
        assert!(
            !h.structure.is_empty(),
            "a hit must say where it sits in the tree"
        );
    }

    /// NEGATIVE CONTROL — the duplicate-worktree rule. If `WORKTREE_FRAGMENTS` stopped
    /// matching, `telos-worktrees/telos` would hold a byte-identical README and the
    /// walk could not prefer the main checkout over it. That is the exact failure the task
    /// names ("ranks duplicate worktree copies first").
    #[test]
    fn duplicate_worktree_checkouts_are_excluded() {
        let t = TempDir::new().unwrap();
        let body = "# telos\n\nShared agent completion-loop governance: the gate that decides whether a claim becomes a marked-done event.\n";
        for dir in [
            "telos",
            "telos-worktrees/telos",
            "worktrees/telos",
            ".claude/worktrees/telos",
        ] {
            let d = t.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("README.md"), body).unwrap();
        }
        let tree = RepoTree::build(&cfg(t.path()));
        assert_eq!(
            tree.repos(),
            vec!["telos".to_string()],
            "a duplicate checkout entered the tree"
        );
        // Two of the three are caught by the `-worktrees` / `worktrees` component rules;
        // the third is under a hidden `.claude`, rejected by shape before the walk ever
        // reaches it. Which rule fires is not the claim — that only one telos survives is.
        assert!(tree.stats().worktrees_excluded >= 2, "{:?}", tree.stats());
        assert!(
            !tree.indexed_paths().iter().any(|p| p.contains("worktrees")),
            "a worktree copy is reachable: {:?}",
            tree.indexed_paths()
        );
        let hits = tree.search(
            "agent completion loop governance claim becomes marked done",
            3,
            8,
        );
        assert!(
            hits.iter().all(|h| !h.path.contains("worktrees")),
            "{hits:?}"
        );
    }

    /// NEGATIVE CONTROL — the untracked-scratch rule, same shape.
    #[test]
    fn untracked_scratch_is_never_a_home() {
        let t = TempDir::new().unwrap();
        let body = "# decoy\n\nA credential plane for API keys and OpenBao secrets.\n";
        for dir in [".agent-work", "scratch", ".scratchpad", "_archive", "attic"] {
            let d = t.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("README.md"), body).unwrap();
        }
        let real = t.path().join("kleis");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("README.md"), body).unwrap();
        let tree = RepoTree::build(&cfg(t.path()));
        assert_eq!(tree.repos(), vec!["kleis".to_string()]);
        for d in [".agent-work", "scratch", ".scratchpad", "_archive", "attic"] {
            assert!(
                !tree.indexed_paths().iter().any(|p| p.contains(d)),
                "{d} leaked into the tree"
            );
        }
        let hits = tree.search("credential plane for api keys and openbao secrets", 3, 8);
        assert!(hits.iter().all(|h| h.repo == "kleis"), "{hits:?}");
    }

    /// A repo named `framefold` must survive a fragment rule that rejects `worktrees`.
    #[test]
    fn the_worktree_rule_matches_components_not_substrings() {
        assert!(path_components_match(
            Path::new("/p/telos-worktrees/telos"),
            WORKTREE_FRAGMENTS
        ));
        assert!(path_components_match(
            Path::new("/p/worktrees/telos"),
            WORKTREE_FRAGMENTS
        ));
        assert!(!path_components_match(
            Path::new("/p/framefold"),
            WORKTREE_FRAGMENTS
        ));
        assert!(!path_components_match(
            Path::new("/p/workfold"),
            WORKTREE_FRAGMENTS
        ));
        assert!(!path_components_match(
            Path::new("/p/telos"),
            WORKTREE_FRAGMENTS
        ));
    }

    /// The summaries must be a pure function of the bytes on disk — no LLM, no clock, no
    /// ordering luck. Rebuilding from the same corpus must produce the same tree.
    #[test]
    fn summaries_are_deterministic_across_builds() {
        let t = corpus();
        let a = RepoTree::build(&cfg(t.path()));
        let b = RepoTree::build(&cfg(t.path()));
        let sa: Vec<(String, String)> = a
            .tree()
            .nodes()
            .iter()
            .map(|n| (n.title.clone(), n.summary.clone()))
            .collect();
        let sb: Vec<(String, String)> = b
            .tree()
            .nodes()
            .iter()
            .map(|n| (n.title.clone(), n.summary.clone()))
            .collect();
        assert_eq!(sa, sb, "the tree is not reproducible from the same bytes");
    }

    #[test]
    fn a_section_summary_is_its_first_sentence_plus_the_crate_description() {
        assert_eq!(
            section_summary(
                "## Layout\n\nThe crate has three directories. And then some more.",
                "A parquet reader."
            ),
            "The crate has three directories. A parquet reader."
        );
        // A section that is only headings has no first sentence; the description carries it.
        assert_eq!(
            section_summary("## Layout\n\n## Build", "A parquet reader."),
            "A parquet reader."
        );
        assert_eq!(section_summary("", ""), "");
    }

    #[test]
    fn first_sentence_survives_badges_html_and_abbreviations() {
        let text = "# title\n\n<!-- a note -->\n[![ci](https://x/y)](https://x/y)\n\n\
                    SangSec.lean ported to native Rust, no Lean runtime dependency. \
                    One SecRule form for YARA / Sigma detection. Rest of the readme.\n";
        // Terminator excluded, so callers can re-punctuate without doubling it.
        assert_eq!(
            first_sentence(text),
            "SangSec.lean ported to native Rust, no Lean runtime dependency"
        );
        // A decimal is not a sentence end.
        assert_eq!(
            first_sentence("Serves v1.0 of the protocol. Then more."),
            "Serves v1.0 of the protocol"
        );
    }

    #[test]
    fn the_cache_round_trips_and_a_corrupt_cache_is_a_miss() {
        let t = corpus();
        let dir = TempDir::new().unwrap();
        let cache = dir.path().join("tree.idx");
        let built = RepoTree::build(&cfg(t.path()));
        assert!(built.save_to(&cache).expect("save") > 0);
        let loaded = RepoTree::load_from(&cache, 0).expect("cache miss on a fresh write");
        let q = "zero dependency parquet reader and writer";
        assert_eq!(
            built
                .search(q, 3, 8)
                .iter()
                .map(|h| h.path.clone())
                .collect::<Vec<_>>(),
            loaded
                .search(q, 3, 8)
                .iter()
                .map(|h| h.path.clone())
                .collect::<Vec<_>>(),
            "a warm tree ranked differently from the cold one"
        );
        let bad = dir.path().join("bad.idx");
        std::fs::write(&bad, b"not a tree").unwrap();
        assert!(RepoTree::load_from(&bad, 0).is_none());
        assert!(RepoTree::load_from(&dir.path().join("absent.idx"), 0).is_none());
    }

    #[test]
    fn empty_query_and_zero_k_return_nothing() {
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        assert!(tree.search("parquet", 0, 8).is_empty());
        assert!(tree.search("  ", 3, 8).is_empty());
    }

    #[test]
    fn one_hit_per_file() {
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let hits = tree.search("parquet columnar file format toolkit", 3, 8);
        let mut paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        let before = paths.len();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(
            paths.len(),
            before,
            "the same file occupied two answer slots"
        );
    }

    // ── the lexical arm's own negative controls ────────────────────────────────────────────────

    /// The corpus for the arm's controls: one repo whose *manifest* says what it is for,
    /// and one larger repo that mentions the same word twice in the middle of a document.
    fn lex_corpus() -> TempDir {
        let t = TempDir::new().unwrap();
        let mk = |dir: &str, readme: &str, cargo: Option<&str>| {
            let d = t.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("README.md"), readme).unwrap();
            if let Some(c) = cargo {
                std::fs::write(d.join("Cargo.toml"), c).unwrap();
            }
        };
        // The home: its description is a statement of purpose.
        mk(
            "aaa-telemetry",
            "# aaa-telemetry\n\nTraces, metrics and logs.\n",
            Some("[package]\nname = \"caretaker\"\ndescription = \"Maintenance control plane that verifies a worker completion claim against signed evidence\"\n"),
        );
        // The decoy: it says the word twice, but only in prose, and only deep inside.
        mk(
            "zzz-monorepo",
            "# zzz-monorepo\n\nA large workspace.\n\n## Operations\n\nWe store the signed evidence for every job.\n\n## Later\n\nThe claim is verified nightly.\n",
            None,
        );
        t
    }

    /// **The control that goes red if the lexical boost is removed.** Zeroing the field
    /// weights is exactly the round-1 tree: BM25 over summaries, where the decoy's two
    /// prose mentions beat the home's one manifest sentence.
    #[test]
    fn a_crate_description_outranks_a_prose_mention() {
        let t = lex_corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let q = "verify a worker completion claim with signed evidence";
        let top = tree.search(q, 1, 8);
        assert_eq!(top.len(), 1);
        assert_eq!(
            top[0].repo, "aaa-telemetry",
            "the repo whose Cargo description is about the query lost to the repo that \
             merely mentions its words in prose"
        );
        assert!(
            top[0].lex_score > 0.0,
            "the winner arrived with no lexical evidence, so this test is not testing the arm"
        );
        // And the arm on its own must rank the manifest description *strictly* above the
        // prose mention. The strict comparison is the control: zero the field weights, or
        // drop the arm from `rerank` altogether, and the decoy takes the slot and this
        // goes red. (`coverage_score` returns 0.0 rather than 0/0, so a zeroed
        // configuration empties the arm instead of scoring every card 1.0.)
        let arm = tree.lex_score(q);
        assert!(
            arm.len() >= 2,
            "the arm scored fewer than two repos, so it cannot be ranking them: {arm:?}"
        );
        assert_eq!(
            arm[0].0, "aaa-telemetry",
            "the lexical arm alone does not rank the manifest description first: {arm:?}"
        );
        assert!(
            arm[0].1 > arm[1].1,
            "the manifest description tied with the prose mention instead of beating it: \
             {arm:?}"
        );
    }

    /// **Negative control #1 for W49 round 3: prose is not a statement of purpose.**
    ///
    /// `zzz-sections` has no manifest prose at all; it has five README sections, and each
    /// one repeats the whole query. Under the old rule — every card a card — those five
    /// cards are five full-weight answers and the repo's `crate_term` reaches
    /// `1.0 + 0.30 + 0.15 = 1.45` against `aaa-verify`'s single manifest card at `1.0`, so
    /// the long README wins. Set [`W_SECTION_SCALE`] back to `1.0` and this test goes red:
    /// the first hit is `zzz-sections`, not `aaa-verify`.
    #[test]
    fn a_long_readme_does_not_outrank_a_manifest_that_says_what_it_is_for() {
        let t = TempDir::new().unwrap();
        let home = t.path().join("aaa-verify");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("README.md"), "# aaa-verify\n\nChecks.\n").unwrap();
        std::fs::write(
            home.join("Cargo.toml"),
            "[package]\nname = \"aaa-verify\"\ndescription = \"Verifies a worker completion\"\n",
        )
        .unwrap();
        // The decoy: a crate with NO description of its own, and a long document that
        // repeats the whole query in every section. Five sections, five full-weight
        // answers, and `crate_term` sums three of them.
        let decoy = t.path().join("zzz-sections");
        let inner = decoy.join("crates").join("one");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(
            decoy.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/one\"]\n",
        )
        .unwrap();
        std::fs::write(
            inner.join("Cargo.toml"),
            "[package]\nname = \"one\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        let mut readme = String::from("# one\n\nA long document.\n");
        for (i, part) in [
            "verifies a worker completion claim",
            "the worker verifies the claim",
            "completion is recorded",
        ]
        .iter()
        .enumerate()
        {
            readme.push_str(&format!("\n## Part {i}\n\n{part}.\n"));
        }
        std::fs::write(inner.join("README.md"), readme).unwrap();

        let tree = RepoTree::build(&cfg(t.path()));
        let q = "verify a worker completion claim";
        // Asserted on the arm, not on the fused result: the walk contributes to the fused
        // score and would mask a regression here behind a different repo's node hit.
        let arm = tree.lex_score(q);
        assert!(
            arm.len() >= 2,
            "the arm scored fewer than two repos, so it cannot be ranking them: {arm:?}"
        );
        assert_eq!(
            arm[0].0, "aaa-verify",
            "a long document that repeats the query in three sections outranked the one \
             manifest that says what the crate is for: {arm:?}"
        );
        assert!(
            arm[0].1 > arm[1].1,
            "the arm did not separate them strictly, so this test proves nothing: {arm:?}"
        );
    }

    /// **Negative control #2 for W49 round 3: a repo's lead is its own README.**
    ///
    /// A repo with no README has no opening prose, so its `lead` field must be empty. Under
    /// the old rule the lead fell back to the repo node's summary, which for a repo with no
    /// README *is* its crate descriptions — so a crate description was counted twice, once
    /// as a manifest claim and again as the repo's own statement of purpose. The control:
    /// put back the fallback and `quorum` reappears in `lead` while the repo has no README
    /// anywhere on disk.
    #[test]
    fn a_repo_with_no_readme_has_no_lead_of_its_own() {
        let t = TempDir::new().unwrap();
        let d = t.path().join("aaa-quorum");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("Cargo.toml"),
            "[package]\nname = \"aaa-quorum\"\ndescription = \"Quorum consensus for the quorum ledger.\"\n",
        )
        .unwrap();
        assert!(
            !d.join("README.md").exists(),
            "the fixture is wrong: this test is about a repo with no README"
        );
        let tree = RepoTree::build(&cfg(t.path()));
        let card = tree
            .cards()
            .iter()
            .find(|c| c.repo == "aaa-quorum")
            .expect("no card for the fixture repo");
        assert!(
            !card.lead_tokens().iter().any(|w| w == "quorum"),
            "the repo lead borrowed a crate description: {:?}",
            card.lead_tokens()
        );
        // The text is not lost: it is still reachable, once, through the crate's own card.
        assert!(
            tree.lex_score("quorum ledger")[0..1]
                .iter()
                .any(|(r, s)| r == "aaa-quorum" && *s > 0.0),
            "emptying the lead also emptied the repo from the arm"
        );
    }

    #[test]
    fn a_search_reports_the_lexical_score_it_ranked_on() {
        // If `rerank` ever stops consulting the arm, every hit comes back with
        // `lex_score == 0` and this goes red — the wire shape would still look right.
        let t = lex_corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let hits = tree.search(
            "verify a worker completion claim with signed evidence",
            3,
            8,
        );
        assert!(!hits.is_empty());
        assert!(
            hits[0].lex_score > 0.0,
            "the winning hit carries no lexical evidence: {:?}",
            hits[0]
        );
        assert!(
            hits.iter().all(|h| h.score >= h.walk_score / 1e9),
            "a fused score lost its walk term"
        );
    }

    #[test]
    fn word_boundaries_survive_a_prefix() {
        // `claim` matches `completion claim` and not `reclaim`: the tokens are runs of
        // alphanumerics, so there is no substring match anywhere in the arm.
        let toks = lex_tokens("completion claim reclaim claimed");
        assert_eq!(toks, vec!["completion", "claim", "reclaim", "claimed"]);
        assert_ne!(fnv1a("claim"), fnv1a("reclaim"));
        assert_eq!(
            stem_key("claim"),
            fnv1a("claim"),
            "short tokens are their own stem"
        );
        assert_ne!(stem_key("reclaim"), stem_key("claim"));
    }

    #[test]
    fn a_stem_reaches_an_inflection_the_exact_token_misses() {
        // `verify` never appears in caretaker's crate list; `verification` does. The stem
        // key is what connects them, which is why W_*_EXACT and STEM_FACTOR are separate.
        assert_eq!(stem_key("verify"), stem_key("verification"));
        let t = lex_corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let scored = tree.lex_score("verify");
        assert!(
            scored.first().is_some_and(|(r, _)| r == "aaa-telemetry"),
            "the stem did not carry verify -> verification: {scored:?}"
        );
    }

    #[test]
    fn a_repo_with_no_query_words_scores_nothing() {
        let t = lex_corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        assert!(
            tree.lex_score("kubernetes helm release rollout").is_empty()
                || !tree
                    .lex_score("kubernetes helm release rollout")
                    .iter()
                    .any(|(r, _)| r == "aaa-telemetry"),
            "a repo claimed vocabulary it does not have"
        );
    }

    #[test]
    fn one_answer_per_repo() {
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let hits = tree.search("parquet columnar file format toolkit", 3, 8);
        let mut repos: Vec<&str> = hits.iter().map(|h| h.repo.as_str()).collect();
        let before = repos.len();
        repos.sort_unstable();
        repos.dedup();
        assert_eq!(repos.len(), before, "one repo occupied two answer slots");
    }

    #[test]
    fn every_returned_hit_carries_a_snippet() {
        // Snippets moved after the truncation so the fusion pool of 64 does not cost 64
        // file reads; a hit that comes back without one is a hit nobody can read.
        let t = corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        for h in tree.search("parquet columnar file format toolkit", 3, 8) {
            assert!(
                !h.snippet.is_empty(),
                "{} came back with no snippet",
                h.path
            );
        }
    }

    #[test]
    fn the_cache_round_trip_keeps_the_lexical_arm() {
        // The cards are derived from the tree, so a warm start must score identically to
        // a cold one — this is the assertion that lets the cache format stay untouched.
        let t = lex_corpus();
        let tree = RepoTree::build(&cfg(t.path()));
        let path = t.path().join("tree.idxt");
        tree.save_to(&path).unwrap();
        let warm = RepoTree::load_from(&path, 0).expect("cache round trip");
        let q = "verify a worker completion claim with signed evidence";
        assert_eq!(tree.lex_score(q), warm.lex_score(q));
        assert_eq!(
            tree.search(q, 3, 8)
                .iter()
                .map(|h| h.repo.clone())
                .collect::<Vec<_>>(),
            warm.search(q, 3, 8)
                .iter()
                .map(|h| h.repo.clone())
                .collect::<Vec<_>>()
        );
    }
}
