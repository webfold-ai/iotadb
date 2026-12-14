//! Cross-repository contract: the bytes the **producer** (`webfold-code-render` in webfold-webgui) writes are bytes
//! this store accepts.
//!
//! The format has one source of truth (this module's decoder) and two implementations (it, and the Rust lexer's
//! encoder). They live in different repositories, so the contract between them is a fixture:
//! `tests/fixtures/columns.json` holds four sources and, for each, the exact `SPANC1` bytes the producer emitted.
//! This test decodes every one of them. If the two ever disagree, this fails here — at the store, which is the side
//! that would refuse the write — rather than in a deployment.
//!
//! Regenerate the fixture with, in webfold-webgui:
//!   cargo run -p webfold-code-render --example column_fixture

use iotadb::codeface_spans::Column;

#[test]
fn every_column_the_producer_writes_is_one_this_store_accepts() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/columns.json");
    let text = std::fs::read_to_string(path).expect("the fixture is checked in");
    let mut cases = 0;
    let mut runs = 0;
    let mut bytes = 0;
    for (name, language, blob_len, hex) in cases_in(&text) {
        let raw = unhex(&hex);
        let column =
            Column::decode(&raw).unwrap_or_else(|e| panic!("{name}: the store refuses it: {e}"));
        assert_eq!(column.blob_len as usize, blob_len, "{name}: blob length");
        // The producer records the lexer it resolved ("rust" is requested, "Rust" is what syntect names it), so the
        // assertion is that a name is there and it is storable — the store's rule — not that it echoes the request.
        assert!(
            !column.lang.is_empty() && column.lang.is_ascii(),
            "{name}: language {language:?}"
        );
        assert!(
            !column.runs.is_empty(),
            "{name}: a column with no runs describes nothing"
        );
        // Canonical means the bytes are a function of the styling, not of how the producer grouped its runs.
        assert_eq!(column.encode(), raw, "{name}: not canonical");
        // Coverage is what the decoder already enforced; assert its arithmetic here too so the fixture is also a
        // statement about the producer's own runs.
        let covered: u64 = column.runs.iter().map(|r| u64::from(r.len)).sum();
        assert_eq!(
            covered,
            u64::from(column.blob_len),
            "{name}: the runs must cover the blob"
        );
        cases += 1;
        runs += column.runs.len();
        bytes += raw.len();
        println!(
            "{name}: {} bytes, {} runs, {} palette = {:.2} bytes/run over {} source bytes",
            raw.len(),
            column.runs.len(),
            column.palette.len(),
            raw.len() as f64 / column.runs.len() as f64,
            blob_len
        );
    }
    assert!(cases >= 4, "the fixture must keep its cases");
    assert!(runs > 0 && bytes > 0);
}

/// `(name, language, blob_len, column_hex)` for each case, in order. Deliberately a hand-rolled reader: this test
/// should not pull a JSON dependency into the crate to read a file the crate's own tests generate.
fn cases_in(text: &str) -> Vec<(String, String, usize, String)> {
    let mut out = Vec::new();
    // One case per line, so a line-oriented read is enough and the reader stays small.
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("{\"name\"") {
            continue;
        }
        let name = field(line, "\"name\":").expect("name");
        let language = field(line, "\"language\":").expect("language");
        let blob_len = number(line, "\"blob_len\":").expect("blob_len");
        let hex = field(line, "\"column_hex\":").expect("column_hex");
        out.push((name, language, blob_len, hex));
    }
    out
}

fn quoted(after: &str) -> Option<String> {
    let rest = after.trim_start().strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn field(object: &str, key: &str) -> Option<String> {
    let at = object.find(key)? + key.len();
    quoted(&object[at..])
}

/// A number after `key`; the fixture writes lengths unquoted, as JSON numbers.
fn number(object: &str, key: &str) -> Option<usize> {
    let at = object.find(key)? + key.len();
    let rest = object[at..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect()
}
