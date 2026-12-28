//! Synthetic valid SQL INSERT benchmark. Measures execution, not SQL generation,
//! protocol framing or persistence. Exact row contents checked in native table.
use iotadb::{
    sqlexec::{exec_batch, ExecOut},
    SqlTable, SqlValue,
};
use std::{
    fmt::Write,
    time::{Duration, Instant},
};
use wirefold::Table;
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let n: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let chunk: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1000);
    assert!(chunk > 0);
    let mut db: Table<String, SqlTable> = Table::new();
    exec_batch(
        &mut db,
        "CREATE TABLE t (id INTEGER, name TEXT, flag BOOLEAN)",
    )
    .unwrap();
    let mut elapsed = Duration::ZERO;
    for start in (0..n).step_by(chunk as usize) {
        let end = (start + chunk).min(n);
        let mut sql = String::from("INSERT INTO t VALUES ");
        for id in start..end {
            if id != start {
                sql.push(',');
            }
            write!(&mut sql, "({id},'héllo ''{id}''',{})", id % 2 == 0).unwrap();
        }
        let t = Instant::now();
        let out = exec_batch(&mut db, &sql).unwrap();
        elapsed += t.elapsed();
        assert_eq!(out, vec![ExecOut::RowCount((end - start) as i64)]);
    }
    let t = db.get(&"t".to_string()).unwrap();
    assert_eq!(t.rows.len(), n as usize);
    for id in 0..n {
        assert_eq!(
            t.rows.get(&id),
            Some(&vec![
                SqlValue::Num(id as i64),
                SqlValue::Str(format!("héllo '{id}'")),
                SqlValue::Bool(id % 2 == 0)
            ])
        );
    }
    let hwm = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .map(str::to_string)
        });
    println!(
        "rows={n} batch={chunk} exec_ms={:.3} verified_rows={} {}",
        elapsed.as_secs_f64() * 1000.0,
        t.rows.len(),
        hwm.as_deref().unwrap_or("VmHWM unavailable")
    );
}
