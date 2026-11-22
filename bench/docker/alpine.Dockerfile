# iotadb-bench alpine — small reproducible bench image.
#
# Why alpine
# ----------
# - ~5 MB base → faster CI cache, faster cold pulls.
# - musl libc. Most Rust code compiles to a static-musl binary that
#   works anywhere. We bench the SAME binary across images.
# - Same Rust 1.x toolchain as biota-sheets, so numbers are comparable.
#
# Build
# -----
#   docker build -f docker/alpine.Dockerfile -t iotadb-bench:alpine .
#   docker run --rm -v $(pwd)/results:/bench/results \
#       -e IOTADB_HOST=iotadb iotadb-bench:alpine
#
# Mount points
# ------------
# /bench/results  - written by run-all.sh; results/aggregated etc go here
# /bench/repo     - the iotadb-bench source itself (this container bakes it in)

FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev pkgconfig git bash python3
WORKDIR /build

# Cache cargo registry in a separate layer so source changes don't
# invalidate the registry-fetch layer.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && touch src/lib.rs && \
    cargo build --release --locked || true

# Now bring in real source.
COPY . .
RUN cargo build --release --locked || cargo build --release

# Runtime stage: only what we need to actually run a bench.
# We keep cargo + python3 around because collect.py + the eval runner
# are first-class. Without them the container can only run microbenches.
FROM alpine:3.20
RUN apk add --no-cache ca-certificates bash python3 rust cargo
WORKDIR /bench
COPY --from=builder /build/target/release /bench/target/release
COPY --from=builder /build/scripts /bench/scripts
COPY --from=builder /build/benches /bench/benches
COPY --from=builder /build/eval /bench/eval
COPY --from=builder /build/crates /bench/crates
COPY --from=builder /build/results /bench/results
COPY --from=builder /build/Cargo.toml /bench/Cargo.toml
COPY --from=builder /build/Cargo.lock /bench/Cargo.lock

# Default: run the orchestrator. Override with `docker run ... crdt_correctness`
# to run one bench.
ENV RUST_LOG=info
ENV IOTADB_HOST=iotadb
ENV IOTADB_PORT=8080
ENV BIOTA_LIVE_PORT=8039
ENTRYPOINT ["/bench/scripts/run-all.sh"]
CMD []
