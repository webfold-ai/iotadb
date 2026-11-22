# biota-live docker image, used by docker-compose to stand up the
# spreadsheet server alongside iotadb-server.
#
# Build context: ../../../../ (so it can reach ../../biota/).

FROM rust:1-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev git && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN cargo build --release --manifest-path biota/Cargo.toml \
    -p biota-sheets --bin biota-live --features xlsx

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates && \
    rm -rf /var/lib/apt/lists/*
COPY --from=builder /build/target/release/biota-live /usr/local/bin/biota-live

# Hard-coded seed data so the bench has stable starting rows. The
# same data is also committed under /bench/eval/sample-data.json so
# tests outside Docker can use the same baseline.
COPY docker/sample-data.json /bench/sample-data.json

ENV BIOTA_PORT=8039
ENV BIOTA_DATA=/bench/sample-data.json
EXPOSE 8039
ENTRYPOINT ["/usr/local/bin/biota-live"]
CMD ["127.0.0.1:8039", "/bench/sample-data.json", "--no-persist"]
