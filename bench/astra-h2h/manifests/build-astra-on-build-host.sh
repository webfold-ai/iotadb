#!/usr/bin/env bash
# Build slackhq/astra from source on the shared build host (ctown-admin@10.0.63.10).
#
# WHY: slackhq/astra publishes NO container image.
#   - docker.io namespace "slackhq" contains exactly one repository ("slack"): no astra.
#   - docker.io/kaldb/kaldb:latest (sha256:ca854714302d4ae20c984954864dd1e314230ddbf2164d78300429d975f9c306)
#     is NOT the Astra application: its OCI config carries
#     org.opencontainers.image.base.name=scratch / source=docker-alpine and one 4.2 MB layer,
#     i.e. it is a plain Alpine 3.25.0 base image pushed under the old project name.
#   - ghcr.io/slackhq/astra refuses anonymous pulls (DENIED).
# So the faithful Astra is the source tree at a pinned commit, built exactly as upstream CI does
#   (.github/workflows/maven.yml: `mvn -B package -DskipTests --file pom.xml`, JDK 21 corretto).
# The shaded astra.jar is a non-image artefact: it is streamed to the cluster and run there under
# a digest-pinned eclipse-temurin:21-jre image (Astra compiles with --enable-preview for Java 21,
# so the runtime JDK major version must be 21).
#
# Usage (on the build host):  bash build-astra-on-build-host.sh <astra-commit-sha>
set -euo pipefail

SHA=${1:?usage: build-astra-on-build-host.sh <astra-commit-sha>}
D=${ASTRA_BUILD_DIR:-/home/ctown-admin/factory/astra-h2h}
SRC="$D/src"
M2="$D/m2"
LOG="$D/build-astra-$SHA.log"

mkdir -p "$SRC" "$M2"
exec > >(tee "$LOG") 2>&1
echo "== $(date -u +%FT%TZ) building slackhq/astra@$SHA in $D"

# 1. source at the pinned commit (tarball of the exact sha, not a branch head)
if [ ! -d "$SRC/astra-src" ]; then
  curl -fsSL --max-time 300 "https://codeload.github.com/slackhq/astra/tar.gz/$SHA" -o "$SRC/astra-src.tar.gz"
  tar -xzf "$SRC/astra-src.tar.gz" -C "$SRC"
  mv "$SRC/astra-$SHA" "$SRC/astra-src"
fi
echo "source tree: $SRC/astra-src"

# 2. build exactly as upstream CI does, inside the maven:3-amazoncorretto-21 image (JDK 21)
docker run --rm \
  -v "$SRC/astra-src:/work" \
  -v "$M2:/root/.m2" \
  -w /work \
  maven:3-amazoncorretto-21 \
  mvn -B -DskipTests -pl astra package --file pom.xml

# 3. pin the artefact
#    The shaded jar is astra/target/astra.jar (~160 MB). The target directory also holds the thin
#    module jar (astra-0.1-SNAPSHOT.jar, ~100 kB) and the pre-shade original-* jar, so "the first
#    jar that is not original-*" picks the wrong file; select the shaded jar explicitly and refuse
#    to continue unless it has the expected size.
SHADED="$SRC/astra-src/astra/target/astra.jar"
if [ ! -f "$SHADED" ]; then
  echo "FATAL: the shaded jar $SHADED does not exist; the build did not produce astra.jar" >&2
  ls -la "$SRC/astra-src/astra/target/" >&2 || true
  exit 1
fi
SIZE=$(stat -c %s "$SHADED")
if [ "$SIZE" -lt 100000000 ]; then
  echo "FATAL: $SHADED is only $SIZE bytes - that is not the shaded uber-jar" >&2
  exit 1
fi
cp "$SHADED" "$D/astra.jar"
cp "$SRC/astra-src/config/config.yaml" "$D/config.yaml"
sha256sum "$D/astra.jar" "$D/config.yaml"
ls -la "$D/astra.jar"
echo "EXPECTED_SHA256=${ASTRA_JAR_SHA256:-08d1324b477bcfd3bfaff05326e636aabb7c358f661e9079a7799bfdce8304c2}"
echo "compare the printed sha256 with EXPECTED_SHA256 above (the value the benchmark pins)"

# 4. the upstream tree hash for provenance
git -C "$SRC/astra-src" rev-parse HEAD 2>/dev/null || echo "(no .git: tarball source)"
echo "== done $(date -u +%FT%TZ) jar at $D/astra.jar"
