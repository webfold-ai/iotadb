//! Supply little-endian BF16, F16 and F32 files as positional arguments.
use iotadb::{sha256_bytes, ulpack};
use std::time::Instant;
fn main() {
    println!("dtype,bytes,stride,block,stored,encode_us,verified_decode_us");
    for ((dtype, w), path) in [("BF16", 2), ("F16", 2), ("F32", 4)]
        .into_iter()
        .zip(std::env::args().skip(1))
    {
        let data = std::fs::read(path).unwrap();
        for n in [65536, 262144] {
            for stride in [0, 100, 1] {
                for block in 0..3 {
                    let base = &data[n * block..n * (block + 1)];
                    let mut t = base.to_vec();
                    if stride != 0 {
                        for (i, x) in t.chunks_exact_mut(w).enumerate() {
                            if i % stride == 0 {
                                x[0] ^= 1;
                            }
                        }
                    }
                    let b = sha256_bytes(base);
                    let h = sha256_bytes(&t);
                    let now = Instant::now();
                    let z = ulpack::encode(dtype, base, &t).unwrap();
                    let enc = now.elapsed().as_micros();
                    let now = Instant::now();
                    let out = ulpack::decode(dtype, base, &b, &z, &h).unwrap();
                    let dec = now.elapsed().as_micros();
                    assert_eq!(out, t);
                    println!("{dtype},{n},{stride},{block},{},{enc},{dec}", z.len());
                }
            }
        }
    }
}
