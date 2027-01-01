# Native object storage comparison: iotaDB vs SeaweedFS

Do not introduce SeaweedFS as a service dependency. Compare the actual
SeaweedFS master/volume/filer/S3 stack with the existing iotaDB object face
and OpenCompute integration in an isolated native environment.

[SeaweedFS architecture](https://github.com/seaweedfs/seaweedfs/blob/master/README.md)
uses append-only volumes, an in-memory index and a separate filer namespace.
It reports 16 bytes of volume index per blob, not total service RSS or
complete metadata size. The iotaDB S3 face is implemented over Lorelake
immutable content, version refs, snapshot pinning and durable seals
(`src/s3.rs`). These are overlapping mechanisms, not identical guarantees.
The iotaDB path explicitly does not implement AWS SigV4. Do not treat the
S3-shaped route as a full S3-compatible replacement without testing.

| Mechanism | SeaweedFS | iotaDB / OpenCompute |
| --- | --- | --- |
| Small object layout | Append-only volume needles | Content-addressed chunks, version refs; measure file and index amplification |
| Read path | Volume lookup, filer namespace | Snapshot pin, ref lookup, checkout |
| Mutation durability | Volume/filer configuration dependent | Explicit seal before durable S3 acknowledgement |
| Identical content | Namespace/volume dependent | Content deduplication by identity |
| Distribution | Master/volume placement, replication, erasure coding | Existing mesh and storage; parity not established |
| APIs | S3, filer, WebDAV, FUSE, etc. | S3-shaped HTTP, Hub, native data APIs |
| OpenCompute | Separate storage service | Prefer existing backend contract, prove restart/isolation |

## Executable benchmark

```sh
python scripts/bench-object-store.py \
  --iotadb http://127.0.0.1:8080/s3/bench-only \
  --seaweedfs http://127.0.0.1:8333/bench-only \
  --objects 10000 --bytes 4096 --unique 0.5 --workers 8 --trials 3 \
  --allow-disposable-writes
```

Use dedicated precreated isolated buckets with equivalent authorization and
durability settings. The harness writes uniquely named prefixes, verifies
every returned body, alternates target order, reports throughput and
P50/P95/P99, retains objects for disk/amplification and restart checks.
Only loopback HTTP accepted; no production access or credential forwarding.
A SeaweedFS benchmark instance permitting unsigned access must not be exposed
publicly. For production SigV4 use the upstream client in a separate
equivalent test. No disk or cloud invoices inferred from logical GET/PUT.
Warm/repeat GET is not OS-cache-cold.

Run sizes 256 B, 4 KiB, 64 KiB, 4 MiB; 1/8/32/128 concurrent clients;
unique fractions 0.01/0.5/1. Measure process-tree RSS/PSS, CPU, actual disk
allocated bytes, metadata cardinality, physical I/O, restart time and
verified post-restart reads. Test overwrite, deletion, crash recovery and
replication separately. Add actual OpenCompute backend request/latency
measurements; it is not enough that both stores speak HTTP.

Current environment has neither a rustc/Cargo toolchain nor a SeaweedFS
binary, and the prior worktree/cache was pruned. No actual two-store
performance result is claimed here.

Optional `--iotadb-pid PID --seaweedfs-pid PID` samples process-tree RSS/PSS
at 50 ms intervals, records cumulative CPU and kernel-accounted read/write
bytes if process identity set remains stable, and flags sample errors.
`--iotadb-data-dir DIR --seaweedfs-data-dir DIR` records before/after file
counts, apparent bytes and allocated blocks (hard links counted once;
directory metadata and filesystem journal excluded). This is not a hardware
I/O trace or complete disk bill. Run the processes in isolated groups and
report restarts/PID churn separately. Fixture tests passed the HTTP driver,
content verification failure, loopback restriction, process and file
sampling. They do not simulate a SeaweedFS or iotaDB performance result.
