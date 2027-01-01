# Incremental packed projections

The caller owns authorization, the approved locations, expected content root, feed revision and current head. A snapshot seeds the packed ref. For subsequent ordered edits, Lease binds a DRISL object to scope, parent, recipe and revision. FISL supplies candidate locations. Use a bounded fetcher with redirects disabled. Persist the seal before acknowledging and fence revisions in the consumer even on no-ops. A recipe rotation needs a complete snapshot. This crate is opt-in and does not automatically switch other consumers to sparse delivery.

From the checkout root run `cargo --config .cargo/crew.toml build --manifest-path crew-stream/Cargo.toml --profile crew`. This native benchmark profile uses panic abort. In an empty working directory run the resulting crew-stream binary with `first`, then `restart`. Set CREW_SIZE=100000. For full input enumeration repeat both processes in another empty directory with CREW_SCAN=1. For the optional comparator run `CREW_SIZES=100000 python scripts/bench-cocoindex-buckets.py` with CocoIndex 1.4.1 installed. The separate packed script also memoizes individual keys and exhausted memory here.

## Local measurements on 2 January 2027

One successful run per column in ms. Host contention was severe. These samples do not estimate production latency.

| Phase | Full enumeration | Sparse after seed | CocoIndex bucket memo |
|---|---:|---:|---:|
| Initial |16730.690|21113.719|4111.71|
| Repeat |844.961|5.958|1845.00|
| Single |4575.508|487.177|2121.87|
| Group of ten |7048.624|1081.132|2797.48|
| Retraction value |2687.015|1470.795|3605.97|
| Unsubscribe |1818.169|411.783|5515.23|
| Reopen |7006.093|830.086|2725.69|
| Allocated regular file bytes |6279168|6279168|3047424|

The two Rust initial loads execute the same algorithm. Timing variation there illustrates the noise. Rust used an isolated opt-level 2 benchmark and packed path with equivalent inline grouping, cached unoptimized iotaDB core and a Wirefold content subset with unrelated adapters excluded. The full optimized dependency graph was killed. DRISL bytes were served in process. The driver starts with prepared inputs, includes changed-head seals, and verifies the entire materialized output outside timing. The restart measures local reopen and replay, excluding process launch. The application must still obtain the expected cursor and authorized changes.

CocoIndex updated persistent local state and 256 JSON targets. It regrouped all inputs and rematerialized touched buckets. A single edit rewrote 404 rows. The sparse path used one producer callback plus a bucket rewrite. Both verified the same target values. Counts in the raw logs have these different meanings. Storage formats, history retention and sync semantics differ. The modified input path removes a source scan, not all storage or metadata costs.

## Reproduction of checks

Run `cargo test --locked -j1 --manifest-path crew-stream/verify/Cargo.toml` for the 10,206 finite cases and 512 Proptest cases without compiling the storage stack. Append `--features hegel-tests` to include Hegel. From crew-stream/verify run `rustc -O --edition 2021 schedule_bench.rs -o schedule && ./schedule > rerun.csv && python max_t.py rerun.csv`. The 108 paired measurements isolate scheduling. Twelve seed blocks cross three sizes by three edit counts. Exact max-T uses all 4096 joint sign flips of log time ratios and bucket count differences, assuming symmetric independent blocks. Fixed alternating order and shared host noise limit inference. These tests do not establish a service-level effect.

Everystate 0.4.14 checked Delivery.tla with Delivery.cfg through revision 8, 378 generated states, 162 distinct, depth 19. Run `everystate Delivery.tla` then use `-config Parent.cfg` and `-config Scope.cfg` separately before the module. The deliberate mutations violate Exact and NoRevokedCommit respectively. This bounded model assumes serial commits and does not prove Rust, storage durability or network behavior.
