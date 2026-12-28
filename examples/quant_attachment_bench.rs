//! Local synthetic packed vector admission and exact-query benchmark.
//! No model, corpus, service or network is required.
use iotadb::vector::{CodeBits, Metric, QuantIndex, ReadMode, VectorCollection};
use std::hint::black_box;
use std::time::Instant;
fn vec_for(id: u64, dim: usize) -> Vec<f32> {
    let mut seed = id.wrapping_add(1);
    let mut v = Vec::with_capacity(dim);
    for _ in 0..dim {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        v.push(((seed >> 40) as f32 / 8388608.0) - 1.0);
    }
    v
}
fn main() {
    let n: u64 = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(8192);
    let dim = 64;
    let mut store = VectorCollection::new(Metric::Cosine);
    for id in 0..n {
        store.put(id, vec_for(id, dim), id);
    }
    let query: Vec<_> = (0..16).map(|i| vec_for(i * 71, dim)).collect();
    let oracle: Vec<_> = query
        .iter()
        .map(|q| {
            store
                .nearest(q, 10, ReadMode::Exact)
                .into_iter()
                .map(|h| (h.id, h.score.to_bits()))
                .collect::<Vec<_>>()
        })
        .collect();
    store.quantize(dim, CodeBits::Four, 7);
    let segment = store.quant_segment().unwrap();
    store.drop_quant();
    let packed = QuantIndex::from_segment(&segment).unwrap();
    let t = Instant::now();
    assert!(store.attach_quant(packed));
    let attach = t.elapsed();
    let t = Instant::now();
    let mut digest = 0u64;
    for (i, q) in query.iter().enumerate() {
        let hits = black_box(store.nearest(black_box(q), 10, ReadMode::Exact));
        let result: Vec<_> = hits
            .into_iter()
            .map(|h| (h.id, h.score.to_bits()))
            .collect();
        assert_eq!(result, oracle[i]);
        for (id, score) in result {
            digest = digest.rotate_left(7) ^ id ^ u64::from(score);
        }
    }
    println!("rows={n} dim={dim} queries={} exact_results={} attach_ms={:.3} query_total_ms={:.3} digest={digest:016x}",query.len(),query.len()*10,attach.as_secs_f64()*1e3,t.elapsed().as_secs_f64()*1e3);
}
