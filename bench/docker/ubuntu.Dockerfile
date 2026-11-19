# sangdb-bench ubuntu — the "everything plus the kitchen sink"
# option. Includes OpenSSL, sqlite, python3 with venv, plus all the
# tooling devs usually have locally. Use this when you want the
# numbers to match what your laptop reports as closely as possible.

FROM ubuntu:24.04 AS builder
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        curl build-essential pkg-config libssl-dev libsqlite3-dev \
        python3 python3-pip ca-certificates git && \
    rm -rf /var/lib/apt/lists/*
# rustup pin to the same toolchain the workspace uses (1.88.0)
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.88.0
ENV PATH=/root/.cargo/bin:$PATH

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && touch src/lib.rs && \
    cargo build --release --locked || true

COPY . .
RUN cargo build --release --locked || cargo build --release

FROM ubuntu:24.04
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates python3 && \
    rm -rf /var/lib/apt/lists/*
# rustup — copied so evals that shell out to cargo still work.
COPY --from=builder /root/.cargo /root/.cargo
ENV PATH=/root/.cargo/bin:$PATH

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
ENV SANGDB_HOST=sangdb
ENV SANGDB_PORT=8080
ENV BIOTA_LIVE_PORT=8039
ENTRYPOINT ["/bench/scripts/run-all.sh"]
CMD []
