# Partial Apeiron-backed JOIN rerun — 2026-12-31 (Australia/Hobart)

This is a **fresh component-only execution**, not full iotaDB or current Apeiron 0.5.0. Used cached iotaDB example `bench/crates/iotadb-bench-analytical/examples/join_hash.rs` at `c6813d716f24557fb320775e2380622d335ab74d` unmodified (SHA256 27c9a4d9c99f7f081ba681681a9f5351fa987339b73656b2e8ca808c88341d54); copied into isolated minimal package to avoid the offline workspace missing Criterion. Wirefold v0.2.1 at `2e45322947c5883f6202728778f16807feb873af` path dependency with codec/derive/validate/syntax/error features, resolving Apeiron v0.2.0 `e98d525f3cbe10f8a2a93bf21af235bfc750235e`. Comparison hashbrown 0.17.1, foldhash 0.2.0 (not original 0.15/0.1 baseline). Cargo release default profile, Rust 1.97.0, Intel Xeon Platinum 8573C, reported 9 logical CPUs, ~10.2 GB MemTotal, variable shared host load (post-run 8.75 / 5.78 / 3.39). No quiet-host control, per-phase minima from 3 measured reps after warmup; three separate processes per arm; sequence ours/hb/hb/ours/ours/hb at each size. Do not market as current-stack speedup. Correctness assertion exact hit count passes all 12 processes. Build phase loses to hashbrown on both sizes; probe varies.

Command: `cargo build --release --offline`; then executable `$arm $build $probe 3`. Source above. Cargo.lock SHA256 5514f34bda6bd097b55cb361831743ca3eafea57947c603a48b259171b2d38fe. Binary SHA256 5502403895ca77ac32389c093dc6038b809d1d93ce6b739bcb5df4d75bdb989d. Full current suite blocked by missing Criterion on the cached checkout and current repository checkout authentication; no old numbers are relabelled.

Raw stdout (R: best build/probe ns/key, M: process VmHWM KiB and matches, includes workload buffers):

```
R ours join 200000 1000000 build 219.757 probe 163.689
M ours join 14912 500471
R hb join 200000 1000000 build 96.318 probe 169.259
M hb join 14956 500471
R hb join 200000 1000000 build 77.421 probe 160.892
M hb join 14920 500471
R ours join 200000 1000000 build 261.135 probe 101.652
M ours join 14912 500471
R ours join 200000 1000000 build 271.849 probe 89.877
M ours join 14920 500471
R hb join 200000 1000000 build 73.149 probe 109.360
M hb join 14920 500471
R ours join 1000000 5000000 build 264.063 probe 111.623
M ours join 82820 2501333
R hb join 1000000 5000000 build 247.962 probe 86.783
M hb join 82840 2501333
R hb join 1000000 5000000 build 93.988 probe 53.807
M hb join 82796 2501333
R ours join 1000000 5000000 build 545.738 probe 85.756
M ours join 82808 2501333
R ours join 1000000 5000000 build 477.363 probe 143.321
M ours join 82768 2501333
R hb join 1000000 5000000 build 136.701 probe 86.672
M hb join 82692 2501333
```
