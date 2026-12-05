//! SYNTHETIC memory journal in the legacy `.kvlog` shape, for the item 187 RSS measurement. It is not user data.
//!
//! Usage: `memory_synthetic_journal <dir> <docs> <doc_kb> <records>`; writes `<dir>/memoryfold.kvlog` the way the old
//! `memoryfold-mcp` stored it (one `S\te/<seq>\t<event json>` line per event), with markdown documents (headed
//! sections of pseudo-random Zipf-distributed words) and short records. The shape default in the measurement mirrors
//! the laptop's journal as measured by line counts only: 1,619 docs averaging 275 KB and 12,749 records.

use iotadb::memory::journal::{render_event_v3, JournalEvent, RecordDecision, KVLOG_COLL};
use std::io::Write;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn word(&mut self) -> String {
        // Zipf-ish: squaring a uniform draw concentrates mass on small indices of a 30k vocabulary.
        let u = (self.next() % 1_000_000) as f64 / 1_000_000.0;
        format!("w{:x}", (u * u * 30_000.0) as u64)
    }
    fn paragraph(&mut self, words: usize) -> String {
        (0..words).map(|_| self.word()).collect::<Vec<_>>().join(" ")
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, docs, doc_kb, records) = (
        a.get(1).expect("dir"),
        a.get(2).and_then(|v| v.parse::<usize>().ok()).unwrap_or(1619),
        a.get(3).and_then(|v| v.parse::<usize>().ok()).unwrap_or(275),
        a.get(4).and_then(|v| v.parse::<usize>().ok()).unwrap_or(12749),
    );
    std::fs::create_dir_all(dir).unwrap();
    let path = format!("{dir}/{KVLOG_COLL}.kvlog");
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&path).unwrap());
    let mut rng = Rng(0x5eed_1870_0000_0001);
    let (mut seq, mut id) = (0u64, 0usize);
    let mut emit = |ev: JournalEvent, rid: usize, out: &mut std::io::BufWriter<std::fs::File>| {
        seq += 1;
        let line = render_event_v3(seq, rid, &ev);
        writeln!(out, "S\te/{seq:012}\t{line}").unwrap();
    };
    for d in 0..docs {
        let mut text = format!("# Document {d}\n\n");
        let mut s = 0;
        while text.len() < doc_kb * 1024 {
            text.push_str(&format!("## Section {s} {}\n\n{}\n\n", rng.paragraph(3), rng.paragraph(120)));
            s += 1;
        }
        emit(JournalEvent::Doc { doc_id: format!("doc-{d}"), text: Some(text), path: None, format: "markdown".into() }, 0, &mut out);
    }
    for r in 0..records {
        let text = format!("fact {r}: {}", rng.paragraph(60));
        emit(
            JournalEvent::Record { id, decision: RecordDecision::Add, text, scope: "global".into(), source: None, session: 1 + r / 100, metadata: vec![] },
            id,
            &mut out,
        );
        id += 1;
    }
    out.flush().unwrap();
    println!("{path}: {} events, {} bytes", seq, std::fs::metadata(&path).unwrap().len());
}
