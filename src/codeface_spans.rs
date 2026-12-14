//! The span column: a file's highlighting, stored once and addressed by content.
//!
//! A rendered file used to be re-derived every time it was shown. The column is the alternative: the runs a
//! highlighter produced for one blob, in a form that is cheap to store, cheap to read, and cheap to check.
//!
//! # Format (`SPANC1`)
//!
//! ```text
//! "SPANC1\0"                     7 bytes
//! u32  blob_len                  the length of the blob these runs describe
//! u8   lang_len, lang            ASCII, the lexer that produced the runs
//! u8   theme_len, theme          ASCII, the theme they were produced under
//! u16  palette_len               distinct styles, in first-use order
//!      palette[i] = fg[3] bg[3] font   (RGB, 0-255, and the flag byte 1 bold | 2 italic | 4 underline)
//! u32  run_count
//!      run[i] = u32 start, u32 len, u16 palette_index
//! ```
//!
//! Little-endian, fixed width, no padding. Ten bytes per run, and a style costs seven bytes **once** rather
//! than per run — which is the whole point: the JSON form repeated a hexadecimal colour on every span.
//!
//! # Invariants, enforced on decode
//!
//! * the magic and every length are exact — trailing bytes are an error, not ignored;
//! * `runs` are strictly increasing and non-overlapping, each inside `blob_len`;
//! * every `palette_index` is in range;
//! * **the runs cover the blob exactly**: the lengths sum to `blob_len`. A gap would silently render source
//!   in the default style, and a column that does not say what every byte looks like is not a column.
//!
//! The decoder is total over its input: any byte string either decodes to a `Column` that satisfies all of the
//! above, or is an error. Nothing is repaired.

use crate::codeface::CodeError;
use crate::Lorelake;

/// The magic every column starts with, version included. A future format gets a new magic rather than a flag.
pub const MAGIC: &[u8; 7] = b"SPANC1\0";
/// The largest blob a column may describe (2 MiB, the same bound the highlighter enforces).
pub const MAX_BLOB: usize = 2 * 1024 * 1024;
/// The largest palette: a 16-bit index, and a real theme never comes close.
pub const MAX_PALETTE: usize = 4096;
/// The largest number of runs: one per byte is the theoretical worst case, and a 2 MiB file of alternating
/// single-byte styles is not a file anyone has.
pub const MAX_RUNS: usize = 1 << 20;

/// Why a column was refused. Every variant names the rule that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnError {
    /// The magic is missing or names another format.
    NotAColumn,
    /// A length field runs past the end of the buffer, or bytes are left over.
    Truncated,
    /// `blob_len` is over [`MAX_BLOB`], the language or theme is too long or not ASCII, the palette is bigger
    /// than [`MAX_PALETTE`], or there are more than [`MAX_RUNS`] runs.
    OutOfRange(&'static str),
    /// A run is empty, goes backwards, overlaps the previous one, or ends past `blob_len`.
    BadRun(usize),
    /// A run names a style the palette does not have.
    BadStyle(usize),
    /// The runs do not cover the blob exactly.
    NotCovering,
    /// Every decoded column must re-encode to the bytes it came from. This variant means the decoder and the
    /// encoder disagree, which is a bug here and never a bad input.
    NotCanonical,
}

impl std::fmt::Display for ColumnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAColumn => write!(f, "not a span column"),
            Self::Truncated => write!(f, "the column ends early or has trailing bytes"),
            Self::OutOfRange(what) => write!(f, "a column field is out of range: {what}"),
            Self::BadRun(i) => write!(
                f,
                "run {i} is empty, out of order, overlapping or past the end"
            ),
            Self::BadStyle(i) => write!(f, "run {i} names a style the palette does not have"),
            Self::NotCovering => write!(f, "the runs do not cover the blob exactly"),
            Self::NotCanonical => write!(f, "the column does not re-encode to its own bytes"),
        }
    }
}

impl std::error::Error for ColumnError {}

/// One style: a foreground, a background and the font flags, exactly as the snapshot carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Style {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    /// Bit 0 bold, bit 1 italic, bit 2 underline. Any other bit is refused.
    pub font: u8,
}

/// One run: `len` bytes of the blob from `start`, in palette style `style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub start: u32,
    pub len: u32,
    pub style: u16,
}

/// A file's highlight, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub blob_len: u32,
    pub lang: String,
    pub theme: String,
    pub palette: Vec<Style>,
    pub runs: Vec<Run>,
}

impl Column {
    /// Encode canonically: adjacent runs in the same style are merged, so two producers that classify the same
    /// bytes the same way address the same column even when they group their runs differently. A `Column` built by
    /// hand can still be invalid; [`Column::decode`] is what refuses it, so a caller that wants to store a column
    /// it constructed should decode what it is about to write.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        for run in &self.runs {
            match merged.last_mut() {
                Some(last) if last.style == run.style => last.len += run.len,
                _ => merged.push(*run),
            }
        }
        let runs: &[Run] = &merged;
        let mut out = Vec::with_capacity(16 + self.palette.len() * 7 + self.runs.len() * 10);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.blob_len.to_le_bytes());
        out.push(self.lang.len() as u8);
        out.extend_from_slice(self.lang.as_bytes());
        out.push(self.theme.len() as u8);
        out.extend_from_slice(self.theme.as_bytes());
        out.extend_from_slice(&(self.palette.len() as u16).to_le_bytes());
        for style in &self.palette {
            out.extend_from_slice(&style.fg);
            out.extend_from_slice(&style.bg);
            out.push(style.font);
        }
        out.extend_from_slice(&(runs.len() as u32).to_le_bytes());
        for run in runs {
            out.extend_from_slice(&run.start.to_le_bytes());
            out.extend_from_slice(&run.len.to_le_bytes());
            out.extend_from_slice(&run.style.to_le_bytes());
        }
        out
    }

    /// Decode and validate. Total: a byte string either yields a column that satisfies every invariant above,
    /// or an error naming the first rule it broke.
    pub fn decode(bytes: &[u8]) -> Result<Self, ColumnError> {
        let mut at = Cursor { bytes, at: 0 };
        if !bytes.starts_with(MAGIC) {
            return Err(ColumnError::NotAColumn);
        }
        at.at = MAGIC.len();
        let blob_len = at.u32()?;
        if blob_len as usize > MAX_BLOB {
            return Err(ColumnError::OutOfRange("blob_len"));
        }
        let lang = at.text(255)?;
        let theme = at.text(255)?;
        let palette_len = at.u16()? as usize;
        if palette_len > MAX_PALETTE {
            return Err(ColumnError::OutOfRange("palette"));
        }
        let mut palette = Vec::with_capacity(palette_len);
        for _ in 0..palette_len {
            let fg = [at.u8()?, at.u8()?, at.u8()?];
            let bg = [at.u8()?, at.u8()?, at.u8()?];
            let font = at.u8()?;
            if font & !0b111 != 0 {
                return Err(ColumnError::OutOfRange("font flags"));
            }
            palette.push(Style { fg, bg, font });
        }
        let run_count = at.u32()? as usize;
        if run_count > MAX_RUNS {
            return Err(ColumnError::OutOfRange("run count"));
        }
        let mut runs: Vec<Run> = Vec::with_capacity(run_count.min(4096));
        let mut covered: u64 = 0;
        let mut previous_end: u32 = 0;
        for i in 0..run_count {
            let start = at.u32()?;
            let len = at.u32()?;
            let style = at.u16()?;
            if len == 0 || start < previous_end {
                return Err(ColumnError::BadRun(i));
            }
            let end = start.checked_add(len).ok_or(ColumnError::BadRun(i))?;
            if end > blob_len {
                return Err(ColumnError::BadRun(i));
            }
            if style as usize >= palette.len() {
                return Err(ColumnError::BadStyle(i));
            }
            covered += len as u64;
            previous_end = end;
            runs.push(Run { start, len, style });
        }
        if at.at != bytes.len() {
            return Err(ColumnError::Truncated);
        }
        if covered != blob_len as u64 {
            return Err(ColumnError::NotCovering);
        }
        let column = Column {
            blob_len,
            lang,
            theme,
            palette,
            runs,
        };
        // Canonical form, stated rather than assumed: a run never repeats the previous run's style, the palette
        // holds distinct styles, and every entry in it is used. Together those make the encoding a function of
        // the highlighting rather than of how a producer happened to group its runs, so two producers that agree
        // on the styles address the same column. The re-encode check is the belt to that brace.
        if column.runs.windows(2).any(|w| w[0].style == w[1].style) {
            return Err(ColumnError::NotCanonical);
        }
        for (i, style) in column.palette.iter().enumerate() {
            if column.palette[..i].contains(style)
                || !column.runs.iter().any(|r| r.style as usize == i)
            {
                return Err(ColumnError::NotCanonical);
            }
        }
        if column.encode() != bytes {
            return Err(ColumnError::NotCanonical);
        }
        Ok(column)
    }

    /// Bytes per run, over the whole column, for a measurement to quote rather than estimate.
    #[must_use]
    pub fn bytes_per_run(&self) -> f64 {
        if self.runs.is_empty() {
            return 0.0;
        }
        let runs = self.runs.len() as f64;
        encoded_len_for(self) as f64 / runs
    }
}

/// The encoded length without building the buffer.
///
/// Saturating, because it is also called on columns a caller built by hand: a length that overflows `usize` must not
/// wrap into a small allocation. The number it returns for a *decoded* column is exact, and the tests assert that.
#[must_use]
pub fn encoded_len_for(column: &Column) -> usize {
    let fixed = MAGIC.len() + 4 + 1 + column.lang.len() + 1 + column.theme.len() + 2 + 4;
    let palette = column.palette.len().saturating_mul(7);
    let runs = column.runs.len().saturating_mul(10);
    fixed.saturating_add(palette).saturating_add(runs)
}

impl Column {
    /// The column for the bytes `[start, end)` of this column's blob, re-based to zero.
    ///
    /// This is what makes a stored column usable for a **snippet**: a search hit is a byte range, and the styling of
    /// that range is a few runs from the column — no lexer, no re-derivation. The runs are sorted and contiguous, so
    /// the range is found by walking, and only the first and last run can be clipped.
    ///
    /// The palette is carried over and then **trimmed** to the styles the slice actually uses, because a column that
    /// keeps an unused style is not canonical and would not decode back to the same bytes.
    ///
    /// An empty range yields a column with no runs and an empty palette: a snippet of nothing is nothing, and the
    /// decoder accepts it (coverage of zero bytes is zero).
    pub fn slice(&self, start: u32, end: u32) -> Result<Column, ColumnError> {
        if start > end {
            return Err(ColumnError::OutOfRange("slice start after end"));
        }
        if end > self.blob_len {
            return Err(ColumnError::OutOfRange("slice past the blob"));
        }
        let mut palette: Vec<Style> = Vec::new();
        let mut runs: Vec<Run> = Vec::new();
        for run in &self.runs {
            let run_end = run.start + run.len;
            if run_end <= start || run.start >= end {
                continue;
            }
            let clipped_start = run.start.max(start);
            let clipped_end = run_end.min(end);
            // A run that the range clips away entirely is not part of the slice — and a zero-length run is not a
            // run at all, so it must not be pushed.
            if clipped_end <= clipped_start {
                continue;
            }
            let style = self.palette[run.style as usize];
            let index = match palette.iter().position(|s| *s == style) {
                Some(i) => i,
                None => {
                    palette.push(style);
                    palette.len() - 1
                }
            };
            runs.push(Run {
                start: clipped_start - start,
                len: clipped_end - clipped_start,
                style: u16::try_from(index).map_err(|_| ColumnError::OutOfRange("palette"))?,
            });
        }
        let column = Column {
            blob_len: end - start,
            lang: self.lang.clone(),
            theme: self.theme.clone(),
            palette,
            runs,
        };
        // The slice must be a column in its own right: it round-trips and it covers exactly what it claims.
        let bytes = column.encode();
        Column::decode(&bytes)?;
        Ok(column)
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn u8(&mut self) -> Result<u8, ColumnError> {
        let v = *self.bytes.get(self.at).ok_or(ColumnError::Truncated)?;
        self.at += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16, ColumnError> {
        let lo = self
            .bytes
            .get(self.at..self.at + 2)
            .ok_or(ColumnError::Truncated)?;
        self.at += 2;
        Ok(u16::from_le_bytes([lo[0], lo[1]]))
    }
    fn u32(&mut self) -> Result<u32, ColumnError> {
        let b = self
            .bytes
            .get(self.at..self.at + 4)
            .ok_or(ColumnError::Truncated)?;
        self.at += 4;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn text(&mut self, max: usize) -> Result<String, ColumnError> {
        let len = self.u8()? as usize;
        if len > max {
            return Err(ColumnError::OutOfRange("language or theme"));
        }
        let bytes = self
            .bytes
            .get(self.at..self.at + len)
            .ok_or(ColumnError::Truncated)?;
        self.at += len;
        if !bytes.is_ascii() {
            return Err(ColumnError::OutOfRange("language or theme is not ASCII"));
        }
        Ok(String::from_utf8(bytes.to_vec()).expect("ASCII is UTF-8"))
    }
}

/// Store a column as one chunk and return its address — the same content addressing every other object uses,
/// so an unchanged file's column is stored once no matter how many commits name it.
///
/// The bytes are decoded before they are stored, so "every column this store holds decodes" is an invariant rather
/// than a hope: a caller that built a `Column` by hand and got it wrong is told here, not when a reader fails later.
/// The cost is one extra pass over the encoded bytes, which is the cheap side of the trade.
///
/// # Panics
///
/// Panics if `column` does not encode to bytes this module accepts. That is a programming error in the caller (the
/// same class as indexing past a slice): there is no sensible runtime answer to "store a column that is not a
/// column". Use [`Column::encode`] and [`Column::decode`] directly if you want the error instead.
pub fn put_column(lake: &mut Lorelake, column: &Column) -> String {
    let bytes = column.encode();
    if Column::decode(&bytes).is_err() {
        panic!("refusing to store a span column this module would not read back: {column:?}");
    }
    lake.put_chunk(&bytes)
}

/// [`put_column`] for a caller that has bytes from elsewhere (a producer, a replica): validates and stores.
pub fn put_column_bytes(lake: &mut Lorelake, bytes: &[u8]) -> Result<String, ColumnError> {
    Column::decode(bytes)?;
    Ok(lake.put_chunk(bytes))
}

/// Read a column by address. A missing chunk and a malformed one are different answers, and the caller needs
/// both: the first is "not stored", the second is "ours to fix".
pub fn read_column(lake: &Lorelake, hash: &str) -> Result<Column, CodeError> {
    // A missing address is the caller's problem, not a malformed store: it is a "no such object", which the wire
    // face answers 404 for.
    let bytes = lake
        .get_chunk_bytes(hash)
        .ok_or_else(|| CodeError::NoSuchPath(format!("spans/{hash}")))?;
    // The column's own reason is kept for the caller rather than flattened: a malformed stored column is ours
    // to fix and the variant says which rule it broke.
    Column::decode(bytes).map_err(|e| CodeError::Io(format!("span column at {hash}: {e}")))
}
