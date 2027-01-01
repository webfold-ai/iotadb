# Failure ledger - Astra head-to-head baseline

Every failed or discarded run, with the reason and the evidence. A missing entry plus a missing
result is how the audit catches silently-skipped work.

## `astra-h2h-001` - 2027-01-01 - results/20270101T165835Z - **failed**

* **What**: the first full-matrix attempt at ten million events, with the bulk ingest not paced.
* **Split**: `835b08c181f533a6f7242f90dce328f7fb14a1a6a681e7e5b8007e1a429d16d6` (the dataset the run
  ingested; the run's own `corpus.receipt.json` records the same digest).
* **Symptom**: the Astra indexer pod failed during the ingest and the kubelet restarted it in a
  loop (`CrashLoopBackOff`). The exception and the stack trace are in the evidence file.
* **Exception**: `com.slack.astra.chunkManager.ChunkRollOverException` - Astra's own message being
  *"it is not recommended to index faster than we can roll over, since we may not be able to keep
  up"* (`IndexingChunkManager.java:236`).
* **Evidence**: `results/20270101T165835Z/astra-index-crash.log`.
* **Measurement** (like-for-like on the split above): the unthrottled bulk ingest was acknowledged at
  about 40,000 events/s and the indexer consumed the topic at about 47,000 messages/s; the roll-over
  of one million messages takes about 27.5 s (about 23 s of local Lucene pre-snapshot plus about
  4.5 s to copy the 64 MiB segment to the S3 mock at its measured 15 MiB/s), so on this node the
  roll-over cannot finish before the next unit of work starts above about 36,000 events/s.
* **Root cause**: Astra's indexer serialises indexing and the roll-over - the roll-over must
  complete before the next unit of work can start - so the sustainable ingest rate is bounded by
  the roll-over cost, not by the bulk API.
* **Fix**: the ingest driver now paces the bulk ingest (`--rate`, default 25,000 events/s in
  `measure.sh`), which leaves the roll-over ahead of the ingest on the same split. The bulk API's
  own throughput is still reported separately, so both numbers are visible.
* **Data**: nothing was lost - the earlier roll-overs had completed and the manager's snapshot
  metadata survived. The run was discarded because the query phases cannot be measured against a
  failed indexer.

## `astra-h2h-002` - 2027-01-01 - results/20270101T171615Z - **failed**

* **What**: the second full-matrix attempt, with the ingest paced at 25,000 events/s.
* **Symptom**: the ingest finished, the indexer started its unit-of-work roll-over and then failed
  while copying the chunk to the blob store; the indexer never became healthy and no query phase
  could be measured.
* **Exception**: the AWS CRT client failed to resolve the blob store endpoint:
  `java.net.UnknownHostException: astra-bench.s3.us-east-1.amazonaws.com` - the SDK used
  **virtual-host addressing** (`<bucket>.s3.<region>.amazonaws.com`) and the bucket name
  `astra-bench` is a valid DNS label, so the request went to the real AWS endpoint instead of the
  S3 mock in the namespace.
* **Root cause**: the bucket name has to make the CRT client fall back to **path-style**
  addressing, which is what the S3 mock serves.
* **Fix**: the bucket is named `astra_bench`. An underscore is not a legal character in a DNS
  label, so the SDK cannot build a virtual-host URL and uses
  `http://s3mock:9090/astra_bench/<key>` instead. Measured after the change: the S3 mock's store
  holds the chunks (`du` on the mock's data volume grows with every roll-over) and the manager
  assigns the snapshot replicas to the cache node.
* **Note**: the dataset name (`astra-bench`, the Astra dataset in the manager) is unrelated to the
  blob-store bucket name and was left unchanged.
* **Evidence**: the run directory was pruned after the fix; the log excerpt is quoted above.

## `astra-h2h-003` - 2027-01-01 - results/20270101T182931Z - **failed**

* **What**: the third full-matrix attempt, after the bucket name was fixed.
* **Symptom**: the ingest worked, but the indexer died at the first roll-over and the kubelet put
  it into `CrashLoopBackOff`; the query phase saw an empty index.
* **Exception**: `Service class com.slack.astra.server.AstraIndexer failed with cause`, preceded by
  a repeating consumer warning:
  `[Consumer clientId=consumer-ASTRA-test-1, groupId=ASTRA-test] Error while fetching metadata:
  {astra_bench=UNKNOWN_TOPIC_OR_PARTITION}` and finally
  `Failed to get offsets by times in 60000ms`.
* **Root cause**: a blanket search-and-replace in `manifests/50-astra.yaml` had renamed
  **both** the S3 bucket and the Kafka topic from `astra-bench` to `astra_bench`. The topic that
  `measure.sh` creates and configures is still `astra-bench`, so the indexer subscribed to a topic
  that does not exist.
* **Fix**: `KAFKA_TOPIC` is `astra-bench` again; only `S3_BUCKET` is `astra_bench`.

## `astra-h2h-004` - 2027-01-01 - results/20270101T201106Z (first attempt) - **failed**

* **What**: the first attempt of the final matrix, with the corpus generator already fixed.
* **Symptom**: six of the seven query oracles matched exactly, but the tail query
  (`q7_tail_last_5m`) returned 95,736 instead of 113,982 - and in the cold phase two more queries
  came back short (`q2` 720,447 instead of 800,538, `q3` 89,733 instead of 99,657).
* **Root cause**: the harness only waited until *some* document was visible before it started
  querying. Astra commits its units of work one at a time (each commit also copies the chunk to
  the blob store) and the manager hands the snapshots to the cache node on its own cadence, so a
  query issued too early sees a partially indexed corpus - exactly the newest documents are
  missing, which is what a "tail of the last five minutes" query counts. Measured on a 100k-event
  corpus with small units of work: the tail query returned 0 hits and the total was short by
  exactly one unit of work (20,013 documents).
* **Fix**: `wait_for_queryable` now waits until the **whole** corpus is queryable (the plan's
  document count) before the warm phase, and again after the cold restart before the cold phase.

## `astra-h2h-005` - 2027-01-01 - the corpus generator - **fixed**

* **What**: even with the full corpus queryable, the tail query was still short by 18,246
  documents (95,736 instead of 113,982) - reproducible across runs, not a timing artefact.
* **Measurement**: a per-minute `date_histogram` over the tail window against the corpus file
  showed that the missing documents were the ones **after the end of the corpus window**:
  the last minute of the window held 1,847 documents in the corpus and only 199 were counted.
* **Root cause**: the generator drew the offset inside a one-minute bin from the random stream, so
  the event stream was not monotonic; the "keep the stream increasing" correction then walked the
  tail past the end of the window (1,648 ms = 1,648 documents beyond `window.end_ms`), and the
  query range - closed on both ends - excluded them.
* **Fix**: the offset inside the bin is derived from the stratified position of the event instead
  of a random draw, which makes the stream strictly increasing by construction; verified: the
  largest timestamp is now 82 ms **before** the end of the window and no event falls outside it.

## `astra-h2h-006` - 2027-01-01 - the measurement harness - **fixed**

* **What**: two defects in the harness itself that would have produced wrong numbers.
* **Defect 1**: `environment.json` was not valid JSON (the node capacity was written with
  unescaped quotes) and the image-id loop passed a broken jsonpath to `kubectl`, so the recorded
  image ids were empty. Both are fixed; the live image ids were then compared with the digest
  pins in `manifests/` and are identical (a digest pin is immutable).
* **Defect 2**: `tools/summarise.py` reported the sum of the S3 blob store and the Astra local data
  directory as "bytes on disk per GB ingested", which double-counts the same chunks (the local
  directory is the copy of the blob store). The table now reports both numbers and the ratio of
  the durable blob store to the ingested corpus.
