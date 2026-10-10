# G16 — sangdb snapshot durability

Branch `yokoszn/g16-snapshot-durability`, from `origin/main` @ `519738f`. Every build and test ran on
the build box via `box-run`; nothing was compiled locally.

## What was wrong (and how it was shown, before any fix)

`write_atomic` (`lib.rs`), `VectorCollection::save_to` (`vector.rs`) and `seal_to_dir_local`
(`s3_loop.rs`) wrote a temp file and renamed it with no `fsync` of the file and none of the
directory. `seal_to_dir` wrote chunks with a bare `std::fs::write`, and `path.exists()` then
trusted a torn chunk forever. `seal_to_dir` also sealed no `rows`, `edges`, `posting`, `counts`
or `log`.

The page cache hides all of this on a live machine, so the syscall order was made observable
(commit 1, a behaviour-identical `FsOps` seam) and each writer was replayed into adversarial crash
images (commit 2, **red on commit 1**):

| writer | red result on the unfixed code |
|---|---|
| `write_file_durable` (the `write_atomic` / `save_to` path) | **A:** `snap.bin` is **0 bytes** once the rename is visible; **B:** after `Ok`, a power loss leaves the OLD 4096 bytes |
| `VectorCollection::save_to` | A: `c.vec` 0 bytes; B: still the old 129 bytes after `Ok` |
| `seal_to_dir_local` | A: chunk file 0 bytes; B: chunk missing after `Ok`; C: `manifests` visible while a chunk is not yet there |
| `seal_to_dir`, fresh directory and re-seal | A: chunk file 0 bytes; B: chunk missing after `Ok` |
| `seal_then_restart_preserves_every_table` (no crash needed) | `rows (4 lines sealed, 0 after reopen); edges (4, 0); posting (5, 0); counts (4, 0); log (18, 0)` |

## The fix

* `durable_fs::write_file_durable_with(fs, path, bytes)`: temp file in the same directory → `fsync` →
  `rename` → `fsync` the parent directory. Directory-fsync errors propagate. `write_atomic`, `save_to`
  and `seal_to_dir_local` go through it; so do `seal_to_dir`'s chunks, batched to one directory fsync
  per bucket (`write_file_staged` + `sync_dirs`).
* Order inside a seal: chunks and their directories durable → ontology faces → `manifests` / `refs` /
  `notes` (the commit point). Nothing names a chunk before the chunk is durable.
* `seal_to_dir` persists **all five** ontology tables. None is derivable: `rows` is the only
  `(kind,id)→chunk` map; `posting` comes from per-type name fields a reopen cannot know; `counts` are
  fold accumulators (stored as f64 bit patterns); the `log` is history.
  * **Merge rule is not the index files' union.** `apply_edit` removes rows and edges, and a union with
    disk would bring a deleted entry back on the next reopen. So for rows, edges, posting and counts
    **memory is authoritative**; the one guard against a lost update is the empty case — a lake that
    holds nothing in a face leaves the directory's file alone (a chunk-only lake cannot erase another
    writer's ontology). Stated costs: deleting the *last* entry of a face is not persisted, and two
    writers that both hold rows last-write-win (the shared-directory transport guarantee remains for
    chunks / manifests / refs / notes only).
  * The `log` is append-only: never shrunk, never rewritten out from under a longer one
    (`SealReport::log_behind` / `log_diverged`).
  * A face with nothing in it writes no file, so a chunk-only lake still seals to the same four entries
    (an existing test asserts exactly that).
* `load_from_dir` reads the faces back and **fails loudly**: a line of a face file that this code wrote
  and cannot read back is `InvalidData`, not skipped (skipping would let the next seal drop it for
  good). An absent file is an empty face, so a pre-G16 directory still loads. Stranded `*.tmp.*` files
  in chunk buckets are skipped.
* **A codec limit found and handled.** hashtrinity's JSON surface renders `NaN` / `inf` / `-inf` bare
  and then cannot parse them back (probed on the box: those three fail to decode; -0.0, 1e308,
  `f64::MIN_POSITIVE`, quote, backslash, NUL, DEL, an emoji, `</script>`, CR, tab and newline all
  round-trip). Non-finite numbers in edges and events are carried as a NUL-marked string and restored
  on read; the mapping is injective. The row face (`put_row`) has the same pre-existing limit for
  non-finite numbers; it is not changed here.
* `Relationship` now derives `hashtrinity::Term` (edges carry properties; the old one-way
  `relationship_to_term` dropped them).
* **A layout bug found by reading the code**, not by a red test (its reopen check was off in the red
  commit): `seal_to_dir_local` wrote `chunks/<h[..2]>/<h>`, while `load_from_dir` reads `<bucket><name>`
  as the hash, so a lake sealed that way would reload with every manifest dropped. It now uses the
  shared `chunk_path`. It has no callers in this repo; **any external caller of this `pub` function
  gets a different on-disk layout and escaped ref names.**
* `RealFs::sync_file` opens with write access (an fsync on a read-only handle is refused on Windows).

## The checker (one function, real code and mutants)

`tests/snapshot_durability.rs`. The recorder runs the REAL writer on the real directory and journals
every mutation; a crash image is built from any prefix of the journal. The model follows POSIX: data
is durable only after `sync_file`, a create/rename/mkdir only after `sync_dir` of its parent; at a
crash a prefix `q` of the *un-synced* namespace operations may still have reached disk, and un-synced
data is dropped, half-written, or kept. `q = all, Drop` (rename on disk, data not) is the case a
"drop everything un-synced" model cannot see.

Clauses, evaluated on every image, first violation of EACH reported: **A** atomic (old or new, never
torn or empty) · **B** durable after return · **C** commit order (index never visible ahead of what it
names) · **R** the real `load_from_dir` loads the image, each table is old-or-new, every row's chunk
reads back · **D** after `Ok` and a restart, the reloaded lake's dump equals the sealed lake's, table by
table.

| run | distinct crash images | result |
|---|---|---|
| real, `write_file_durable` | 6 | Ok |
| real, `VectorCollection::save_to` | 6 | Ok |
| real, `seal_to_dir_local` (+ reopen) | 56 | Ok |
| real, `seal_to_dir` fresh (+ reopen) | 156 | Ok |
| real, `seal_to_dir` re-seal (+ reopen) | 80 | Ok |

Mutants — the same checker, a `Defect` passed to the real code, run on all five writers:

| mutant | must fail on | observed |
|---|---|---|
| `RenameBeforeFsync` | A | A fires on all 5 |
| `NoFileFsync` | A and B | both fire on all 5 |
| `NoDirFsync` | B **only** (every intermediate image still looks fine) | B fires, A does not, on all 5 |
| one table omitted from `seal_to_dir`: `rows`, `edges`, `posting`, `counts`, `log` | D, naming that table | D names the omitted table, fresh directory |
| `manifests`, `refs`, `notes` omitted | B / D / R | caught |

The fixtures are SYNTHETIC. `new` adds data, overwrites a row (a `RowChanged` event), and **deletes** one
row, one edge, one posting key and one count; every string face carries tab, newline, CR, quote,
backslash, NUL, DEL, an emoji and `</script>`; edge properties carry NaN, ±inf, -0.0, 1e308 and
`MIN_POSITIVE`; all five `OntologyEvent` variants are present.

Other tests: chunk-only lake does not erase on-disk faces; diverged log reported and disk kept;
deleted entries are not resurrected; a malformed face line is `InvalidData`; directory with no ontology
files still loads; stranded temp file is not a chunk; a torn chunk is replaced by the next seal.

A caveat on what a "mutant" is here: the defects are step-level changes (move, drop or skip a syscall
or a file) injected into the real code through `Defect`, the same shape as `g14_open(clock, Mutation)`;
they are not arbitrary source mutations.

**These tests live in `tests/`. CI's visible test line is `cargo test --workspace --lib`, so they do
not run in CI as it stands.**

## Numbers

**Test counts** (same command before and after: `cargo test --quiet --no-fail-fast`, parent crate;
`cargo test -p sangdb-log --quiet` separately):

| | passed | failed | ignored |
|---|---|---|---|
| parent, baseline `519738f` | 544 | 0 | 10 |
| parent, after | **561** | 0 | 11 |
| sangdb-log, baseline | 74 | 0 | 12 |
| sangdb-log, after | 74 | 0 | 12 |

(+17 = the new `snapshot_durability` tests; +1 ignored = the bench.) Clippy reports nothing in the new
files or in the regions of `lib.rs` / `s3_loop.rs` / `vector.rs` / `foundry.rs` touched here; the
existing warnings elsewhere were not changed. rustfmt is clean on the new files only (`lib.rs` is not
rustfmt-clean at baseline and was not reformatted).

**Snapshot write latency**, SYNTHETIC bytes (xorshift), target fs **ext4 on /** (the build box, which
also runs another agent's benchmark, so treat as noisy), 3 runs per cell, interleaved, order alternated:

| size | baseline: write+rename, **no fsync, NOT durable** | durable: fsync file + rename + fsync dir | ratio | quality |
|---|---|---|---|---|
| 1 MB | mean 0.65 ms (0.58–0.69) | mean 3.71 ms (3.31–4.23) | 5.68× | read-back equal, 6/6 |
| 64 MB | mean 43.53 ms (40.27–46.02) | mean 65.92 ms (63.33–69.98) | 1.51× | read-back equal, 6/6 |

(An earlier run of the same bench gave 0.73 / 4.18 ms and 41.55 / 62.59 ms; same shape.) The baseline
number is the cost of writing to the page cache; it is not a durable write and the comparison is not like
for like. The measured cost of durability on this disk is ~3 ms for a 1 MB file and ~22 ms for a 64 MB
file. Other filesystems were not measured. Between measurements the baseline's dirty pages are flushed
outside the timed region so the durable number is not billed for them. `seal_to_dir` of a large number of
NEW chunks now pays one file fsync per chunk (directory fsyncs are batched per bucket); that was not
benchmarked.

## COULD NOT TEST

* A real power loss. The crash model is POSIX-adversarial but it is a model; no filesystem was cut
  mid-flight.
* Other filesystems / barriers disabled / disks that lie about `fsync`; the bench ran on one ext4 disk.
* `seal_to_dir` throughput with very many new chunks (per-chunk fsync).
* A chunk that already exists with the right length is skipped. If an older build wrote it without
  `fsync`, it is not re-synced.
* `syndesi harness verify` was not run: its steps (V1–V3) are plain local `cargo` commands, and cargo
  is not allowed locally here. The equivalent was run through `box-run` (see counts above).

## Same class, not touched (out of scope)

`seal()`/`unseal()` writing `.seed` bundles and extracted files (`lib.rs` ~1116, ~1128, ~8674, ~8687);
`ontology/reflect.rs:168,365`; `workflow/store.rs:477` swallows the directory-fsync error. Existing
lib tests use `/var/tmp`.

## Process note

An early `python3` heredoc was issued by mistake while exploring (rule: Rust only); the interpreter was
not installed and nothing ran or was written.
