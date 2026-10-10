# Citation contract — exact and verifiable

## What this is

`memoryfold::citation` grounds a quote by **exact bytes**. The competitor this
replaces grounds a quote by *fuzzy substring match*: it asks a model for a
quote, then finds something close enough in the document and cites that. The
quote and the document can therefore disagree, and nothing in the citation
tells you.

Here a `Citation` carries:

| field | meaning |
|---|---|
| `source_id` | which document this is (the `source_id` of a `MemoryRecord`, or a loader's own coordinate) |
| `archive` | optional `ArchiveRef { warc_file, record_id, offset, length, payload_digest }` — exactly what `webfold_capture` returns |
| `heading_path` | the section headings from the document root down to the quoted section |
| `page_range` | inclusive 1-based page span, when the document carries `<!-- page N -->` markers |
| `byte_range` | byte range into the source text |
| `quote` | the quoted text |
| `quote_sha` | hex digest of the quote, so a citation can be checked without the document in hand |

## The guarantee

`citation::verify(&citation, doc_text)` returns `Ok(())` only if **all** of
these hold. It is not a similarity score; there is no threshold and no tolerance.

1. `byte_range` is within bounds of `doc_text`, and both ends are **char
   boundaries** (a range that starts mid-`é` is rejected, not rounded).
2. `doc_text[byte_range.0..byte_range.1]` is **byte-for-byte identical** to
   `quote`.
3. `quote_sha` equals the digest of those bytes.
4. The stated `page_range` agrees with the document's own `<!-- page N -->`
   markers for that byte range.

Anything else is an error, and the error names which check failed:
`RangeOutOfBounds`, `NotCharBoundary`, `TextMismatch`, `DigestMismatch`,
`PageRangeMismatch`.

**The consequence:** if a citation verifies, the quote is in the document,
verbatim, at the stated offset. If the document is edited — even by one
character inside the quoted span — `verify` fails. There is no way to ship a
citation that quietly drifted from its source.

## How citations are produced

Two entry points, both deterministic, neither calling a model:

- `cite_from_tree_hit(&DocTree, &TreeHit, &SourceInfo, quote_range)` — from a
  document tree. `quote_range` is **relative to the section**; the citation
  stores the **absolute** range into the whole document. The tree's
  `heading_path` and the section's page range are carried through.
- `cite_range(doc_text, &SourceInfo, byte_range, heading_path)` — for a source
  with no tree.

The page range is derived from the **quote's own bytes**, not copied from the
section that contains it. This is deliberate: a section's byte range runs up to
the next section's heading line, so it includes the `<!-- page N -->` line that
opens the next page. A whole-section quote genuinely spans into that page and
the citation says so; a sentence quote says `2..2`. Copying the section's span
would produce a citation that `verify` — correctly — rejects.

## Where the coordinates come from

The answer is an **extractive span**, never a paraphrase, so it can be cited
without re-finding it:

- `qa::answer_span(question, hits, store)` — sentence span inside a memory
  record, plus the record id.
- `qa::answer_span_in_passage(question, passage)` — sentence span inside a
  retrieved section.
- `spanscore::answer_scored_span(...)` — same, for the ridge-scored reader.

In all three, slicing the source by the returned `byte_range` yields exactly
the answer. `qa::answer` and `spanscore::answer_scored` are the same reads with
the coordinates dropped; their signatures are unchanged.

Provenance does not need a second lookup: `Hit` carries `source_id` and
`metadata` copied from the record at ranking time, so an ask endpoint can name a
hit's origin without calling `store.record(hit.id)` on the hot path.

## What this does not do

- It does not check the quote against the **archive**: `ArchiveRef.payload_digest`
  is carried and serialised, but `verify` cannot confirm it without the captured
  payload. A verifier holding the WARC record should check the digest there.
- It does not judge whether the quote is a *good* answer — only that it is a
  real one. Support and relevance are the answerer's business.
- It does not handle re-flowed documents (a re-paginated PDF moves bytes). A
  page range is only meaningful against the exact text it was made from.

## Status

Implemented and tested (`cargo test --lib citation` — 12 tests, including an
end-to-end pass over both the memory path and the document path, and the
single-edited-character rejection that is the whole point). See also
`tests/doctree_citation.rs`, which exercises the public API the way a
downstream ask endpoint would.