//! The categorical-value case entropy-map's dictionary trick actually targets: 1M keys, only
//! K distinct values repeated many times. The unique-value footprint test in vs_entropymap.rs
//! doesn't exercise entropy-map's value-compaction lever at all (every value there is unique).
//! This bench builds a small PROOF-OF-CONCEPT — NOT the shipped `CoordMap` — that adds the same
//! value-dictionary trick to our direct-addressed dense keys (no MPHF, no stored keys at all,
//! since `home(c)=c` for dense u64 keys is exact and bijective): a bit-packed `value_idx` (one
//! `⌈log₂K⌉`-bit index per key into a deduped `dict: Vec<V>`), built the same way entropy-map's
//! `values_dict` is. The question this answers: does layering entropy-map's own compaction trick
//! onto our already-cheaper addressing scheme win outright, or does entropy-map's approach still
//! have an edge somewhere once both sides get to use it?
//!
//! The bit-packing itself is not hand-rolled — it's `os/Substrate/Seed.lean`'s proven
//! `packBits`/`unpackBits` (fixed-width `⌈log₂K⌉`-bit fields, LSB-first, concatenated;
//! `unpackBits_packBits` proves the round-trip when every index fits), ported to Rust word
//! storage for random access instead of the proof's `List Bool`. This is exactly the mechanism
//! the `.seed` format already uses to make a K-level quantized index `⌈log₂K⌉` bits on disk
//! (`theory/SEED_SPEC.md` §1) — the same primitive, applied to a live in-memory map's values
//! instead of a serialized quantized tensor.
//!
//! Reproduce: cargo bench --bench vs_entropymap_categorical

use criterion::{criterion_group, criterion_main, Criterion};
use entropy_map::MapWithDict;
use std::collections::HashMap;
use std::hint::black_box;

const N: usize = 1_000_000;
const K: usize = 100; // distinct values — the categorical case

fn categorical_data(n: usize, k: usize) -> Vec<(u64, i64)> {
    (0..n as u64).map(|i| (i, (i as usize % k) as i64)).collect()
}

/// `⌈log₂k⌉` — the field width `packBits`/`unpackBits` needs to hold any index in `[0, k)`.
/// `k ≤ 1` needs 0 bits (a single value has no index to store at all).
fn bits_for(k: usize) -> u32 {
    if k <= 1 {
        0
    } else {
        usize::BITS - (k - 1).leading_zeros()
    }
}

/// Fixed-width bit-packed index array — `os/Substrate/Seed.lean`'s `packBits`/`unpackBits`
/// (LSB-first `bits`-wide fields, concatenated into a flat stream), stored as `u64` words for
/// O(1) random-access `get`/`set` instead of the proof's `List Bool`.
struct BitPacked {
    bits: u32,
    words: Vec<u64>,
}

impl BitPacked {
    fn with_len(bits: u32, len: usize) -> Self {
        let total_bits = bits as usize * len;
        let n_words = total_bits.div_ceil(64).max(1);
        BitPacked { bits, words: vec![0u64; n_words] }
    }

    #[inline]
    fn mask(&self) -> u64 {
        if self.bits == 0 {
            0
        } else if self.bits >= 64 {
            u64::MAX
        } else {
            (1u64 << self.bits) - 1
        }
    }

    #[inline]
    fn set(&mut self, i: usize, v: u32) {
        if self.bits == 0 {
            return;
        }
        let start = i * self.bits as usize;
        let word = start / 64;
        let off = start % 64;
        let v = (v as u64) & self.mask();
        self.words[word] |= v << off;
        let bits_in_first = 64 - off;
        if (bits_in_first as u32) < self.bits {
            self.words[word + 1] |= v >> bits_in_first;
        }
    }

    #[inline]
    fn get(&self, i: usize) -> u32 {
        if self.bits == 0 {
            return 0;
        }
        let start = i * self.bits as usize;
        let word = start / 64;
        let off = start % 64;
        let lo = self.words[word] >> off;
        let bits_in_first = 64 - off;
        let v = if (bits_in_first as u32) < self.bits {
            lo | (self.words[word + 1] << bits_in_first)
        } else {
            lo
        };
        (v & self.mask()) as u32
    }

    fn footprint_bytes(&self) -> usize {
        self.words.len() * 8
    }
}

/// Proof-of-concept: dense coordinate keys (`home(c)=c`, no stored keys, no probing) + a
/// `⌈log₂K⌉`-bit-packed deduped value dictionary — entropy-map's compaction trick, at the actual
/// bit width its cardinality needs, on our cheaper addressing.
struct CoordDict {
    value_idx: BitPacked,
    dict: Vec<i64>,
}

impl CoordDict {
    fn build(pairs: &[(u64, i64)]) -> Self {
        let mut dict_lookup: HashMap<i64, u32> = HashMap::new();
        let mut dict = Vec::new();
        // Cardinality isn't known until the pass completes, but the bit width only depends on
        // it, not on N — build the dict first, then size+fill the packed array in one more pass.
        let mut idx_of_pair = vec![0u32; pairs.len()];
        for (slot, &(_, v)) in idx_of_pair.iter_mut().zip(pairs.iter()) {
            *slot = *dict_lookup.entry(v).or_insert_with(|| {
                dict.push(v);
                (dict.len() - 1) as u32
            });
        }
        let bits = bits_for(dict.len());
        let mut value_idx = BitPacked::with_len(bits, pairs.len());
        for (&(k, _), &idx) in pairs.iter().zip(idx_of_pair.iter()) {
            value_idx.set(k as usize, idx);
        }
        CoordDict { value_idx, dict }
    }
    #[inline]
    fn get(&self, k: u64) -> i64 {
        self.dict[self.value_idx.get(k as usize) as usize]
    }
    fn footprint_bytes(&self) -> usize {
        self.value_idx.footprint_bytes() + self.dict.len() * std::mem::size_of::<i64>()
    }
}

/// Called explicitly from `build()` below, not `#[test]` — this bench target is `harness =
/// false`, so a `#[test]`-annotated function here would silently never run under `cargo test`.
/// Mirrors `unpackBits_packBits`: every index that fits in `bits` round-trips exactly.
fn bitpacked_round_trips() {
    for &k in &[1usize, 2, 3, 100, 256, 257, 65536] {
        let bits = bits_for(k);
        let mut bp = BitPacked::with_len(bits, k.max(1));
        for i in 0..k {
            bp.set(i, i as u32);
        }
        for i in 0..k {
            assert_eq!(bp.get(i), i as u32, "k={k} bits={bits} i={i}");
        }
    }
}

fn build(c: &mut Criterion) {
    bitpacked_round_trips();
    let data = categorical_data(N, K);
    let mut g = c.benchmark_group("build_categorical");
    g.bench_function("entropymap", |b| {
        b.iter(|| {
            let m = MapWithDict::<u64, i64>::from_iter_with_params(
                data.iter().copied(),
                entropy_map::DEFAULT_GAMMA,
            )
            .unwrap();
            black_box(m)
        })
    });
    g.bench_function("coorddict", |b| {
        b.iter(|| black_box(CoordDict::build(&data)))
    });
    g.finish();
}

/// A real correctness check, run every time this bench runs (the `#[test]` above does NOT
/// execute — this bench target is `harness = false`, so criterion's own `main()` replaces the
/// standard test harness and `#[test]`-annotated functions are dead code). Both maps hold the
/// SAME categorical data by construction, so every key's value must agree exactly.
fn assert_coorddict_correct(data: &[(u64, i64)], em: &MapWithDict<u64, i64>, cd: &CoordDict) {
    for &(k, v) in data {
        let em_v = *em.get(&k).unwrap();
        let cd_v = cd.get(k);
        assert_eq!(em_v, v, "entropy-map itself disagrees with the source data at k={k}");
        assert_eq!(cd_v, v, "CoordDict disagrees with the source data at k={k}");
    }
    eprintln!("  [verified] CoordDict.get(k) == source value for all {} keys", data.len());
}

fn get(c: &mut Criterion) {
    let data = categorical_data(N, K);
    let em = MapWithDict::<u64, i64>::from_iter_with_params(data.iter().copied(), entropy_map::DEFAULT_GAMMA).unwrap();
    let cd = CoordDict::build(&data);
    assert_coorddict_correct(&data, &em, &cd);
    let keys: Vec<u64> = (0..N as u64).collect();

    let mut g = c.benchmark_group("get_categorical");
    g.bench_function("entropymap", |b| {
        b.iter(|| {
            let mut s = 0i64;
            for &k in &keys {
                s += em.get(&k).copied().unwrap_or(0);
            }
            black_box(s)
        })
    });
    g.bench_function("coorddict", |b| {
        b.iter(|| {
            let mut s = 0i64;
            for &k in &keys {
                s += cd.get(k);
            }
            black_box(s)
        })
    });
    g.finish();
}

fn footprint(_c: &mut Criterion) {
    let data = categorical_data(N, K);
    let em = MapWithDict::<u64, i64>::from_iter_with_params(data.iter().copied(), entropy_map::DEFAULT_GAMMA).unwrap();
    let cd = CoordDict::build(&data);
    let em_bytes = em.size();
    let cd_bytes = cd.footprint_bytes();
    println!(
        "\ncategorical footprint @ {}k keys / {} distinct values, bit-packed (⌈log2 K⌉={} bits/idx): entropy-map {} bytes ({:.2} bits/key) vs CoordDict {} bytes ({:.2} bits/key) — ratio {:.2}x",
        N / 1000, K, bits_for(K), em_bytes, (em_bytes as f64 * 8.0) / N as f64,
        cd_bytes, (cd_bytes as f64 * 8.0) / N as f64,
        cd_bytes as f64 / em_bytes as f64,
    );
}

criterion_group!(benches, build, get, footprint);
criterion_main!(benches);
