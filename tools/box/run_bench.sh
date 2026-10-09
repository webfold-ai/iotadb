#!/bin/sh
# tools/box/run_bench.sh — the on-box driver. Spins up rustfs, copies the real
# Tantivy 0.26 index into the box's BOXRUN_WORK, builds the example, runs it,
# then runs the baselines. Cleans up the g4- rustfs container+volume at the
# end.
#
# Run with `box-run <repo> -- sh tools/box/run_bench.sh` (see CLAUDE.md /
# repo README for the box-run wrapper). The shell-quoting rule: no single quotes
# inside the run-bench invocation — put logic in this script.
set -eu

# Pick a free high port (avoid clashing with other agents' boxes on this host).
PORT="${G4_PORT:-19000}"
# Throwaway credentials. NEVER committed; the box's $BOXRUN_WORK is rsync
# --delete'd but the brief says "keep only inside your box-side $BOXRUN_WORK".
AK="g4ak-$$"
SK="g4sk-$$"
BUCKET="g4-sangdb"
EP="http://127.0.0.1:${PORT}"

WORK="${BOXRUN_WORK:-.box}"
mkdir -p "$WORK"
RESULTS="$WORK/bench-results.txt"
: > "$RESULTS"

# 1) source data: the real Tantivy 0.26 index. The brief authorizes copying
# it from the box side into $BOXRUN_WORK.
SRC="/home/user-admin/factory/g2a-run/lanes/search-benchmark-game/engines/tantivy-0.26/idx"
DATA="$WORK/tantivy-idx"
if [ -d "$SRC" ]; then
  rm -rf "$DATA"
  mkdir -p "$DATA"
  cp -r "$SRC/." "$DATA/"
else
  echo "Tantivy source index not found at $SRC; aborting" | tee -a "$RESULTS"
  exit 1
fi
echo "source: $(du -sh "$DATA" | awk '{print $1}') across $(find "$DATA" -type f | wc -l) files" | tee -a "$RESULTS"

# 2) start rustfs in the background (loopback only, g4- prefix).
sh tools/box/run_rustfs.sh start "$PORT" g4-rustfs-data "$AK" "$SK" 2>>"$RESULTS"
trap 'sh tools/box/run_rustfs.sh stop "$PORT" g4-rustfs-data 2>>"$RESULTS" || true' EXIT

# 3) build the example. The brief says "Build only what you need (cargo test
# --lib for your module, and your example)".
echo "=== cargo build --example g4_s3_loop_bench --release ===" | tee -a "$RESULTS"
cargo build --example g4_s3_loop_bench --release 2>&1 | tail -20 | tee -a "$RESULTS"

# 4) install s5cmd into BOXRUN_TOOLS (user-level, no sudo). If it fails we
# note "not run" per the brief.
S5CMD="${BOXRUN_TOOLS:-.box/../.tools}/s5cmd"
mkdir -p "$(dirname "$S5CMD")"
if [ ! -x "$S5CMD" ]; then
  echo "=== installing s5cmd into $S5CMD ===" | tee -a "$RESULTS"
  curl -fsSL --max-time 60 -o "$S5CMD.tmp" \
    "https://github.com/peak/s5cmd/releases/download/v2.2.2/s5cmd_2.2.2_Linux-64bit.tar.gz" 2>>"$RESULTS" || true
  if [ -s "$S5CMD.tmp" ]; then
    tar -xzf "$S5CMD.tmp" -C "$(dirname "$S5CMD")" s5cmd 2>>"$RESULTS" || true
    mv "$(dirname "$S5CMD")/s5cmd" "$S5CMD" 2>/dev/null || true
    rm -f "$S5CMD.tmp"
  fi
fi
chmod +x "$S5CMD" 2>/dev/null || true
export PATH="$(dirname "$S5CMD"):$PATH"

# 5) record box load before, run the example, record load after, then run
# baselines. Repeat 5x as the brief requires; report median and min.
LOAD_BEFORE=$(cut -d' ' -f1 /proc/loadavg)
echo "load_before=$LOAD_BEFORE" | tee -a "$RESULTS"

WALLS_FIRST=""
WALLS_INCR=""
for RUN in 1 2 3 4 5; do
  echo "=== RUN $RUN: S3 loop (g4_s3_loop_bench) ===" | tee -a "$RESULTS"
  # Reset the bucket between runs so first-publish numbers are reproducible.
  # (rustfs allows a docker-exec rm; we use s5cmd to delete the prefix
  # non-destructively when available, fall back to a fresh container restart.)
  if [ -x "$S5CMD" ]; then
    "$S5CMD" --endpoint-url "$EP" --access-key "$AK" --secret-key "$SK" \
      rm --recursive "s3://${BUCKET}/chunks/" "s3://${BUCKET}/manifests/" "s3://${BUCKET}/refs/" \
      2>>"$RESULTS" || true
  else
    sh tools/box/run_rustfs.sh stop "$PORT" g4-rustfs-data 2>>"$RESULTS" || true
    sh tools/box/run_rustfs.sh start "$PORT" g4-rustfs-data "$AK" "$SK" 2>>"$RESULTS"
  fi
  OUT="$WORK/run-${RUN}.txt"
  timeout 600 ./target/release/examples/g4_s3_loop_bench "$EP" "$BUCKET" "$AK" "$SK" "$DATA" > "$OUT" 2>&1 || true
  cat "$OUT" | tee -a "$RESULTS"
  # Pick out the per-run wall times for the first-publish scenario.
  W_FIRST=$(grep '^SCENARIO_A first_publish' "$OUT" | sed -E 's/.*wall=([0-9]+)ms.*/\1/')
  W_INCR=$(grep '^SCENARIO_B incremental_publish' "$OUT" | sed -E 's/.*wall=([0-9]+)ms.*/\1/')
  WALLS_FIRST="$WALLS_FIRST $W_FIRST"
  WALLS_INCR="$WALLS_INCR $W_INCR"
done
echo "WALLS_FIRST=$WALLS_FIRST" | tee -a "$RESULTS"
echo "WALLS_INCR=$WALLS_INCR" | tee -a "$RESULTS"

# 6) baselines
echo "=== baselines (rclone + s5cmd) ===" | tee -a "$RESULTS"
sh tools/box/run_baselines.sh "$DATA" "$EP" "$BUCKET" "$AK" "$SK" 2>>"$RESULTS"

LOAD_AFTER=$(cut -d' ' -f1 /proc/loadavg)
echo "load_after=$LOAD_AFTER" | tee -a "$RESULTS"

echo "=== cargo test --lib (s3_loop unit tests) ===" | tee -a "$RESULTS"
cargo test --lib s3_loop 2>&1 | tail -30 | tee -a "$RESULTS"

echo "=== end ===" | tee -a "$RESULTS"
