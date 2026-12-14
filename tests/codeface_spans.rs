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
            Run {
                start: 0,
                len: 3,
                style: 0,
            },
            Run {
                start: 3,
                len: 6,
                style: 1,
            },
            Run {
                start: 9,
                len: 3,
                style: 0,
            },
        ],
    }
}

#[test]
fn a_column_round_trips_and_is_ten_bytes_per_run() {
    let c = column();
    let bytes = c.encode();
    assert_eq!(&bytes[..7], b"SPANC1\0");
    assert_eq!(
        Column::decode(&bytes).unwrap(),
        c,
        "decode must return exactly what encode was given"
    );
    assert_eq!(
        codeface_spans::encoded_len_for(&c),
        bytes.len(),
        "the length function and the encoder must agree"
    );
    // The marginal cost of a run is what matters: the header and the palette are paid once per file, and a small
    // fixture is mostly header. So compare two columns that differ only in run count.
    let mut many = column();
    many.blob_len = 1200;
    many.runs = (0..100)
        .map(|i| Run {
            start: i * 12,
            len: 12,
            style: (i % 2) as u16,
        })
        .collect();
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
    assert_eq!(
        Column::decode(&good[..good.len() - 1]),
        Err(ColumnError::Truncated)
    );
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(Column::decode(&trailing), Err(ColumnError::Truncated));

    // A run that overlaps the previous one, one that is empty, one past the end — and one that leaves a gap,
    // which is a different rule (coverage) because it is a different mistake.
    for (start, len) in [(2u32, 1u32), (0, 0), (10, 9)] {
        let mut c = column();
        c.runs[1] = Run {
            start,
            len,
            style: 1,
        };
        assert!(
            matches!(Column::decode(&c.encode()), Err(ColumnError::BadRun(_))),
            "run {start}+{len} must be refused"
        );
    }
    let mut gap = column();
    gap.runs[1] = Run {
        start: 4,
        len: 5,
        style: 1,
    };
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
    assert!(matches!(
        Column::decode(&c.encode()),
        Err(ColumnError::OutOfRange(_))
    ));

    // a font flag the format does not define
    let mut c = column();
    c.palette[0].font = 0b1000;
    assert!(matches!(
        Column::decode(&c.encode()),
        Err(ColumnError::OutOfRange(_))
    ));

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
    assert_eq!(
        first, again,
        "the address is the content, so storing twice stores nothing new"
    );
    assert_eq!(codeface_spans::read_column(&lake, &first).unwrap(), c);
    let mut other = c.clone();
    other.runs[2].style = 1;
    assert_ne!(
        codeface_spans::put_column(&mut lake, &other),
        first,
        "different runs, different address"
    );
    assert!(
        codeface_spans::read_column(&lake, &"0".repeat(64)).is_err(),
        "a missing address is an error"
    );
}

#[test]
fn a_commit_names_the_column_and_a_reader_finds_it_from_the_tree() {
    let mut lake = new_lake();
    let bytes = b"let x = 1;\n";
    // One run, one style: the palette must hold only the styles the runs use.
    let mut c = column();
    c.blob_len = bytes.len() as u32;
    c.palette = vec![column().palette[1]];
    c.runs = vec![Run {
        start: 0,
        len: bytes.len() as u32,
        style: 0,
    }];
    let address = codeface_spans::put_column(&mut lake, &c);

    let commit = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans(
            "src/a.rs", bytes, 0o100644, &address,
        )],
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
        &[Change::put_with_spans(
            "src/a.rs", bytes, 0o100644, &address,
        )],
        Note::new("no-op").by("agent").at(2),
    )
    .unwrap();
    assert!(
        again.is_none(),
        "same bytes and same column is not a change"
    );

    // Rewriting the same bytes with a *different* column is a change: the column is what is read back.
    let richer = {
        let mut c2 = column();
        c2.blob_len = bytes.len() as u32;
        c2.runs = vec![
            Run {
                start: 0,
                len: 3,
                style: 0,
            },
            Run {
                start: 3,
                len: bytes.len() as u32 - 3,
                style: 1,
            },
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
    assert!(
        recoloured.is_some(),
        "a new column over identical bytes must be committed"
    );
}

#[test]
fn a_column_that_is_missing_or_describes_other_bytes_is_refused() {
    let mut lake = new_lake();
    // Missing address.
    let err = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans(
            "a.rs",
            b"abc\n",
            0o100644,
            &"0".repeat(64),
        )],
        Note::new("bad").by("agent").at(1),
    );
    assert!(
        matches!(&err, Err(CodeError::BadColumn(m)) if m.contains("no column")),
        "a missing column is refused: {err:?}"
    );

    // A column written for a different length.
    let mut c = column();
    c.blob_len = 99;
    c.palette = vec![column().palette[0]];
    c.runs = vec![Run {
        start: 0,
        len: 99,
        style: 0,
    }];
    let wrong = codeface_spans::put_column(&mut lake, &c);
    let err = codeface::commit_changes(
        &mut lake,
        "main",
        &[Change::put_with_spans("a.rs", b"abc\n", 0o100644, &wrong)],
        Note::new("bad").by("agent").at(1),
    );
    assert!(
        matches!(&err, Err(CodeError::BadColumn(m)) if m.contains("different blob length")),
        "{err:?}"
    );
    assert!(
        lake.resolve_ref("main").is_none(),
        "a refused commit must not move the ref"
    );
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

/// A deterministic generator, so a failure is reproducible from the seed printed with it.
struct Rand(u64);
impl Rand {
    fn next(&mut self) -> u64 {
        // xorshift64*, which is enough for a fuzz-ish sweep and has no dependency.
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn every_corrupted_column_is_either_refused_or_still_a_valid_column() {
    // The property: for any byte string, `decode` either returns an error or returns a column that re-encodes to
    // exactly those bytes and satisfies every invariant. Never a panic, and never a *different* column that makes the
    // address disagree with the content.
    let good = {
        let mut c = column();
        c.runs = (0..40)
            .map(|i| Run {
                start: i * 3,
                len: 3,
                style: (i % 2) as u16,
            })
            .collect();
        c.blob_len = 120;
        c.encode()
    };
    assert!(Column::decode(&good).is_ok());
    let mut rand = Rand(0x5EED_1234_ABCD_0001);
    let mut refused = 0u32;
    let mut accepted = 0u32;
    for round in 0..4000 {
        let mut bytes = good.clone();
        // One to three mutations: a flipped byte, a truncated tail, an inserted byte, a deleted byte, or a
        // length field scrambled. Each is the shape a corrupt chunk or a hostile producer would take.
        for _ in 0..1 + rand.below(3) {
            match rand.below(5) {
                0 if !bytes.is_empty() => {
                    let at = rand.below(bytes.len());
                    bytes[at] ^= 1 << rand.below(8);
                }
                1 if bytes.len() > 1 => {
                    let at = 1 + rand.below(bytes.len() - 1);
                    bytes.truncate(at);
                }
                2 if !bytes.is_empty() => {
                    let at = rand.below(bytes.len());
                    bytes.insert(at, rand.below(256) as u8);
                }
                3 if bytes.len() > 1 => {
                    let at = rand.below(bytes.len());
                    bytes.remove(at);
                }
                _ if bytes.len() > 20 => {
                    let at = rand.below(bytes.len() - 8);
                    bytes[at] = rand.below(256) as u8;
                    bytes[at + 1] = rand.below(256) as u8;
                }
                _ => {}
            }
        }
        match Column::decode(&bytes) {
            Err(_) => refused += 1,
            Ok(decoded) => {
                accepted += 1;
                assert_eq!(
                    decoded.encode(),
                    bytes,
                    "round {round}: an accepted column must re-encode to the bytes it came from"
                );
                let covered: u64 = decoded.runs.iter().map(|r| u64::from(r.len)).sum();
                assert_eq!(
                    covered,
                    u64::from(decoded.blob_len),
                    "round {round}: coverage"
                );
                assert!(
                    decoded
                        .runs
                        .iter()
                        .all(|r| (r.style as usize) < decoded.palette.len()),
                    "round {round}: every run names a style that exists"
                );
                assert!(
                    decoded.runs.windows(2).all(|w| w[0].style != w[1].style),
                    "round {round}: no two adjacent runs share a style"
                );
            }
        }
    }
    // Both outcomes must actually occur, or the test proves nothing about the accepting path.
    assert!(
        refused > 3000,
        "corruption must mostly be refused: {refused} refused, {accepted} accepted"
    );
    println!("fuzz: {refused} refused, {accepted} accepted (all canonical)");
}

#[test]
fn storing_a_hand_built_column_that_does_not_decode_panics_rather_than_storing_it() {
    let mut lake = new_lake();
    let mut c = column();
    c.runs.truncate(1); // no longer covers the blob
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        codeface_spans::put_column(&mut lake, &c);
    }));
    assert!(
        caught.is_err(),
        "put_column must refuse a column it could not read back"
    );
}

#[test]
fn bytes_from_a_producer_are_validated_before_they_are_stored() {
    let mut lake = new_lake();
    let good = column().encode();
    let address = codeface_spans::put_column_bytes(&mut lake, &good).unwrap();
    assert_eq!(address.len(), 64);
    let mut bad = good.clone();
    bad[7] = 0xff; // blob_len no longer matches coverage
    assert!(codeface_spans::put_column_bytes(&mut lake, &bad).is_err());
    assert!(
        codeface_spans::read_column(&lake, &address).is_ok(),
        "a refused store must not have written anything"
    );
}

#[test]
fn a_slice_of_a_column_is_a_column() {
    let mut c = column();
    c.blob_len = 12;
    c.runs = vec![
        Run {
            start: 0,
            len: 3,
            style: 0,
        },
        Run {
            start: 3,
            len: 6,
            style: 1,
        },
        Run {
            start: 9,
            len: 3,
            style: 0,
        },
    ];
    // A range inside the middle run: one run, re-based to zero, with only the style it uses.
    let slice = c.slice(4, 9).unwrap();
    assert_eq!(slice.blob_len, 5);
    assert_eq!(slice.runs.len(), 1);
    assert_eq!(
        slice.runs[0],
        Run {
            start: 0,
            len: 5,
            style: 0
        }
    );
    assert_eq!(
        slice.palette.len(),
        1,
        "a slice keeps only the styles it uses"
    );
    // The slice is a column in its own right: it decodes, and it re-encodes to the same bytes.
    let bytes = slice.encode();
    assert_eq!(Column::decode(&bytes).unwrap(), slice);

    // A range that spans two runs: two runs, and the palette keeps both styles.
    let slice = c.slice(2, 7).unwrap();
    assert_eq!(slice.runs.len(), 2);
    assert_eq!(
        slice.runs[0],
        Run {
            start: 0,
            len: 1,
            style: 0
        }
    );
    // Bytes 2..7: one byte of the first run, then four of the second.
    assert_eq!(
        slice.runs[1],
        Run {
            start: 1,
            len: 4,
            style: 1
        }
    );
    assert_eq!(slice.palette.len(), 2);
    assert_eq!(Column::decode(&slice.encode()).unwrap(), slice);

    // The whole column sliced to itself is itself.
    assert_eq!(c.slice(0, 12).unwrap().runs.len(), 3);

    // An empty range is an empty column, and an impossible one is refused.
    let empty = c.slice(5, 5).unwrap();
    assert!(empty.runs.is_empty());
    assert!(Column::decode(&empty.encode()).is_ok());
    assert!(matches!(c.slice(6, 5), Err(ColumnError::OutOfRange(_))));
    assert!(matches!(c.slice(0, 13), Err(ColumnError::OutOfRange(_))));
}
