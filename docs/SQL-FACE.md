# The SQL face under iotaDB: two workloads, two contracts

**Status:** design note, 2026-11-24. Numbers are measured on the build box; the requirements are read from the code
that will have to run against them.

The request has two halves that were being answered as one. They are different workloads with different contracts, and
conflating them is why the numbers looked contradictory.

| | **A. Filament's own datastore** | **B. A customer sink database** |
|---|---|---|
| What it holds | pipelines, runs, streams, checkpoints, schedules, cluster rows | the customer's replicated data |
| Shape of the traffic | small OLTP: single-row `INSERT`/`UPDATE` by id, `SELECT … FOR UPDATE`, `ON CONFLICT`, transactions | bulk append: one `COPY … FROM STDIN` per batch, DDL on first write |
| Volume | megabytes | gigabytes per run |
| Latency matters | yes — a run claim is a round trip | no — throughput matters |
| Durability matters | **yes, immediately** (a lost checkpoint re-runs a pipeline) | per batch, not per row |
| Measured need | small writes, transactional | 47k rows/s at PostgreSQL; 893k rows/s achievable |

## What Filament actually asks of PostgreSQL (read from `v0.27.0`)

- `connectors/postgres/sink/copy.go:53` — `COPY <table> (…) FROM STDIN`, **binary** format when every column has one,
  with a CRC32-C over the exact payload (`:73-78`).
- `connectors/postgres/sink/schema.go:65,92` — `CREATE TABLE IF NOT EXISTS`, `ALTER TABLE … ADD COLUMN IF NOT EXISTS`.
- `schema.go:198` — `jsonb` column types.
- `schema.go:218-238` — temp table + `TRUNCATE`, then
  `INSERT INTO … SELECT DISTINCT ON (…) … ORDER BY …, _ord DESC ON CONFLICT (…) DO UPDATE` for intra-batch dedup.
- The datastore side (goose migrations, run claiming) uses transactions and row locks; the migrate step is plain DDL.

So "psql-compatible" is not one feature. It is: **DDL**, **binary COPY**, **transactions**, **`ON CONFLICT`**,
**`DISTINCT ON`**, **row locks**, and `jsonb`.

## Where the measured numbers belong

| Path | rows/s | µs/row | Belongs to |
|---|---|---|---|
| iotaDB SQL face, 1 int column | **893,174** | 1.12 | the per-row machinery's real capability |
| iotaDB SQL face, 2 cols / 8-byte string | 576,250 | 1.74 | text→value path, small values |
| iotaDB SQL face, 2 cols / 96-byte string | 169,903 | 5.89 | text→value path, wider values |
| Filament → PostgreSQL sink, `fsync=on` | 47,014 | 21.3 | the incumbent for **B** |
| iotaDB RESP row face, per-key `SET` | ~1,000 | 1,042 | **not** this workload at all |

Two conclusions that follow from the table alone:

1. **The store is not the limit.** 893k rows/s on a narrow row is ~19× the Postgres sink and in line with the store's
   own `point_get` (501 ns vs RocksDB's 7,578 ns). Nothing about iotaDB requires losing psql compatibility for speed.
2. **The 5.89 µs/row on 96-byte values is the text path**, not the engine: psql's text encoding on the way in, then a
   `String` + `Vec<SqlValue>` per row. `COPY … FROM STDIN` **binary** removes exactly that, which is why the sink
   contract must be COPY-binary and not a stream of `INSERT … VALUES`.

## What the SQL face must grow, in order

**S1 — journal the SQL writes (durability).** Today the table set is `wirefold::Table` in memory: a restart loses it
(verified). The row face already has the pattern (`src/resp_durable.rs`: append + fsync before ack, replay on start).
The SQL face needs the same: one journal record per statement batch, fsync once per batch, replay on boot. This alone
turns 1.12 µs/row into a durable 1.12 µs/row + one fsync per batch — the shape that makes per-batch durability cheap.

**S2 — columnar append.** `SqlTable` stores `rows: Table<u64, Vec<SqlValue>>`: a hash insert and a `Vec` per row. The
target basis is columns — `Vec<u64>` ids, `Vec<Option<…>>` per column, `append_batch(&mut self, cols) -> Range` — with
one reserve and one journal record per batch. This is the change that makes wide rows cost the same as narrow ones
instead of 5× more, and it is where the remaining 4.8 µs/row goes.

**S3 — `COPY … FROM STDIN`, binary.** Parse the PGCOPY framed stream into the column buffers directly (no text, no
per-value allocation), ack at the trailer, one journal record per COPY. This is the sink contract, and the fastest path
by construction: it is a memcpy-shaped read into the target basis.

**S4 — the transactional surface Filament's datastore needs.** `BEGIN`/`COMMIT`/`ROLLBACK` with single-writer
semantics, `SELECT … FOR UPDATE` (row lock; the simplest correct form is a per-table mutex with a wait queue),
`ON CONFLICT … DO UPDATE`, `RETURNING`, `DISTINCT ON`, `jsonb` as a typed string, `CREATE TABLE IF NOT EXISTS`,
`ALTER TABLE … ADD COLUMN IF NOT EXISTS`. Anything missing is a hard error, never a silent no-op — the failure that
made this document necessary.

**S5 — the swap test.** Point Filament's `PERSISTENCE_DSN` at the iotaDB SQL face, run `-migrate`, then create a
connection and a pipeline, run a full load and a catch-up, and read the run rows back. Pass condition is the same
tables, same row counts, same per-table checksums as the Postgres run — not "it started".

## Expected throughput, stated as a range rather than a promise

| Workload | Contract | Expected |
|---|---|---|
| Customer sink, bulk | COPY binary, columnar append, one fsync per batch | **> 800k rows/s** narrow; **> 300k rows/s** at ~100 B (to be measured in S3; today's text INSERT path gives 173k) |
| Filament datastore | small transactional writes, `FOR UPDATE` | bounded by round trips, not throughput: target < 1 ms per claim at p95 on the LAN |
| Cell footprint after the swap | no PostgreSQL, no second process | ≤ 300 MiB RSS for the store (measured 187 MiB at 1M rows in memory) |

Against the current cell (1.25 GiB idle, 1.13 GiB of it PostgreSQL) the swap removes the largest fixed cost in the
replication capability: the cost model's `C_ram` term for a tenant drops by roughly 4×, and `c` (per-run fixed CPU)
drops with the second process gone.

## What is deliberately out of scope

- Multi-writer MVCC. The cell is one writer per tenant by design (one active run), so single-writer transactions are
  sufficient and keep the journal replay simple.
- The full PostgreSQL type system, window functions, `LISTEN/NOTIFY`, extensions. If Filament needs one, it is added
  with a test that names the query, not speculatively.
- Replacing the connectors. Source/sink connectors stay Filament's; only the **datastore** and the **sink wire path**
  move.

## The one invariant

A statement that this face cannot execute must **fail** with an `ErrorResponse`. The defect that produced this note was
a `CommandComplete` over nothing: `CREATE`/`INSERT` reported success while storing nothing, and the next `SELECT` said
`relation does not exist`. Fail-closed is the whole contract.
