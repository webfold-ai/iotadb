# sangdb-server (iotaDB's application server): HTTP, RESP2 and Postgres wire, every durable face journaled in /data.
#
# Build from the REPOSITORY ROOT (the server is a member of the iotadb workspace and depends on the engine by path):
#     docker build -f sangdb-server/Dockerfile -t sangdb-server .
#
# The workspace's git dependencies (hashtrinity, transport, servelet) are in private Webfold repositories, so the
# build stage needs git credentials. Pass them as a BuildKit secret (a .netrc in the usual format); the secret is
# mounted for that one RUN and is not stored in any layer:
#     docker build -f sangdb-server/Dockerfile --secret id=netrc,src=$HOME/.netrc -t sangdb-server .
#
# Without credentials, build the binary on the host (`cargo build --release -p sangdb-server`, glibc, same Debian
# release as the runtime stage), copy it to .prebuilt/sangdb-server and use the prebuilt stage instead:
#     docker build -f sangdb-server/Dockerfile --build-arg BIN_SOURCE=prebuilt -t sangdb-server .
ARG BIN_SOURCE=build

FROM rust:1-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config git ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN --mount=type=secret,id=netrc,target=/root/.netrc,required=false \
    cargo build --release --locked -p sangdb-server || cargo build --release -p sangdb-server; \
    mkdir -p /out && cp target/release/sangdb-server /out/sangdb-server

FROM scratch AS prebuilt
COPY .prebuilt/sangdb-server /out/sangdb-server

FROM ${BIN_SOURCE} AS bin

FROM debian:trixie-slim AS runtime
# ca-certificates: the HTTP client's TLS support reads the system trust store. bash + grep are the health probe.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates bash grep && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin sangdb \
    && mkdir -p /data && chown sangdb:sangdb /data
COPY --from=bin /out/sangdb-server /usr/local/bin/sangdb-server

# HTTP (column/fold, vector and posting faces + /rel/write|delete|check), RESP2 (row face), Postgres wire (SQL face).
EXPOSE 8080 6379 5432

# The RESP row face and the posting face are journaled here and replayed on start. Mount a volume on it; without
# SANGDB_DATA_DIR the server refuses to start (SANGDB_EPHEMERAL=1 opts in to a RAM-only run).
ENV SANGDB_DATA_DIR=/data
VOLUME /data
USER sangdb

HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
    CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET / HTTP/1.0\\r\\n\\r\\n' >&3 && head -n1 <&3 | grep -q ' 200 '"]

ENTRYPOINT ["/usr/local/bin/sangdb-server"]
CMD ["8080", "6379", "5432"]
