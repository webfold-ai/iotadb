//! **The measurement the task asks for**: what a seal of N rows costs — time and bytes.
//!
//! This file deliberately uses NO API that the fix introduced, so the same measurement can be
//! taken before and after the change: the numbers are comparable because the measurement is.
//!
//! Run it with `--nocapture` to see the numbers:
//!
//! ```text
//! cargo test -p iotadb --test seal_measurement -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use iotadb::{seal_to_dir, Lorelake};
use wirefold::codec::syntax::{Atom, SyntaxTerm};

const CHUNK: (usize, usize, usize) = (64, 256, 1024);
/// The row count the task's measurement is taken at.
const ROWS: usize = 1_000;

fn scratch(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("measure-{name}"));
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

fn s(v: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(v.to_string()))
}

fn lake_with(rows: usize) -> Lorelake {
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    for i in 0..rows {
        let term = SyntaxTerm::Bu(vec![
            ("name".into(), s(&format!("Alpha Beta{i}"))),
            ("note".into(), s("a note\twith a tab\nand a newline")),
            (
                "weight".into(),
                SyntaxTerm::B(Atom::Num(format!("{}", 0.1 + i as f64))),
            ),
        ]);
        lake.put_row("entity", &format!("e{i}"), &term);
    }
    lake
}

/// The bytes on disk under `dir`, and how many files there are.
fn on_disk(dir: &Path) -> (u64, usize) {
    let mut bytes = 0;
    let mut files = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                files += 1;
                bytes += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (bytes, files)
}

#[test]
fn what_a_seal_of_n_rows_costs() {
    let lake = lake_with(ROWS);
    let dir = scratch("seal").join("lake");

    let started = Instant::now();
    let report = seal_to_dir(&lake, &dir).expect("the seal succeeds");
    let elapsed = started.elapsed();

    let (bytes, files) = on_disk(&dir);
    let index = std::fs::read(dir.join("manifests"))
        .map(|b| b.len())
        .unwrap_or(0);

    println!(
        "MEASURE rows={ROWS} seal_ms={:.3} bytes_written={} chunks_written={} chunks_skipped={} \
         versions={} disk_bytes={bytes} disk_files={files} index_bytes={index}",
        elapsed.as_secs_f64() * 1000.0,
        report.bytes_written,
        report.chunks_written,
        report.chunks_skipped,
        report.versions,
    );
}
