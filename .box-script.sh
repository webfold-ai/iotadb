cargo test -p iotadb --lib 2>&1 | grep -E "^error|test result|FAILED|panicked|edge_reachability"
cargo test -p iotadb-server --lib 2>&1 | grep -E "^error|test result|FAILED|panicked|snapshot_reports"
cargo build -p iotadb-server 2>&1 | grep -E "^error|Finished"
df -Pm / | tail -1
