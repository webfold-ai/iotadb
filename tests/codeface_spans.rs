//! Public-API test for the span column: the format, the store, and the tree field that names it.
//!
//! What this proves: a lexer's output survives the round trip through the store unchanged, a commit can name it
//! without copying it, an unchanged column is not rewritten, and every malformed input is refused by a decoder
//! that never repairs. What it does not prove: that the runs are *correct* highlighting — that is the lexer's
//! test, in the crate that owns the lexer.

use iotadb::codeface::{self, Change, CodeError, FORMAT};
use iotadb::codeface_spans::{self, Column, ColumnError, Run, Style, MAX_BLOB};
use iotadb::{Lorelake, Note};

fn new_lake() -> Lorelake {
    Lorelake::new(4096, 65_536, 262_144)
}

fn style(fg: [u8; 3], bg: [u8; 3], font: u8) -> Style {
    Style { fg, bg, font }
}

/// Three runs covering 12 bytes: the smallest column that is not degenerate.
fn column() -> Column {
    Column {
        blob_len: 12,
        lang: "Rust".into(),
        theme: "base16-ocean.dark".into(),
        palette: vec![
            style([0xb4, 0x8e, 0xad], [0x2b, 0x30, 0x3b], 0),
            style([0xc0, 0xc5, 0xce], [0x2b, 0x30, 0x3b], 0),
        ],
        runs: vec![
            Run { start: 0, len: 3, style: 0 },
            Run { start: 3, len: 6, style: 1 },
            Run { start: 9, len: 3, style: 0 },
        ],
    }
}

#[test]
fn a_column_round_trips_and_is_ten_bytes_per_run() {
    let c = column();
    let bytes = c.encode();
    assert_eq!(&bytes[..7], b"SPANC1\0");
    assert_eq!(Column::decode(&bytes).unwrap(), c, "decode must return exactly what encode was given");
    assert_eq!(
        codeface_spans::encoded_len_for(&c),
        bytes.len(),
        "the length function and the encoder must agree"
    );
    // The marginal cost of a run is what matters: the header and the palette are paid once per file, and a small
    // fixture is mostly header. So compare two columns that differ only in run count.
    let mut many = column();
    many.blob_len = 1200;
    many.runs = (0..100).map(|i| Run { start: i * 12, len: 12, style: (i % 2) as u16 }).collect();
    let mut fewer = many.clone();
    fewer.runs.truncate(1);
    fewer.runs[0].len = 1200;
    let marginal = ((many.encode().len() - fewer.encode().len()) as f64) / 99.0;
    assert_eq!(marginal, 10.0, "a run costs exactly ten bytes");
    println!(
        "column: 12 bytes = {} bytes for {} runs; 1200 bytes = {} bytes for 100 runs ({marginal:.0} bytes/run marginal)",
        bytes.len(),
        c.runs.len(),
        many.encode().len()
    );
}

#[test]
fn every_malformed_column_is_refused_by_name() {
    let good = column().encode();
    // magic
    let mut bad = good.clone();
    bad[0] = b'X';
    assert_eq!(Column::decode(&bad), Err(ColumnError::NotAColumn));
    // truncated body, and trailing bytes
    assert_eq!(Column::decode(&good[..good.len() - 1]), Err(ColumnError::Truncated));
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(Column::decode(&trailing), Err(ColumnError::Truncated));

    // A run that overlaps the previous one, one that is empty, one past the end — and one that leaves a gap,
    // which is a different rule (coverage) because it is a different mistake.
    for (start, len) in [(2u32, 1u32), (0, 0), (10, 9)] {
        let mut c = column();
        c.runs[1] = Run { start, len, style: 1 };
        assert!(
            matches!(Column::decode(&c.encode()), Err(ColumnError::BadRun(_))),
            "run {start}+{len} must be refused"
        );
    }
    let mut gap = column();
    gap.runs[1] = Run { start: 4, len: 5, style: 1 };
    assert_eq!(Column::decode(&gap.encode()), Err(ColumnError::NotCovering));

    // a style the palette does not have
    let mut c = column();
    c.runs[0].style = 9;
    assert_eq!(Column::decode(&c.encode()), Err(ColumnError::BadStyle(0)));

    // runs that do not cover the blob
    let mut c = column();
    c.blob_len = 13;
    assert_eq!(Column::decode(&c.encode()), Err(ColumnError::NotCovering));

    // a blob longer than the highlighter's own bound
    let mut c = column();
    c.blob_len = (MAX_BLOB + 1) as u32;
    assert!(matches!(Column::decode(&c.encode()), Err(ColumnError::OutOfRange(_))));

    // a font flag the format does not define
    let mut c = column();
    c.palette[0].font = 0b1000;
    assert!(matches!(Column::decode(&c.encode()), Err(ColumnError::OutOfRange(_))));

    // non-canonical: two adjacent runs in the same style are one run, so the bytes are not the column's
    let mut c = column();
    c.runs[1].style = 0;
    assert_eq!(Column::decode(&c.encode()), Err(ColumnError::NotCanonical));
}

#[test]
fn a_column_is_stored_once_and_read_back_by_address() {
    let mut lake = new_lake();
    let c = column();
    let first = codeface_spans::put_column(&mut lake, &c);
    let again = codeface_spans::put_column(&mut lake, &c);
    assert_eq!(first, again, "the address is the content, so storing twice stores nothing new");
    assert_eq!(codeface_spans::read_column(&lake, &first).unwrap(), c);
    let mut other = c.clone();
    other.runs[2].style = 1;
    assert_ne!(codeface_spans::put_column(&mut lake, &other), first, "different runs, different address");
    assert!(codeface_spans::read_column(&lake, &"0".repeat(64)).is_err(), "a missing address is an error");
}

#[test]
fn a_commit_names_the_column_and_a_reader_finds_it_from_the_tree() {
    let mut lake = new_lake();
    let bytes = b"let x = 1;\n";
    // One run, one style: the palette must hold only the styles the runs use.
    let mut c = column();
    c.blob_len = bytes.len() as u32;
    c.palette = vec![column().palette[1]];
    c.runs = vec![Run { start: 0, len: bytes.len() as u32, style: 0 }];
    let address = codeface_spans::put_column(&mut lake, &c);

    let commit = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("src/a.rs", bytes, 0o100644, &address)],
        Note::new("with a column").by("agent").at(1),
    )
    .unwrap()
    .expect("a new file is a change");
    assert_eq!(commit.changed, vec!["src/a.rs".to_string()]);

    // The tree names it, and a listing carries it without reading the file.
    let tree = codeface::tree_at(&lake, &commit.version).unwrap();
    let entry = tree.get("src/a.rs").unwrap();
    assert_eq!(entry.spans.as_deref(), Some(address.as_str()));
    assert_eq!(entry.len, bytes.len());
    let listing = codeface::list_dir(&lake, &commit.version, "src").unwrap();
    assert_eq!(listing.files[0].spans.as_deref(), Some(address.as_str()));

    // A reader goes tree → address → column, and the column describes the blob it was written for.
    let read = codeface_spans::read_column(&lake, entry.spans.as_deref().unwrap()).unwrap();
    assert_eq!(read.blob_len as usize, entry.len);
    assert_eq!(read.lang, "Rust");

    // Rewriting the same bytes and the same column changes nothing.
    let again = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("src/a.rs", bytes, 0o100644, &address)],
        Note::new("no-op").by("agent").at(2),
    )
    .unwrap();
    assert!(again.is_none(), "same bytes and same column is not a change");

    // Rewriting the same bytes with a *different* column is a change: the column is what is read back.
    let richer = {
        let mut c2 = column();
        c2.blob_len = bytes.len() as u32;
        c2.runs = vec![
            Run { start: 0, len: 3, style: 0 },
            Run { start: 3, len: bytes.len() as u32 - 3, style: 1 },
        ];
        c2.palette = column().palette;
        codeface_spans::put_column(&mut lake, &c2)
    };
    let recoloured = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("src/a.rs", bytes, 0o100644, &richer)],
        Note::new("recoloured").by("agent").at(3),
    )
    .unwrap();
    assert!(recoloured.is_some(), "a new column over identical bytes must be committed");
}

#[test]
fn a_column_that_is_missing_or_describes_other_bytes_is_refused() {
    let mut lake = new_lake();
    // Missing address.
    let err = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("a.rs", b"abc\n", 0o100644, &"0".repeat(64))],
        Note::new("bad").by("agent").at(1),
    );
    assert!(matches!(err, Err(CodeError::NoSuchPath(_))), "a missing column is refused: {err:?}");

    // A column written for a different length.
    let mut c = column();
    c.blob_len = 99;
    c.palette = vec![column().palette[0]];
    c.runs = vec![Run { start: 0, len: 99, style: 0 }];
    let wrong = codeface_spans::put_column(&mut lake, &c);
    let err = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("a.rs", b"abc\n", 0o100644, &wrong)],
        Note::new("bad").by("agent").at(1),
    );
    assert!(
        matches!(err, Err(CodeError::Malformed(m)) if m.contains("different blob length")),
        "{err:?}"
    );
    assert!(lake.resolve_ref("main").is_none(), "a refused commit must not move the ref");
}

#[test]
fn a_tree_written_before_columns_still_reads() {
    let mut lake = new_lake();
    let commit = codeface::commit_paths(
        &mut lake,
        "main",
        &[("a.rs", b"fn a() {}\n")],
        Note::new("no column").by("agent").at(1),
    )
    .unwrap()
    .expect("a new file is a change");
    let tree = codeface::tree_at(&lake, &commit.version).unwrap();
    let entry = tree.get("a.rs").unwrap();
    assert_eq!(entry.spans, None, "no column is absent, not empty");
    // And the node it was written in carries the current format, so a later write can add one.
    let root = lake.checkout(&commit.version).unwrap();
    assert!(
        String::from_utf8_lossy(&root).contains(FORMAT),
        "the tree is written in {FORMAT}"
    );
}
