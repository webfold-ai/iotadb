//! MRL-ordered coarse-to-fine retrieval: recall@10 and latency vs exact full-dimension search.
use iotadb::geo_embed::{GeoIndex, Hit};
use std::time::Instant;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

const WORDS: [&str; 24] = [
    "park",
    "tree",
    "shop",
    "retail",
    "water",
    "tank",
    "substation",
    "wind",
    "turbine",
    "school",
    "clinic",
    "road",
    "rail",
    "forest",
    "farm",
    "grain",
    "solar",
    "panel",
    "office",
    "depot",
    "river",
    "bridge",
    "parcel",
    "zone",
];

fn body(n: usize, seed: u64, id_base: u64) -> String {
    let mut r = Lcg(seed);
    // Cluster centres, so location carries real structure.
    let centres: Vec<(f64, f64)> = (0..40)
        .map(|_| (110.0 + r.next() * 70.0, -45.0 + r.next() * 35.0))
        .collect();
    let mut feats = Vec::with_capacity(n);
    for i in 0..n {
        let (cx, cy) = centres[(r.next() * centres.len() as f64) as usize % centres.len()];
        let lon = cx + (r.next() - 0.5) * 2.0;
        let lat = cy + (r.next() - 0.5) * 2.0;
        let words: Vec<&str> = (0..3)
            .map(|_| WORDS[(r.next() * WORDS.len() as f64) as usize % WORDS.len()])
            .collect();
        feats.push(format!(
            r#"{{"type":"Feature","id":{},"geometry":{{"type":"Point","coordinates":[{lon:.6},{lat:.6}]}},"properties":{{"kind":"{}","note":"{}"}}}}"#,
            id_base + i as u64,
            words[0],
            words.join(" ")
        ));
    }
    format!(
        r#"{{"type":"FeatureCollection","features":[{}]}}"#,
        feats.join(",")
    )
}

fn recall(truth: &[Hit], got: &[Hit]) -> f64 {
    let t: std::collections::HashSet<u64> = truth.iter().map(|h| h.id).collect();
    got.iter().filter(|h| t.contains(&h.id)).count() as f64 / truth.len() as f64
}

fn main() {
    let n: usize = std::env::var("N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50_000);
    let queries = 300;
    let mut idx = GeoIndex::new(128);
    let t0 = Instant::now();
    // Ingest in batches, as a server would.
    for (b, chunk) in (0..n).step_by(5_000).enumerate() {
        let len = 5_000.min(n - chunk);
        idx.ingest(&body(len, 1000 + b as u64, chunk as u64))
            .unwrap();
    }
    let dim = idx.dim();
    println!(
        "corpus n={} dim={} ingest={:.2}s",
        idx.len(),
        dim,
        t0.elapsed().as_secs_f64()
    );

    // Queries: fresh features, not in the corpus.
    let qbodies: Vec<String> = (0..queries)
        .map(|i| body(1, 999_000 + i as u64, 10_000_000 + i as u64))
        .collect();
    let qvecs: Vec<Vec<f32>> = qbodies
        .iter()
        .map(|b| idx.embed_query(b).unwrap())
        .collect();

    // Exact full-dimension truth.
    let t1 = Instant::now();
    let truths: Vec<Vec<Hit>> = qvecs.iter().map(|q| idx.nearest(q, 10, dim, 1)).collect();
    let exact_ms = t1.elapsed().as_secs_f64() * 1000.0 / queries as f64;
    println!(
        "exact full-dim brute force: {exact_ms:.3} ms/query, {} B/vec",
        dim * 4
    );
    println!();
    println!("| coarse_dim | rerank | recall@10 | ms/query | coarse B/vec |");
    println!("|---:|---:|---:|---:|---:|");
    for &cd in &[8usize, 16, 32, 64, 128] {
        if cd > dim {
            continue;
        }
        for &rf in &[1usize, 4, 10] {
            let t = Instant::now();
            let mut rsum = 0.0;
            for (q, truth) in qvecs.iter().zip(&truths) {
                let got = idx.nearest(q, 10, cd, rf);
                rsum += recall(truth, &got);
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / queries as f64;
            println!(
                "| {cd} | {rf} | {:.3} | {ms:.3} | {} |",
                rsum / queries as f64,
                cd * 4
            );
        }
    }
    println!();
    print!("cumulative variance by prefix:");
    let e = idx.encoder().unwrap().energy();
    for &k in &[8usize, 16, 32, 64, 128] {
        if k <= e.len() {
            print!(" {k}:{:.3}", e[k - 1]);
        }
    }
    println!();
}
