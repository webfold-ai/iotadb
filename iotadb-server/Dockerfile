# iotadb-server (iotaDB's application server): HTTP, RESP2 and Postgres wire, every durable face journaled in /data.
#
# Build from the REPOSITORY ROOT (the server is a member of the iotadb workspace and depends on the engine by path):
#     docker build -f iotadb-server/Dockerfile -t iotadb-server .
#
# The workspace's git dependencies are public (the webfold-ai organisation, pinned by revision) and the rest come
# from crates.io, so the build stage needs no credentials. The optional BuildKit secret below (a .netrc in the usual
# format) is only for a build from a checkout whose git dependencies are not all public; it is mounted for that one RUN
# and is not stored in any layer:
#     docker build -f iotadb-server/Dockerfile --secret id=netrc,src=$HOME/.netrc -t iotadb-server .
#
# To skip the in-image build, build the binaries on the host (`cargo build --release -p iotadb-server --bins`, glibc, same Debian
# release as the runtime stage), copy iotadb-server AND iotadb-blob-gc to .prebuilt/ and use the prebuilt stage instead:
#     docker build -f iotadb-server/Dockerfile --build-arg BIN_SOURCE=prebuilt -t iotadb-server .
ARG BIN_SOURCE=build

FROM rust:1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config git ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN --mount=type=secret,id=netrc,target=/root/.netrc,required=false \
    cargo build --release --locked -p iotadb-server || cargo build --release -p iotadb-server; \
    mkdir -p /out && cp target/release/iotadb-server /out/iotadb-server && cp target/release/iotadb-blob-gc /out/iotadb-blob-gc

FROM scratch AS prebuilt
COPY .prebuilt/iotadb-server /out/iotadb-server
COPY .prebuilt/iotadb-blob-gc /out/iotadb-blob-gc

FROM ${BIN_SOURCE} AS bin

FROM debian:trixie-slim AS runtime
# ca-certificates: the HTTP client's TLS support reads the system trust store. bash + grep are the health probe.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates bash grep && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin iotadb \
    && mkdir -p /data && chown iotadb:iotadb /data
COPY --from=bin /out/iotadb-server /usr/local/bin/iotadb-server
# The blob face's OFFLINE garbage collector (docs/BLOB.md "Garbage"). Run it with the server container STOPPED (it takes the store's lock):
#     docker run --rm -v <volume>:/data --entrypoint iotadb-blob-gc <image> /data --dry-run
COPY --from=bin /out/iotadb-blob-gc /usr/local/bin/iotadb-blob-gc

# HTTP (column/fold, vector and posting faces + /rel/write|delete|check), RESP2 (row face), Postgres wire (SQL face).
EXPOSE 8080 6379 5432

# The RESP row face and the posting face are journaled here and replayed on start. Mount a volume on it; without
# IOTADB_DATA_DIR the server refuses to start (IOTADB_EPHEMERAL=1 opts in to a RAM-only run). It also refuses to start without
# IOTADB_KLEIS_DIR + IOTADB_AUTH_TENANT (every face needs a kleis key) and listens on loopback unless
# IOTADB_BIND plus IOTADB_ALLOW_NON_LOOPBACK_BIND say otherwise: pass those at run time, they are not baked in. The health
# check below accepts any HTTP answer (an unauthenticated GET / is a 401 by design).
ENV IOTADB_DATA_DIR=/data
VOLUME /data
USER iotadb

HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
    CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET / HTTP/1.0\\r\\n\\r\\n' >&3 && head -n1 <&3 | grep -q '^HTTP/'"]

ENTRYPOINT ["/usr/local/bin/iotadb-server"]
CMD ["8080", "6379", "5432"]
