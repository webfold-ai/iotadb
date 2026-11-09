# sangdb-server — Alpine-based, statically-linked (musl) build.
#
# Build from the REPOSITORY ROOT (the server is a member of the sangdb workspace and depends on the engine by path):
#     docker build -f sangdb-server/Dockerfile -t sangdb-server .
#
# Build stage: rust:1-alpine has the toolchain; musl-dev/pkgconfig cover the native deps
# (ring/rustls-native-certs pull in a C compiler for their build scripts).
FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev pkgconfig git
WORKDIR /build
COPY . .
RUN cargo build --release --locked -p sangdb-server || cargo build --release -p sangdb-server

# Runtime stage: plain Alpine, just the binary + certs (the HTTP client's TLS support needs the
# system trust store via rustls-native-certs).
FROM alpine:3.20
RUN apk add --no-cache ca-certificates
COPY --from=builder /build/target/release/sangdb-server /usr/local/bin/sangdb-server

# HTTP (column/fold, posting, vector faces + /rel/write|delete|check), RESP2 (row face),
# Postgres wire (SQL face).
EXPOSE 8080 6379 5432

# The row face (RESP2) is journaled here and replayed on start. Mount a volume on it; without SANGDB_DATA_DIR the
# server refuses to start (SANGDB_EPHEMERAL=1 opts in to a RAM-only run).
ENV SANGDB_DATA_DIR=/data
VOLUME /data

ENTRYPOINT ["/usr/local/bin/sangdb-server"]
CMD ["8080", "6379", "5432"]
