# iotadb-bench debian-slim — larger base but glibc. Some Rust crates
# pull in C libraries (ring, native-tls, libsqlite3-sys) that don't
# always cross-compile cleanly to musl. Use this image when you need
# iotadb's optional Spicedb support or system sqlite.
#
# Numbers bench/docker/note.txt cross-references what changes
# between alpine and debian-slim — should be within run-to-run noise.

FROM rust:1-slim-bookworm AS builder
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        pkg-config libssl-dev libsqlite3-dev python3 ca-certificates && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /build

COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && touch src/lib.rs && \
    cargo build --release --locked || true

COPY . .
RUN cargo build --release --locked || cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates python3 && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /bench
COPY --from=builder /build/target/release /bench/target/release
COPY --from=builder /build/scripts /bench/scripts
COPY --from=builder /build/benches /bench/benches
COPY --from=builder /build/eval /bench/eval
COPY --from=builder /build/crates /bench/crates
COPY --from=builder /build/results /bench/results
COPY --from=builder /build/Cargo.toml /bench/Cargo.toml
COPY --from=builder /build/Cargo.lock /bench/Cargo.lock

ENV RUST_LOG=info
ENV IOTADB_HOST=iotadb
ENV IOTADB_PORT=8080
ENV BIOTA_LIVE_PORT=8039
ENTRYPOINT ["/bench/scripts/run-all.sh"]
CMD []
