//! tests/store.rs — hashtrinity Table round-trip + insert throughput.

use hashtrinity::Table;
use iotadb_bench_store::{insert_rows, sum_numeric};

#[test]
fn table_round_trip() {
    let (_ns, t) = insert_rows(1000);
    assert_eq!(t.len(), 1000);
    assert!(t.get(&"r0:c0".to_string()).is_some());
}

#[test]
fn sum_numeric_handles_string_fields() {
    // Every value is "v-N" which doesn't parse as f64 — sum must be 0.
    let (_ns, t) = insert_rows(500);
    let s = sum_numeric(&t);
    assert_eq!(s, 0.0);
}

#[test]
fn sum_numeric_handles_numbers() {
    let mut t = Table::new();
    t.insert("k1".into(), "10".into());
    t.insert("k2".into(), "20.5".into());
    t.insert("k3".into(), "garbage".into());
    assert_eq!(sum_numeric(&t), 30.5);
}
