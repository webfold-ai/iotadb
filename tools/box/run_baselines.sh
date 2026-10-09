#!/bin/sh
# tools/box/run_baselines.sh — measure rclone and s5cmd against the same store
# the S3 loop is measured against. Runs after run_bench.sh; output is appended
# to bench-results.txt on the box side and fetched back via --fetch.
#
# Usage (on the box):
#   sh tools/box/run_baselines.sh <data_dir> <endpoint> <bucket> <ak> <sk>
set -eu
DATA_DIR="$1"
EP="$2"
BUCKET="$3"
AK="$4"
SK="$5"
HOST_PORT="${EP#http://}"
HOST="${HOST_PORT%:*}"
PORT="${HOST_PORT##*:}"
OUT="${BOXRUN_WORK:-.box}/bench-baselines.txt"
: > "$OUT"

which rclone >/dev/null 2>&1 || { echo "rclone missing" | tee -a "$OUT"; }
which s5cmd >/dev/null 2>&1 || { echo "s5cmd missing — install or note as not run" | tee -a "$OUT"; }

echo "=== rclone sync (first publish equivalent) ===" | tee -a "$OUT"
start=$(date +%s.%N)
rclone sync "$DATA_DIR" ":s3,endpoint=${EP},access_key_id=${AK},secret_access_key=${SK},region=us-east-1,no_check_bucket=true,force_path_style=true:/${BUCKET}/rclone-first" --stats-one-line --stats=0s --transfers=8 --checkers=8 2>>"$OUT" || true
end=$(date +%s.%N)
elapsed=$(awk -v s="$start" -v e="$end" 'BEGIN{printf "%.3f", e-s}')
echo "rclone_first wall_seconds=${elapsed}" | tee -a "$OUT"

echo "=== rclone sync (incremental, after one extra file) ===" | tee -a "$OUT"
echo "tiny-extra-bytes" > "${DATA_DIR}/rclone-tiny-extra.txt"
start=$(date +%s.%N)
rclone sync "$DATA_DIR" ":s3,endpoint=${EP},access_key_id=${AK},secret_access_key=${SK},region=us-east-1,no_check_bucket=true,force_path_style=true:/${BUCKET}/rclone-incremental" --stats-one-line --stats=0s --transfers=8 --checkers=8 2>>"$OUT" || true
end=$(date +%s.%N)
elapsed=$(awk -v s="$start" -v e="$end" 'BEGIN{printf "%.3f", e-s}')
echo "rclone_incremental wall_seconds=${elapsed}" | tee -a "$OUT"

echo "=== s5cmd sync (if installed) ===" | tee -a "$OUT"
if which s5cmd >/dev/null 2>&1; then
  start=$(date +%s.%N)
  s5cmd --endpoint-url "$EP" --access-key "$AK" --secret-key "$SK" sync "${DATA_DIR}/" "s3://${BUCKET}/s5cmd-first/" 2>>"$OUT" || true
  end=$(date +%s.%N)
  elapsed=$(awk -v s="$start" -v e="$end" 'BEGIN{printf "%.3f", e-s}')
  echo "s5cmd_first wall_seconds=${elapsed}" | tee -a "$OUT"
  start=$(date +%s.%N)
  s5cmd --endpoint-url "$EP" --access-key "$AK" --secret-key "$SK" sync "${DATA_DIR}/" "s3://${BUCKET}/s5cmd-incremental/" 2>>"$OUT" || true
  end=$(date +%s.%N)
  elapsed=$(awk -v s="$start" -v e="$end" 'BEGIN{printf "%.3f", e-s}')
  echo "s5cmd_incremental wall_seconds=${elapsed}" | tee -a "$OUT"
else
  echo "s5cmd not installed; not run" | tee -a "$OUT"
fi

echo "=== sizes and request counts (from rustfs perspective) ===" | tee -a "$OUT"
ls -la "$DATA_DIR" | head -5 | tee -a "$OUT"
du -sh "$DATA_DIR" | tee -a "$OUT"
echo "=== end ===" | tee -a "$OUT"
