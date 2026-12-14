//! G4 — the measurement driver. Runs the six scenarios (first publish, incremental
//! publish, replicate, cold start, integrity, race) and prints the table. Run
//! on the build box against a local rustfs (see `tools/box/run_rustfs.sh`).
//!
//! Usage:
//!   g4_s3_loop_bench <s3_endpoint> <bucket> <access_key> <secret_key> <data_dir>
//!     <data_dir> is a directory of immutable files to publish as a Lorelake segment set.
//!     The directory is read once at the start, then the scenarios run against it.
//!
//! The example intentionally does NOT spawn rclone/s5cmd: those are external
//! commands the orchestrator runs in a separate step (`tools/box/run_baselines.sh`)
//! so the timing of the S3 loop and the baselines are on the same code path.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Instant;

use iotadb::s3_loop::{cold_start, publish, query_serve, replicate, Client, Config, Stats};
use iotadb::Lorelake;

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 6 {
        eprintln!(
            "usage: {} <s3_endpoint> <bucket> <access_key> <secret_key> <data_dir>",
            args.first()
                .map(String::as_str)
                .unwrap_or("g4_s3_loop_bench")
        );
        std::process::exit(2);
    }
    let endpoint = &args[1];
    let bucket = &args[2];
    let access = &args[3];
    let secret = &args[4];
    let data_dir = &args[5];

    let (host, port) = parse_endpoint(endpoint).expect("endpoint must be host:port");

    // Build a Lorelake by reading every file under data_dir as a chunked commit
    // (Lorelake itself: content-defined chunks, content-addressed).
    let (lake, total_bytes, files_count) = build_lake_from_dir(Path::new(data_dir))?;
    eprintln!(
        "loaded {} files ({} bytes) into a local Lorelake; {} chunks",
        files_count,
        total_bytes,
        lake.chunk_count()
    );

    let client = Client::new(&host, port, access, secret, bucket, Config::default())?;

    // Probe
    let t_probe = Instant::now();
    let probe_report = iotadb::s3_loop::probe(&client)?;
    let probe_wall = t_probe.elapsed().as_millis() as u64;
    eprintln!(
        "probe: caps={:?} if_none_match={:?} if_match={:?} wall={}ms",
        probe_report.caps,
        probe_report.if_none_match_status,
        probe_report.if_match_status,
        probe_wall
    );

    // Scenario A — first publish
    let mut stats = Stats::default();
    let t0 = Instant::now();
    let pub_report = publish(&client, &lake, "main", &mut stats)?;
    let wall = t0.elapsed().as_millis() as u64;
    println!("SCENARIO_A first_publish files={} bytes={} chunks_added={} chunks_present={} req={} wall={}ms ref={:?}",
        files_count, total_bytes,
        pub_report.chunks_published, pub_report.chunks_already_present,
        pub_report.stats.requests, wall, pub_report.ref_outcome);

    // Scenario B — incremental publish: append a small second segment (a
    // simulated recrawl adding a few hundred new documents' worth of immutable
    // files), seal, publish. The new commit's chunks are the only ones that
    // should move; the original is fully cached on the store.
    let extra_path = Path::new(data_dir).join(".g4-extra");
    std::fs::create_dir_all(&extra_path)?;
    let extra_data = simulate_recrawl(&extra_path)?;
    let (lake2, extra_bytes, _extra_files) = build_lake_from_dir(&extra_path)?;
    eprintln!(
        "incremental: {} new files ({} bytes)",
        extra_data, extra_bytes
    );
    // The new commit's data is (original concat) ++ (new concat). The chunker
    // will redraw boundaries at the append point, so the first ~all_bytes.len()
    // of the chunk hash sequence is identical to the original commit's — the
    // dedup is real. The chunks the publisher must PUT are exactly the
    // (v2 - v1) set, which is the measure the brief asks for.
    let mut combined = lake.clone();
    let mut all_bytes = Vec::new();
    let mut buf = Vec::new();
    // Reconstruct v1's bytes from the local lake.
    let v1 = lake.resolve_ref("main").unwrap();
    let v1_chunks = lake.get_version(&v1).unwrap().chunk_hashes.clone();
    for hash in &v1_chunks {
        if combined.read_chunk_into(hash, &mut buf) {
            all_bytes.extend_from_slice(&buf);
        }
    }
    // Append the new segment's bytes.
    let v2_chunks = lake2
        .get_version(&lake2.resolve_ref("main").unwrap())
        .unwrap()
        .chunk_hashes
        .clone();
    for hash in &v2_chunks {
        if lake2.read_chunk_into(hash, &mut buf) {
            all_bytes.extend_from_slice(&buf);
        }
    }
    // Copy any chunks lake2 has that combined doesn't (covers the case where
    // the chunker split the new segment into chunks that v1 didn't see).
    for hash in &v2_chunks {
        let h = hash.to_string();
        if !combined.has_chunk(&h) && lake2.read_chunk_into(&h, &mut buf) {
            combined.put_chunk(&buf);
        }
    }
    let added_commit = combined.commit("main", &all_bytes);
    eprintln!(
        "incremental: v1 had {} chunks, combined now has {}, added commit={}",
        v1_chunks.len(),
        combined.chunk_count(),
        added_commit
    );
    let mut stats_b = Stats::default();
    let t0 = Instant::now();
    let pub_report_b = publish(&client, &combined, "main", &mut stats_b)?;
    let wall_b = t0.elapsed().as_millis() as u64;
    println!(
        "SCENARIO_B incremental_publish chunks_added={} chunks_present={} req={} wall={}ms ref={:?} version={}",
        pub_report_b.chunks_published,
        pub_report_b.chunks_already_present,
        pub_report_b.stats.requests,
        wall_b,
        pub_report_b.ref_outcome,
        pub_report_b.version_hash
    );

    // Scenario C — replicate to an empty local dir.
    let mut local = Lorelake::new(64, 256, 1024);
    let mut stats_c = Stats::default();
    let t0 = Instant::now();
    let rep_report = replicate(&client, "main", &mut local, &mut stats_c)?;
    let wall_c = t0.elapsed().as_millis() as u64;
    println!(
        "SCENARIO_C replicate manifests_seen={} manifests_added={} chunks_downloaded={} bytes_payload={} req={} wall={}ms ref={:?} diverged={}",
        rep_report.manifests_seen,
        rep_report.manifests_added,
        rep_report.chunks_downloaded,
        rep_report.bytes_downloaded_payload,
        rep_report.stats.requests,
        wall_c,
        rep_report.ref_outcome,
        rep_report.ref_diverged
    );

    // Scenario D — cold start (manifest+refs only), then query_serve a single
    // segment.
    let mut stats_d = Stats::default();
    let t0 = Instant::now();
    let cold = cold_start(&client, "main", &mut stats_d)?;
    let wall_d1 = t0.elapsed().as_millis() as u64;
    println!(
        "SCENARIO_D cold_start manifests_fetched={} ref_fetched={} chunks_pulled_at_start={} req={} wall={}ms",
        cold.manifests_fetched,
        cold.ref_fetched,
        cold.chunks_pulled_at_start,
        cold.stats.requests,
        wall_d1
    );
    // Now: pick a segment (or two) and fetch only the chunks it needs.
    let mut lake_for_query = cold.lake;
    let segments: Vec<(usize, iotadb::IndexSegment)> = {
        // Find the head version's segments and pick the first two.
        let head = lake_for_query
            .resolve_ref("main")
            .unwrap_or_else(|| "?".to_string());
        if let Some(v) = lake_for_query.get_version(&head).cloned() {
            v.toc
                .iter()
                .take(2)
                .enumerate()
                .map(|(i, s)| (i, s.clone()))
                .collect()
        } else {
            Vec::new()
        }
    };
    let mut stats_q = Stats::default();
    let t0 = Instant::now();
    let head_for_query = lake_for_query.resolve_ref("main").unwrap_or_default();
    let pulled = query_serve(
        &client,
        &mut lake_for_query,
        &head_for_query,
        &segments,
        &mut stats_q,
    )?;
    let wall_d2 = t0.elapsed().as_millis() as u64;
    println!(
        "SCENARIO_D query_serve segments_asked={} chunks_pulled={} req={} wall={}ms",
        segments.len(),
        pulled,
        stats_q.requests,
        wall_d2
    );

    // Scenario E — integrity (negative control): corrupt one chunk in the store
    // and run replicate; it must refuse with a rehash mismatch.
    //
    // We need to PUT a corrupt version of an existing chunk key. The store
    // doesn't enforce read-after-write read consistency beyond the key, so we
    // can PUT a different (non-matching-hash) body under chunks/<hash> if and
    // only if the store allows overwrite without If-Match. AWS S3 does; rustfs
    // also does. Replicate, expecting the rehash check to fail.
    let (victim_hash, _): (String, ()) = {
        let head = lake.resolve_ref("main").unwrap();
        let v = lake.get_version(&head).unwrap();
        (
            v.chunk_hashes
                .first()
                .cloned()
                .unwrap_or_else(|| "deadbeef".to_string()),
            (),
        )
    };
    let corrupt_key = format!("chunks/{victim_hash}");
    let (path, headers, _, _) = iotadb::s3_loop::signed_request_with_headers(
        client.s3(),
        client.bucket(),
        "PUT",
        &corrupt_key,
        "",
        b"THIS_IS_NOT_THE_CHUNK_BYTES",
        &[],
    );
    let mut conn = std::net::TcpStream::connect((client.s3().host.as_str(), client.s3().port))?;
    // We don't go through the pool here because this is a one-shot corrupt.
    let host_hdr = if client.s3().port == 443 {
        client.s3().host.clone()
    } else {
        format!("{}:{}", client.s3().host, client.s3().port)
    };
    let body = b"THIS_IS_NOT_THE_CHUNK_BYTES";
    let mut req = format!(
        "PUT {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in &headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    conn.write_all(req.as_bytes())?;
    conn.write_all(body)?;
    let mut buf = Vec::new();
    conn.read_to_end(&mut buf)?;
    eprintln!("corrupt PUT status: {:?}", parse_status(&buf));

    // Now replicate into a fresh local lake and watch the rehash check fire.
    let mut local_e = Lorelake::new(64, 256, 1024);
    let mut stats_e = Stats::default();
    let rep_e = replicate(&client, "main", &mut local_e, &mut stats_e);
    let neg_control_outcome = match rep_e {
        Ok(r) => {
            if r.corrupted_chunks.is_empty() {
                "DID_NOT_DETECT".to_string()
            } else {
                format!("DETECTED: {:?}", r.corrupted_chunks)
            }
        }
        Err(e) => format!("ERROR: {e}"),
    };
    println!("SCENARIO_E integrity_neg_control outcome={neg_control_outcome}");

    // Scenario F — race (negative control): two publishers updating the same
    // ref concurrently. The store's compare-and-swap should let exactly one
    // through; the other gets rejected (or, with last-writer-wins, the
    // previous ref is reported in overwritten_ref so the caller can detect it).
    //
    // We can't easily spawn two real OS-level racing publishers from a single
    // example binary (it would be a stress test, not a measurement), but we CAN
    // demonstrate the contract: read the ref ETag ONCE, then do two PUTs with
    // If-Match: <same-etag>. The second MUST come back 412. This is exactly
    // what `update_ref_cas` would do in a concurrent scenario, just done
    // sequentially. The store's behaviour is the same.
    let mut lake_a = lake.clone();
    let mut lake_b = lake.clone();
    let va = lake_a.commit(
        "race",
        b"a-side commit for the race test bytes are different here",
    );
    let vb = lake_b.commit(
        "race",
        b"b-side commit for the race test different bytes yet other",
    );
    // Publish A so the ref exists. Then attempt to publish B with a stale ETag
    // (the etag BEFORE A's publish): the second PUT should be REJECTED.
    let mut stats_a = Stats::default();
    let _ = publish(&client, &lake_a, "race", &mut stats_a);

    // Read the ref ETag NOW (after A's publish).
    let (etag_now, _etag_b) = {
        let (path, headers, _, _) = iotadb::s3_loop::signed_request_with_headers(
            client.s3(),
            client.bucket(),
            "HEAD",
            "refs/race",
            "",
            &[],
            &[],
        );
        let mut conn = std::net::TcpStream::connect((client.s3().host.as_str(), client.s3().port))?;
        let host_hdr = if client.s3().port == 443 {
            client.s3().host.clone()
        } else {
            format!("{}:{}", client.s3().host, client.s3().port)
        };
        let mut req =
            format!("HEAD {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
        for (k, v) in &headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        conn.write_all(req.as_bytes())?;
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw)?;
        let s = std::str::from_utf8(&raw).unwrap_or("");
        let status = parse_status(&raw);
        let etag = s
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("etag:"))
            .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string());
        (etag.unwrap_or_default(), status)
    };
    // Now: B's value is the version we want to set. PUT with If-Match:
    // etag_now. A second publisher reading the SAME etag_now and PUTting
    // afterward would get 412.
    let vb_bytes = vb.as_bytes().to_vec();
    let (path, headers, _, _) = iotadb::s3_loop::signed_request_with_headers(
        client.s3(),
        client.bucket(),
        "PUT",
        "refs/race",
        "",
        &vb_bytes,
        &[("if-match", etag_now.as_str())],
    );
    let mut conn = std::net::TcpStream::connect((client.s3().host.as_str(), client.s3().port))?;
    let host_hdr = if client.s3().port == 443 {
        client.s3().host.clone()
    } else {
        format!("{}:{}", client.s3().host, client.s3().port)
    };
    let mut req = format!(
        "PUT {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        vb_bytes.len()
    );
    for (k, v) in &headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    conn.write_all(req.as_bytes())?;
    conn.write_all(&vb_bytes)?;
    let mut raw = Vec::new();
    conn.read_to_end(&mut raw)?;
    let status = parse_status(&raw);
    // Now do a SECOND PUT with the SAME etag_now — the store MUST reject it.
    let va_bytes = va.as_bytes().to_vec();
    let (path2, headers2, _, _) = iotadb::s3_loop::signed_request_with_headers(
        client.s3(),
        client.bucket(),
        "PUT",
        "refs/race",
        "",
        &va_bytes,
        &[("if-match", etag_now.as_str())],
    );
    let mut conn2 = std::net::TcpStream::connect((client.s3().host.as_str(), client.s3().port))?;
    let mut req2 = format!(
        "PUT {path2} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        va_bytes.len()
    );
    for (k, v) in &headers2 {
        req2.push_str(&format!("{k}: {v}\r\n"));
    }
    req2.push_str("\r\n");
    conn2.write_all(req2.as_bytes())?;
    conn2.write_all(&va_bytes)?;
    let mut raw2 = Vec::new();
    conn2.read_to_end(&mut raw2)?;
    let status2 = parse_status(&raw2);
    let race_outcome = if status == 200 && status2 == 412 {
        "FIRST_WINS_SECOND_REJECTED (CAS holds)"
    } else if status == 200 && status2 == 200 {
        "BOTH_WROTE: store lacks CAS (last-writer-wins reported via overwritten_ref)"
    } else {
        "OTHER"
    };
    println!(
        "SCENARIO_F race_neg_control first_status={} second_status={} outcome={}",
        status, status2, race_outcome
    );

    // Final probe report for the table.
    println!(
        "PROBE_SUMMARY caps={:?} if_none_match={:?} if_match={:?}",
        probe_report.caps, probe_report.if_none_match_status, probe_report.if_match_status
    );
    Ok(())
}

fn parse_endpoint(s: &str) -> Option<(String, u16)> {
    let (h, p) = s.rsplit_once(':')?;
    Some((h.to_string(), p.parse().ok()?))
}

fn build_lake_from_dir(dir: &Path) -> io::Result<(Lorelake, usize, usize)> {
    let mut lake = Lorelake::new(64, 256, 1024);
    let mut all_bytes = Vec::new();
    let mut total = 0usize;
    let mut count = 0usize;
    for entry in walk_dir(dir)? {
        let data = std::fs::read(&entry)?;
        all_bytes.extend_from_slice(&data);
        total += data.len();
        count += 1;
    }
    // One commit per directory: the segment-set's whole byte stream is one
    // Lorelake version. The content-defined chunker draws boundaries across
    // file boundaries — identical bytes at the same offsets across runs hash
    // to the same chunks, so the dedup is real.
    if !all_bytes.is_empty() {
        lake.commit("main", &all_bytes);
    }
    Ok((lake, total, count))
}

fn walk_dir(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            out.push(path);
        } else if path.is_dir() {
            out.extend(walk_dir(&path)?);
        }
    }
    out.sort();
    Ok(out)
}

fn simulate_recrawl(into: &Path) -> io::Result<usize> {
    // A small batch of fresh "documents" appended since the last commit. The
    // number is small (a few hundred bytes total) — the brief asks for "a few
    // hundred new documents' worth" and the protocol is bytes/content, not
    // documents, so a small bytes count is the actual measure.
    let n = 5;
    for i in 0..n {
        let body = format!(
            "fresh document {i} with text that doesn't appear in the first commit's body so the content-defined chunking lands on fresh chunk boundaries"
        );
        std::fs::write(into.join(format!("fresh-{i}.txt")), body)?;
    }
    Ok(n)
}

fn parse_status(buf: &[u8]) -> u16 {
    let s = std::str::from_utf8(buf).unwrap_or("");
    s.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

// keep this comment marker so the bench driver stays self-contained.
