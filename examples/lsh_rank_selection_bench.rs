//! Synthetic LSH ranking microbenchmark. Includes candidate gathering and top-k rank;
//! excludes construction and does not mistake approximate candidate recall for exact retrieval.
use iotadb::lsh::LshIndex;
use std::hint::black_box;
use std::time::Instant;
fn vector(id: u64, dim: usize) -> Vec<f32> {
    let mut seed = id.wrapping_add(1);
    (0..dim)
        .map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 40) as f32 / 8388608.0) - 1.0
        })
        .collect()
}
fn main() {
    let rows: usize = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(8192);
    let dim = 64;
    let k = 16;
    let index = LshIndex::build_with(
        (0..rows).map(|i| (vector(i as u64, dim), i)).collect(),
        12,
        4,
    );
    let queries: Vec<_> = (0..64).map(|i| vector(i * 71, dim)).collect();
    let start = Instant::now();
    let mut digest = 0u64;
    for query in &queries {
        let got = black_box(index.k_nearest(black_box(query), k));
        assert_eq!(got.len(), k.min(rows));
        for id in got {
            digest = digest.rotate_left(7) ^ (id as u64);
        }
    }
    let ms = start.elapsed().as_secs_f64() * 1e3;
    // Linux process high-water mark, including construction, not per-query allocations.
    let hwm = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .map(str::to_string)
        });
    println!(
        "rows={rows} dim={dim} k={k} queries={} ranking_ms={ms:.3} digest={digest:016x} {}",
        queries.len(),
        hwm.as_deref().unwrap_or("VmHWM unavailable")
    );
    if std::env::args().any(|arg| arg == "--dump") {
        for query in &queries {
            println!("ids={:?}", index.k_nearest(query, k));
        }
    }
}
