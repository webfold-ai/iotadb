//! Serializing numbers: hashtrinity's codec vs the decimal (dtoa/itoa) path.
//!
//! `dtoa-benchmark` measures **number → decimal ASCII** (`3.14159` the text) — the work a JSON/CSV
//! writer pays per value. The framework's position (Axiom XX, `x=B/U`: a number's address *is* its
//! bytes, not a tally of digits) is that this conversion is a boundary tax: serializing a number is
//! `pack` (write its bytes), and the decimal digits are only owed at a legacy text seam.
//!
//! So this is an honest, apples-to-apples "serialize a batch of N numbers to a recoverable buffer":
//!   * `hashtrinity/pack`       — the value's own bytes (Pod columnar). Recoverable, no digit work.
//!   * `hashtrinity/encode_i64` — the column collapse: an exact recurrence (ids/timestamps) stores its
//!                                ≤3 seeds, O(1) regardless of N; else floor+compress in one pass.
//!   * `decimal (std write!)`   — each value's ASCII digits into one buffer (the itoa/dtoa job; the
//!                                path `webfold`/JSON uses today via `to_string`). `dtoa`/`ryu` are a
//!                                small constant faster than std here but still per-value decimal.
//!
//! Not the same OUTPUT (bytes vs text): if you truly need human decimal, that's dtoa's niche. If you
//! need the number back (round-trip), all three qualify and the byte forms skip the digit extraction.
//! Run: `cargo bench --bench vs_dtoa --features codec`

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use hashtrinity::codec::encode_i64;
use hashtrinity::codec::web::pack;
use std::fmt::Write as _;
use std::hint::black_box;

const N: usize = 1_000_000;

/// Sequential ids `0..N` — structured, the column collapse's home turf (also the overwhelmingly
/// common real column: ids, row numbers, timestamps).
fn seq(n: usize) -> Vec<i64> {
    (0..n as i64).collect()
}

/// Unstructured i64 — no recurrence, so `encode_i64` must actually floor+compress (its worst case for
/// speed; it trades time for size here, and the bench must show that honestly).
fn noise(n: usize) -> Vec<i64> {
    (0..n).map(|i| ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 13) as i64).collect()
}

fn floats(n: usize) -> Vec<f64> {
    (0..n).map(|i| (((i as u64).wrapping_mul(2_654_435_761) % 1_000_000) as f64) / 1000.0).collect()
}

fn decimal_i64(vals: &[i64]) -> Vec<u8> {
    let mut s = String::with_capacity(vals.len() * 8);
    for &v in vals {
        let _ = write!(s, "{v},");
    }
    s.into_bytes()
}

fn decimal_f64(vals: &[f64]) -> Vec<u8> {
    let mut s = String::with_capacity(vals.len() * 16);
    for &v in vals {
        let _ = write!(s, "{v},");
    }
    s.into_bytes()
}

/// The real fast int→decimal (dtolnay's `itoa`), not std's `write!`.
fn itoa_i64(vals: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 8);
    let mut buf = itoa::Buffer::new();
    for &v in vals {
        out.extend_from_slice(buf.format(v).as_bytes());
        out.push(b',');
    }
    out
}

/// The real fast float→decimal (dtolnay's `ryu`), the `dtoa-benchmark` winner.
fn ryu_f64(vals: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 16);
    let mut buf = ryu::Buffer::new();
    for &v in vals {
        out.extend_from_slice(buf.format(v).as_bytes());
        out.push(b',');
    }
    out
}

fn bench(c: &mut Criterion) {
    let seq = seq(N);
    let noise = noise(N);
    let fs = floats(N);

    // Report the SIZE story once (bytes for N=1_000_000), so speed is read next to compression.
    eprintln!(
        "sizes (N={N}): seq  pack={} encode_i64={} decimal={}",
        pack(&seq).as_bytes().len(),
        encode_i64(&seq).len(),
        decimal_i64(&seq).len()
    );
    // (encode_i64(&noise) is the entropy coder's worst case — ~37 µs/elem, size 7 MB; measured once
    // in the first run, omitted here so the bench doesn't stall an hour on incompressible input.)
    eprintln!(
        "sizes (N={N}): noise pack={} decimal={}",
        pack(&noise).as_bytes().len(),
        decimal_i64(&noise).len()
    );
    eprintln!("sizes (N={N}): f64  pack={} decimal={}", pack(&fs).as_bytes().len(), decimal_f64(&fs).len());

    let mut g = c.benchmark_group("serialize_i64");
    g.throughput(Throughput::Elements(N as u64));
    g.bench_function("pack/seq", |b| b.iter(|| black_box(pack(black_box(&seq)))));
    g.bench_function("encode_i64/seq", |b| b.iter(|| black_box(encode_i64(black_box(&seq)))));
    g.bench_function("decimal/seq", |b| b.iter(|| black_box(decimal_i64(black_box(&seq)))));
    g.bench_function("itoa/seq", |b| b.iter(|| black_box(itoa_i64(black_box(&seq)))));
    g.bench_function("pack/noise", |b| b.iter(|| black_box(pack(black_box(&noise)))));
    // encode_i64/noise omitted — entropy-coder worst case (~37 µs/elem), measured separately.
    g.bench_function("decimal/noise", |b| b.iter(|| black_box(decimal_i64(black_box(&noise)))));
    g.finish();

    let mut gf = c.benchmark_group("serialize_f64");
    gf.throughput(Throughput::Elements(N as u64));
    gf.bench_function("pack", |b| b.iter(|| black_box(pack(black_box(&fs)))));
    gf.bench_function("decimal", |b| b.iter(|| black_box(decimal_f64(black_box(&fs)))));
    gf.bench_function("ryu", |b| b.iter(|| black_box(ryu_f64(black_box(&fs)))));
    gf.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
