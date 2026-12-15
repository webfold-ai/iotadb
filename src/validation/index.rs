//! The search-index view: a shard's term directory, posting pack and sealed account, read
//! through the lake's own addresses.
//!
//! This is what the owner's "also for our search index" means: the same expectation vocabulary
//! checks the index the search benchmarks run against. The view holds no second index — every
//! number comes from the term directory's top chunk, the bucket chunks it names, the `LXS3`
//! segments it points at, and the lake's posting face.

use crate::corpus_ingest::{post_pack_ref, term_dir_ref};
use crate::lex_bm25::LexBm25Segment;
use crate::ontology_manifest::{self, OntologyManifest, SealedFace};
use crate::posting_pack::PackDirectory;
use crate::term_dir::{term_key, Bucket, TermDirectory};
use crate::{IndexKind, Lorelake};

/// A shard's index, as the validation expectations read it.
#[derive(Clone, Debug)]
pub struct IndexView {
    /// The shard ref.
    pub shard: String,
    /// The shard's current head version.
    pub head: String,
    /// The term directory bound to (or stale against) that head.
    pub directory: TermDirectory,
    /// The bucket chunks, in the directory's own bucket order (empty for a term-less bucket).
    pub bucket_bytes: Vec<Vec<u8>>,
    /// Whether each segment the directory names is present and opens as an `LXS3` segment.
    pub segment_present: Vec<bool>,
    /// The posting pack's version, when one exists.
    pub pack_head: Option<String>,
    /// Whether the posting pack's directory is bound to the shard head.
    pub pack_bound_to_head: bool,
    /// The term directory version: the last-sealed generation of the address book.
    pub sealed_generation: String,
    /// The sealed ontology account, when a seal produced one.
    pub manifest: Option<OntologyManifest>,
    /// The account recomputed from the lake's faces and refs at read time.
    pub recomputed: Option<OntologyManifest>,
}

impl IndexView {
    /// Read a shard's index view from the lake. `None` when the shard or its term directory is
    /// absent, or the directory chunk cannot be read or parsed.
    #[must_use]
    pub fn from_lake(lake: &Lorelake, shard_ref: &str) -> Option<Self> {
        let head = lake.resolve_ref(shard_ref)?;
        let dir_head = lake.resolve_ref(&term_dir_ref(shard_ref))?;
        let version = lake.get_version(&dir_head)?.clone();
        let top_hash = version
            .toc
            .iter()
            .find(|s| s.kind == IndexKind::TermDir)?
            .hash
            .clone();
        let mut top = Vec::new();
        if !lake.read_chunk_into(&top_hash, &mut top) {
            return None;
        }
        let directory = TermDirectory::from_bytes(&top)?;
        let read = |hash: &str| -> Vec<u8> {
            let mut bytes = Vec::new();
            if hash.is_empty() || !lake.read_chunk_into(hash, &mut bytes) {
                return Vec::new();
            }
            bytes
        };
        // The bucket bytes are addressed the way the search path addresses them: bucket `i` is
        // TOC entry `1 + i` (corpus_ingest's term lookup), the top being entry 0. The top also
        // carries its own bucket table, and it is a second copy of the same addresses -- the
        // deployed Tier-1 tops carry it EMPTY while the TOC holds every bucket chunk, so
        // reading only the top's table would make the validation blind to a directory the
        // search path reads fine. Prefer the TOC position, fall back to the top's table for a
        // version whose TOC holds only the top.
        let bucket_bytes: Vec<Vec<u8>> = (0..directory.bucket_count as usize)
            .map(|i| {
                let from_toc = version.toc.get(1 + i).map(|s| s.hash.clone());
                let from_top = directory.buckets.get(i).filter(|h| !h.is_empty()).cloned();
                read(&from_toc.or(from_top).unwrap_or_default())
            })
            .collect();
        let segment_present: Vec<bool> = directory
            .segments
            .iter()
            .map(|s| {
                let bytes = read(&s.hash);
                !bytes.is_empty() && LexBm25Segment::open(&bytes).is_some()
            })
            .collect();
        let pack_head = lake.resolve_ref(&post_pack_ref(shard_ref));
        let pack_bound_to_head = pack_head
            .as_deref()
            .and_then(|h| lake.get_version(h))
            .and_then(|v| v.toc.iter().find(|s| s.kind == IndexKind::PostPack))
            .map(|seg| {
                let bytes = read(&seg.hash);
                PackDirectory::from_bytes(&bytes).is_some_and(|d| d.head == head)
            })
            .unwrap_or(false);
        Some(IndexView {
            shard: shard_ref.to_string(),
            head,
            directory,
            bucket_bytes,
            segment_present,
            pack_head,
            pack_bound_to_head,
            sealed_generation: dir_head,
            manifest: None,
            recomputed: account(lake),
        })
    }

    /// Attach the sealed account the seal wrote.
    #[must_use]
    pub fn with_manifest(mut self, manifest: OntologyManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    /// The document frequency of `term`, when the directory holds it.
    #[must_use]
    pub fn term_df(&self, term: &str) -> Option<u64> {
        let key = term_key(term);
        let ordinal = self.directory.bucket_of(&key);
        let bucket = Bucket::from_bytes(self.bucket_bytes.get(ordinal)?)?;
        bucket.lookup(&key).map(|(df, _)| df)
    }

    /// The segment table's own document and token totals.
    #[must_use]
    pub fn segment_totals(&self) -> (u64, u64) {
        self.directory
            .segments
            .iter()
            .fold((0, 0), |(docs, tokens), s| {
                (docs + s.n_docs, tokens + s.total_tokens)
            })
    }

    /// How many of the directory's segment chunks are missing or do not open.
    #[must_use]
    pub fn missing_segments(&self) -> usize {
        self.segment_present
            .iter()
            .filter(|present| !**present)
            .count()
    }

    /// How many bucket entries point at a segment ordinal the directory's table does not have.
    #[must_use]
    pub fn bad_bucket_ordinals(&self) -> usize {
        let n = self.directory.segments.len() as u32;
        let mut bad = 0usize;
        for bytes in &self.bucket_bytes {
            let Some(bucket) = Bucket::from_bytes(bytes) else {
                continue;
            };
            for (_, _, ordinals) in &bucket.entries {
                bad += ordinals.iter().filter(|o| **o >= n).count();
            }
        }
        bad
    }

    /// Whether the address book and the posting pack are bound to the shard's current head.
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        self.directory.head == self.head && (self.pack_head.is_none() || self.pack_bound_to_head)
    }

    /// The account recomputed from the store's faces at read time.
    #[must_use]
    pub fn recomputed_manifest(&self) -> Option<&OntologyManifest> {
        self.recomputed.as_ref()
    }
}

/// The sealed account of a lake's faces and refs, computed exactly as [`crate::seal_to_dir`]
/// computes it.
#[must_use]
pub fn account(lake: &Lorelake) -> Option<OntologyManifest> {
    let faces: Vec<SealedFace> = vec![
        ontology_manifest::seal_face(
            "rows",
            lake.rows
                .iter()
                .map(|((kind, id), hash)| ontology_manifest::row_line(kind, id, hash))
                .collect(),
        ),
        ontology_manifest::seal_face(
            "edges",
            lake.edges
                .iter()
                .map(|((from, to), rel)| ontology_manifest::edge_line(from, to, rel))
                .collect(),
        ),
        ontology_manifest::seal_face(
            "posting",
            lake.posting
                .iter()
                .map(|(k, v)| ontology_manifest::posting_line(k, v))
                .collect(),
        ),
        ontology_manifest::seal_face(
            "counts",
            lake.counts
                .iter()
                .map(|((dim, key), stat)| ontology_manifest::count_line(dim, key, stat))
                .collect(),
        ),
        ontology_manifest::seal_face_ordered(
            "log",
            lake.log
                .as_slice()
                .iter()
                .map(ontology_manifest::event_line)
                .collect(),
        ),
    ];
    let mut corpus = Vec::new();
    for name in lake.list_refs() {
        corpus.push((name.clone(), lake.resolve_ref(&name)?));
    }
    Some(ontology_manifest::manifest_of(&faces, &corpus))
}
