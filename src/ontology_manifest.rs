//! The ontology manifest — the source of truth for what a sealed ontology holds.
//!
//! A lake seals its bulk (chunks) and its index (`manifests`, `refs`, `notes`) and its ontology
//! faces (`rows`, `edges`, `posting`, `counts`, `log`) as plain files. That is enough to *read*
//! the lake back, and not enough to *know* what was read: a directory whose `manifests` file is
//! empty is indistinguishable from a directory whose seal was interrupted halfway, and a reader
//! that cannot tell those two apart will happily serve half a lake as if it were whole.
//!
//! The manifest is the account the seal leaves of itself. It says:
//!
//! * **which corpus version it was sealed from** — the refs the ontology was built against, so a
//!   reader can tell a stale ontology from a current one;
//! * **what each face holds** — the entry count and the content digest of every face that holds
//!   something, so completeness is tracked at the granularity the ontology is updated at (a row,
//!   an edge, a count), not at the granularity of the lake;
//! * **which version of the manifest it is** — the manifest's own content is a chunk of the lake
//!   and the version that names it is committed to the lake's `manifests` index, so the manifest
//!   is immutable and content-addressed like every other object in the lake.
//!
//! ## The shape, and why
//!
//! The reference is Exa's recorded design of their in-house data framework
//! (`https://exa.ai/blog/exa-d`, Hubert Yuan and Nitya Sridhar, 13 January 2026 — Apache-2.0; read
//! it for the design, never copy code). Three of its properties apply here:
//!
//! 1. *A manifest is the source of truth, and committing it is atomic.* Ours is a file next to
//!    the index, written through the same stage-then-rename path every other index file uses, and
//!    its version is committed to the `manifests` index in the same seal. A reader that finds a
//!    manifest naming a version the lake does not hold refuses the lake rather than guessing.
//! 2. *Completeness is tracked at the granularity you update.* Their fragments carry partial
//!    schemas, so there is no auxiliary validity table. Ours is the per-face record: each face
//!    that holds something is claimed with its count and its digest, so a partial build is a
//!    prefix that names itself, never a corrupt whole that hides.
//! 3. *The plan is a diff.* The manifest is what a build compares against to know what is left to
//!    do: the faces it claims, their counts, and the corpus version it was cut from.
//!
//! ## The encoding
//!
//! Tab-separated, like every other index file in this crate — no `serde_json`, no second
//! serialization path. The manifest's *content* is the chunk the version names; the file carries
//! one extra first line, `version\t<hash>`, so a reader can name the version without hashing
//! anything. Everything after that line is the content, byte for byte, so the reader can hash it
//! and check it against the version.

use std::io;
use std::path::Path;

use wirefold::codec::syntax::AsTerm as _;
use wirefold::crypto::{blake3, to_hex};

use crate::{CountStat, OntologyEvent, Relationship, Version};

/// The manifest file's name inside a sealed lake directory.
pub const MANIFEST_FILE: &str = "ontology-manifest";

/// One face of the ontology, as the manifest records it.
///
/// The record is per face, and the digest is over the face's *entries* — so a change to one row
/// changes the `rows` face's digest and nothing else's. That is the granularity the ontology is
/// updated at, and the granularity at which completeness is therefore tracked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaceRecord {
    /// The face's name: `rows`, `edges`, `posting`, `counts` or `log`.
    pub face: String,
    /// How many entries the face holds.
    pub count: usize,
    /// The digest over the face's entries — order-free, so the same entries hash the same
    /// however the underlying table happens to iterate.
    pub digest: String,
}

/// The ontology manifest: what a sealed ontology holds, and the corpus it was sealed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OntologyManifest {
    /// The digest over every claimed face: the ontology state's identity.
    pub state: String,
    /// The corpus the ontology was sealed from: the lake's refs, each with the version it is at.
    /// Sorted by name, so the manifest of a given state is the same bytes however the refs
    /// happen to be laid out.
    pub corpus: Vec<(String, String)>,
    /// The claimed faces: one record per face that holds something.
    pub faces: Vec<FaceRecord>,
}

impl OntologyManifest {
    /// Whether the manifest claims any face at all — a lake with no ontology in it.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// The record for one face, when the manifest claims it.
    #[must_use]
    pub fn face(&self, name: &str) -> Option<&FaceRecord> {
        self.faces.iter().find(|f| f.face == name)
    }

    /// The manifest's canonical text — the content the version names, byte for byte.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("state\t{}\n", self.state));
        for (name, version) in &self.corpus {
            out.push_str(&format!("corpus\t{}\t{}\n", crate::esc(name), version));
        }
        for f in &self.faces {
            out.push_str(&format!("face\t{}\t{}\t{}\n", f.face, f.count, f.digest));
        }
        out
    }

    /// Parse a manifest's canonical text. A line this code wrote and cannot read is
    /// `InvalidData`: skipping it would let the next seal rewrite the file without it, turning one
    /// unreadable line into a permanent loss.
    ///
    /// # Errors
    ///
    /// The text is not a manifest.
    pub fn decode(text: &str) -> io::Result<Self> {
        let mut state = None;
        let mut corpus: Vec<(String, String)> = Vec::new();
        let mut faces: Vec<FaceRecord> = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["state", s] => state = Some((*s).to_string()),
                ["corpus", name, version] => {
                    corpus.push(((*name).to_string(), (*version).to_string()))
                }
                ["face", name, count, digest] => {
                    let Ok(count) = count.parse::<usize>() else {
                        return Err(manifest_error(n, "a face count is not a number"));
                    };
                    faces.push(FaceRecord {
                        face: (*name).to_string(),
                        count,
                        digest: (*digest).to_string(),
                    });
                }
                _ => return Err(manifest_error(n, "not a manifest line")),
            }
        }
        let Some(state) = state else {
            return Err(manifest_error(0, "the manifest has no state line"));
        };
        Ok(Self {
            state,
            corpus,
            faces,
        })
    }
}

fn manifest_error(line_no: usize, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{MANIFEST_FILE}:{}: {what}", line_no + 1),
    )
}

/// The digest over a set of lines: sorted, then hashed. Order-free, so a table's arbitrary
/// iteration order does not change the digest.
fn digest_of(lines: &[String]) -> String {
    let mut sorted: Vec<&str> = lines.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut buf = Vec::new();
    for l in sorted {
        buf.extend_from_slice(l.as_bytes());
        buf.push(b'\n');
    }
    to_hex(&blake3(&buf))
}

/// The digest over an ORDERED sequence of lines — the event log is history, and its order is
/// part of what it says.
fn digest_of_ordered(lines: &[String]) -> String {
    let mut buf = Vec::new();
    for l in lines {
        buf.extend_from_slice(l.as_bytes());
        buf.push(b'\n');
    }
    to_hex(&blake3(&buf))
}

/// One face, sealed: how many entries it holds, what they hash to, and the file's text.
///
/// The text is written in the sorted order, so the same lake seals to the same bytes — the
/// property that makes a re-seal free (the chunk store dedupes by content) and a diff readable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedFace {
    /// The face's name: `rows`, `edges`, `posting`, `counts` or `log`.
    pub face: String,
    /// How many entries the face holds.
    pub count: usize,
    /// The digest over the face's entries.
    pub digest: String,
    /// The face's file content, one entry per line.
    pub text: String,
}

/// Seal one face whose order does not matter: the lines are sorted, digested and rendered.
#[must_use]
pub fn seal_face(face: &str, mut lines: Vec<String>) -> SealedFace {
    lines.sort();
    let digest = digest_of(&lines);
    let text = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    SealedFace {
        face: face.to_string(),
        count: lines.len(),
        digest,
        text,
    }
}

/// Seal one face whose order does matter — the event log.
#[must_use]
pub fn seal_face_ordered(face: &str, lines: Vec<String>) -> SealedFace {
    let digest = digest_of_ordered(&lines);
    let text = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    SealedFace {
        face: face.to_string(),
        count: lines.len(),
        digest,
        text,
    }
}

/// The canonical line of one row: `kind\tid\tchunk-hash`.
#[must_use]
pub fn row_line(kind: &str, id: &str, hash: &str) -> String {
    format!("{}\t{}\t{}", crate::esc(kind), crate::esc(id), hash)
}

/// The canonical line of one edge: `from\tto\t<the relationship as a term>`.
#[must_use]
pub fn edge_line(from: &str, to: &str, rel: &Relationship) -> String {
    format!(
        "{}\t{}\t{}",
        crate::esc(from),
        crate::esc(to),
        crate::esc(&crate::encode_term(&rel.to_term()))
    )
}

/// The canonical line of one posting: `key\tvalue`.
#[must_use]
pub fn posting_line(key: &str, value: &str) -> String {
    format!("{}\t{}", crate::esc(key), crate::esc(value))
}

/// The canonical line of one count: `dimension\tkey\t<sum bits>\t<sum-of-squares bits>\tn`.
#[must_use]
pub fn count_line(dim: &str, key: &str, stat: &CountStat) -> String {
    format!(
        "{}\t{}\t{:016x}\t{:016x}\t{}",
        crate::esc(dim),
        crate::esc(key),
        stat.sum.to_bits(),
        stat.sum_sq.to_bits(),
        stat.n
    )
}

/// The canonical line of one event.
#[must_use]
pub fn event_line(event: &OntologyEvent) -> String {
    crate::esc(&crate::encode_term(&event.to_term()))
}

/// The manifest of the faces a seal leaves on disk.
///
/// The faces are the EFFECTIVE ones — the lake's where the lake holds something (the seal's
/// memory-is-authoritative rule for the four content faces), the directory's where it holds
/// nothing (a chunk-only lake must not erase another writer's ontology). An empty face is not
/// claimed: there is nothing to say about it.
#[must_use]
pub fn manifest_of(faces: &[SealedFace], corpus: &[(String, String)]) -> OntologyManifest {
    let mut records: Vec<FaceRecord> = faces
        .iter()
        .filter(|f| f.count > 0)
        .map(|f| FaceRecord {
            face: f.face.clone(),
            count: f.count,
            digest: f.digest.clone(),
        })
        .collect();
    records.sort_by(|a, b| a.face.cmp(&b.face));
    let state = digest_of(
        &records
            .iter()
            .map(|r| format!("{}\t{}\t{}", r.face, r.count, r.digest))
            .collect::<Vec<_>>(),
    );
    let mut corpus: Vec<(String, String)> = corpus.to_vec();
    corpus.sort_by(|a, b| a.0.cmp(&b.0));
    OntologyManifest {
        state,
        corpus,
        faces: records,
    }
}

/// The version a manifest is committed as.
///
/// The manifest's content IS a chunk of the lake, and the version names it — so the manifest is
/// content-addressed like every other object, and the `manifests` index entry that names it is
/// the commit. The version has no parents: it is a marker of a state, not a step in the lake's
/// document history, and a marker with a parent would make its identity depend on when it was
/// written rather than on what it says.
#[must_use]
pub fn version_of(content: &str) -> (String, Version) {
    let chunk_hash = to_hex(&blake3(content.as_bytes()));
    let version = Version {
        chunk_hashes: vec![chunk_hash.clone()],
        parents: Vec::new(),
        total_bytes: content.len(),
        toc: Vec::new(),
    };
    (chunk_hash, version)
}

/// The manifest a seal committed: the version it was committed as, the chunk that holds its
/// content, and the content itself.
///
/// The report carries it so a caller (and the property checker) can name the objects the seal
/// added to the directory, instead of guessing which entries in the reopened lake came from the
/// seal and which came from the lake.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommittedManifest {
    /// The version's hash — the key it has in the lake's `manifests` index.
    pub hash: String,
    /// The hash of the chunk that holds the manifest's content.
    pub chunk: String,
    /// The manifest's content, byte for byte.
    pub content: String,
}

impl CommittedManifest {
    /// The `manifests` line this manifest adds to a reopened lake's table dump.
    #[must_use]
    pub fn manifests_line(&self) -> String {
        let (_, version) = version_of(&self.content);
        crate::version_table_line(&self.hash, &version)
    }

    /// The `chunks` line this manifest's chunk adds to a reopened lake's table dump.
    #[must_use]
    pub fn chunks_line(&self) -> String {
        crate::chunk_table_line(&self.chunk, true)
    }
}

/// Read a manifest file: the version it names, and its content.
///
/// # Errors
///
/// The file cannot be read, or its first line is not a version line.
pub fn read_file(dir: &Path) -> io::Result<Option<(String, String)>> {
    let path = dir.join(MANIFEST_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    let Some((first, rest)) = text.split_once('\n') else {
        return Err(manifest_error(0, "the manifest file has no version line"));
    };
    let Some(version) = first.strip_prefix("version\t") else {
        return Err(manifest_error(
            0,
            "the manifest file does not start with a version line",
        ));
    };
    if version.is_empty() {
        return Err(manifest_error(0, "the manifest file names no version"));
    }
    Ok(Some((version.to_string(), rest.to_string())))
}

/// The manifest file's text: the version line, then the content, byte for byte.
#[must_use]
pub fn file_text(version: &str, content: &str) -> String {
    format!("version\t{version}\n{content}")
}
