#!/bin/sh -e
# The ClickHouse GROUP BY comparison — run once a clickhouse binary is available.
#   ./scripts/groupby-clickhouse.sh <clickhouse-binary> <n> <cardinality>
# Generates the IDENTICAL dataset our `groupby` example uses (same splitmix keys) as a TSV, then
# times `clickhouse local` GROUP BY on it. Compare its ns/row to `groupby ours <n> <card>`.
CH="${1:-clickhouse}"; N="${2:-20000000}"; CARD="${3:-20000000}"
TSV="/tmp/gb_${N}_${CARD}.tsv"
# emit the shared dataset from our example (writes the TSV, backend run is incidental)
cargo run --release -p hashtrinity --example groupby -- ours "$N" "$CARD" 1 "$TSV" >/dev/null
echo "# clickhouse GROUP BY over $N rows / $CARD cardinality ($TSV)"
# FORMAT Null = compute the aggregation, discard output (pure build cost, like ours).
/usr/bin/time -v "$CH" local --query \
  "SELECT k, count(*) FROM file('$TSV', TSV, 'k UInt64') GROUP BY k FORMAT Null" 2>&1 \
  | grep -E "Elapsed|Maximum resident|rows/s" || true
echo "# our number for the same workload:"
cargo run --release -p hashtrinity --example groupby -- ours "$N" "$CARD" 3 2>/dev/null | awk '$1=="R"'
