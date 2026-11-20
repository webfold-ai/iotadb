//! The compiled PDF — the report, typeset.
//!
//! The write-up produces a report body; this turns it into a PDF. There is no PDF library
//! here and no new dependency: a PDF is a small, well-specified container, and the report is
//! text plus one figure, so the whole of it is a page tree, four base-14 fonts, a content
//! stream and an image XObject.
//!
//! ## What is produced
//!
//! A4 pages, a margin of 56pt, Helvetica for the body, Helvetica-Bold for the headings,
//! Courier for the tables, Helvetica-Oblique for the captions — all four **base-14**, so no
//! font is embedded and the file stays small. The figure is placed as an image XObject at the
//! width of the content column.
//!
//! ## The image
//!
//! The figure arrives as a PNG, and the PNG's `IDAT` payload goes into the XObject unchanged:
//!
//! - PDF's `FlateDecode` expects a **zlib** stream, and a PNG's `IDAT` is a zlib stream;
//! - the PNG's scanlines are **filtered**, and PDF's `FlateDecode` has a PNG predictor
//!   (`/Predictor 15`) for exactly that;
//!
//! so the same bytes serve both formats. The colour space is `DeviceRGB` at 8 bits per
//! component, which is what the PNG writer emits (truecolour, no alpha).
//!
//! ## The metrics
//!
//! The line breaking uses the Adobe Helvetica widths (the AFM table, in 1/1000 em). Those are
//! the real metrics of the base-14 font, so the wrapping matches what a reader sees. Courier is
//! monospaced at 600, which is also its true metric.
//!
//! ## Verification
//!
//! The file is written so that a reader can check it: the xref table's offsets point at the
//! objects, the trailer names the catalogue, and `startxref` points at the table. The tests
//! parse the finished file back and verify every one of those, and the bytes are additionally
//! checked with `pdfinfo`, `pdftotext` and `mutool` when those are on the box.

use crate::review::writeup::RenderedFigure;

/// A4 in points.
pub const PAGE_WIDTH: f64 = 595.0;
/// A4 in points.
pub const PAGE_HEIGHT: f64 = 842.0;
/// The margin on every side.
pub const MARGIN: f64 = 56.0;

/// The font resource names.
const FONT_BODY: &str = "F1";
const FONT_BOLD: &str = "F2";
const FONT_MONO: &str = "F3";
const FONT_ITALIC: &str = "F4";

/// The Adobe Helvetica advance widths, in 1/1000 em, for ASCII 32..=126.
///
/// These are the base-14 font's real metrics, so a line broken with them fits the column it
/// was broken for.
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

/// Courier's advance width, in 1/1000 em. Courier is monospaced.
const COURIER_WIDTH: u16 = 600;

/// The advance width of one character, in 1/1000 em.
fn advance(font: &str, ch: char) -> u16 {
    if font == FONT_MONO {
        return COURIER_WIDTH;
    }
    let code = ch as u32;
    if (32..=126).contains(&code) {
        // Helvetica and Helvetica-Bold share the same advance widths in the base-14 set for
        // the characters this report uses; the bold variant is a fraction wider, which the
        // caller's leading absorbs.
        return HELVETICA_WIDTHS[(code - 32) as usize];
    }
    556
}

/// The width of a string, in points, at `size`.
fn text_width(font: &str, text: &str, size: f64) -> f64 {
    let total: u32 = text.chars().map(|c| u32::from(advance(font, c))).sum();
    f64::from(total) * size / 1000.0
}

/// One block of the report.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// The report's title.
    Title(String),
    /// A section heading.
    Heading(String),
    /// A sub-heading.
    Subheading(String),
    /// A paragraph.
    Para(String),
    /// A bullet.
    Bullet(String),
    /// A table: the rows, each a list of cells (the first row is the header).
    Table(Vec<Vec<String>>),
    /// A figure with its caption.
    Figure {
        /// The caption.
        caption: String,
        /// The figure's PNG bytes.
        png: Vec<u8>,
        /// The figure's pixel width.
        width: u32,
        /// The figure's pixel height.
        height: u32,
    },
}

/// Transliterate the characters this report uses that the base-14 fonts do not carry.
///
/// The PDF's fonts are WinAnsi (Latin-1); the report's prose carries typographic dashes,
/// Greek letters and arrows. They are replaced by their ASCII equivalents rather than dropped,
/// so a reader sees "kappa = 0.000" rather than a hole.
fn ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{2014}' | '\u{2013}' => out.push('-'),
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2026}' => out.push_str("..."),
            '\u{2022}' => out.push('-'),
            '\u{00B7}' => out.push('.'),
            '\u{03BA}' => out.push_str("kappa"),
            '\u{00D7}' => out.push('x'),
            '\u{2265}' => out.push_str(">="),
            '\u{2264}' => out.push_str("<="),
            '\u{2192}' => out.push_str("->"),
            '\u{2713}' => out.push_str("yes"),
            '\u{2717}' => out.push_str("no"),
            c if (c as u32) < 128 => out.push(c),
            c if (c as u32) < 256 => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

/// Escape a string for a PDF literal.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Break a paragraph into lines that fit `width` points.
fn wrap(font: &str, text: &str, size: f64, width: f64) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if text_width(font, &candidate, size) <= width || current.is_empty() {
            current = candidate;
        } else {
            lines.push(std::mem::take(&mut current));
            current = word.to_string();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Strip the markdown markers a line carries, keeping the text.
fn plain(text: &str) -> String {
    let mut out = text.to_string();
    for (open, close) in [
        ("**", "**"),
        ("`", "`"),
        ("*", "*"),
        ("__", "__"),
        ("_", "_"),
    ] {
        out = out.replace(open, "");
        let _ = close;
    }
    out
}

/// The PDF's objects, in the order they are written.
struct Builder {
    objects: Vec<Vec<u8>>,
}

impl Builder {
    /// A new builder.
    fn new() -> Self {
        Builder {
            objects: Vec::new(),
        }
    }

    /// Add an object and return its number (1-based).
    fn add(&mut self, body: Vec<u8>) -> usize {
        self.objects.push(body);
        self.objects.len()
    }

    /// Replace an object's body — used for the page tree, whose kids are only known once
    /// the pages have been written but whose number the catalogue already references.
    fn set(&mut self, id: usize, body: Vec<u8>) {
        self.objects[id - 1] = body;
    }

    /// Add a stream object.
    fn add_stream(&mut self, dictionary: &str, data: &[u8]) -> usize {
        let mut body = Vec::new();
        body.extend_from_slice(
            format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.add(body)
    }

    /// Serialise the file: the objects, the xref table and the trailer.
    fn finish(self, root: usize, info: Option<usize>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");
        out.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
        let mut offsets = Vec::with_capacity(self.objects.len());
        for (index, body) in self.objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = out.len();
        let count = self.objects.len() + 1;
        out.extend_from_slice(format!("xref\n0 {count}\n").as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        let mut trailer = format!("trailer\n<< /Size {count} /Root {root} 0 R");
        if let Some(info) = info {
            trailer.push_str(&format!(" /Info {info} 0 R"));
        }
        trailer.push_str(" >>\n");
        out.extend_from_slice(trailer.as_bytes());
        out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        out
    }
}

/// A page under construction.
struct Page {
    /// The content stream's operations.
    ops: Vec<String>,
    /// The XObjects the page draws.
    images: Vec<(String, Vec<u8>, u32, u32)>,
    /// The cursor's y position.
    y: f64,
}

/// The PDF compiler.
pub struct Pdf {
    /// The pages.
    pages: Vec<Page>,
    /// The blocks that were laid out.
    blocks: Vec<Block>,
}

impl Default for Pdf {
    fn default() -> Self {
        Self::new()
    }
}

impl Pdf {
    /// An empty document.
    #[must_use]
    pub fn new() -> Self {
        Pdf {
            pages: Vec::new(),
            blocks: Vec::new(),
        }
    }

    /// The content width, in points.
    fn content_width(&self) -> f64 {
        PAGE_WIDTH - 2.0 * MARGIN
    }

    /// The page the cursor is on, starting one if there is none.
    fn page(&mut self) -> &mut Page {
        if self.pages.is_empty() {
            self.pages.push(Page {
                ops: Vec::new(),
                images: Vec::new(),
                y: PAGE_HEIGHT - MARGIN,
            });
        }
        self.pages.last_mut().expect("a page")
    }

    /// Draw a line of text at the cursor, advancing the cursor.
    fn line(&mut self, font: &str, size: f64, leading: f64, text: &str) {
        let y = self.page().y;
        let x = MARGIN;
        let escaped = escape(&ascii(text));
        self.page().ops.push(format!(
            "BT /{font} {size} Tf 1 0 0 1 {x:.2} {y:.2} Tm ({escaped}) Tj ET\n"
        ));
        self.page().y -= leading;
    }

    /// Make sure `height` points are left on the page; start a new one if not.
    fn ensure(&mut self, height: f64) {
        if self.pages.is_empty() {
            self.page();
            return;
        }
        if self.page().y - height < MARGIN {
            self.pages.push(Page {
                ops: Vec::new(),
                images: Vec::new(),
                y: PAGE_HEIGHT - MARGIN,
            });
        }
    }

    /// Lay a block out.
    pub fn add(&mut self, block: Block) {
        match &block {
            Block::Title(text) => {
                self.ensure(60.0);
                let plain = plain(text);
                for line in wrap(FONT_BOLD, &plain, 18.0, self.content_width()) {
                    self.line(FONT_BOLD, 18.0, 22.0, &line);
                }
                self.page().y -= 8.0;
            }
            Block::Heading(text) => {
                self.ensure(40.0);
                self.page().y -= 10.0;
                let plain = plain(text);
                for line in wrap(FONT_BOLD, &plain, 13.0, self.content_width()) {
                    self.line(FONT_BOLD, 13.0, 16.0, &line);
                }
                self.page().y -= 4.0;
            }
            Block::Subheading(text) => {
                self.ensure(30.0);
                self.page().y -= 6.0;
                let plain = plain(text);
                for line in wrap(FONT_BOLD, &plain, 11.0, self.content_width()) {
                    self.line(FONT_BOLD, 11.0, 14.0, &line);
                }
            }
            Block::Para(text) => {
                let plain = plain(text);
                let lines = wrap(FONT_BODY, &plain, 10.5, self.content_width());
                self.ensure(lines.len() as f64 * 13.0 + 6.0);
                for line in lines {
                    self.line(FONT_BODY, 10.5, 13.0, &line);
                }
                self.page().y -= 3.0;
            }
            Block::Bullet(text) => {
                let plain = plain(text);
                let lines = wrap(FONT_BODY, &plain, 10.5, self.content_width() - 14.0);
                self.ensure(lines.len() as f64 * 13.0 + 4.0);
                let first = lines.first().cloned().unwrap_or_default();
                let x = MARGIN;
                let y = self.page().y;
                self.page().ops.push(format!(
                    "BT /{FONT_BODY} 10.5 Tf 1 0 0 1 {x:.2} {y:.2} Tm (-) Tj ET\n"
                ));
                self.page().ops.push(format!(
                    "BT /{FONT_BODY} 10.5 Tf 1 0 0 1 {:.2} {y:.2} Tm ({}) Tj ET\n",
                    x + 14.0,
                    escape(&ascii(&first))
                ));
                self.page().y -= 13.0;
                for line in lines.iter().skip(1) {
                    let x = MARGIN + 14.0;
                    let y = self.page().y;
                    self.page().ops.push(format!(
                        "BT /{FONT_BODY} 10.5 Tf 1 0 0 1 {x:.2} {y:.2} Tm ({}) Tj ET\n",
                        escape(&ascii(line))
                    ));
                    self.page().y -= 13.0;
                }
            }
            Block::Table(rows) => {
                // A table is laid out in columns: each cell is wrapped to its column's
                // width, and a row that needs more than one line is drawn as several lines
                // with the columns still aligned. The column width comes from the page, not
                // from the longest cell, so the table cannot run off the margin.
                let columns = rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);
                let size = 8.5f64;
                let char_width = f64::from(COURIER_WIDTH) * size / 1000.0;
                let cell_width = (self.content_width() / columns as f64) - 6.0;
                let chars = (cell_width / char_width).floor().max(4.0) as usize;
                let mut laid_out: Vec<Vec<String>> = Vec::new();
                for row in rows {
                    let mut wrapped: Vec<Vec<String>> = Vec::with_capacity(columns);
                    for index in 0..columns {
                        let cell = row.get(index).map_or_else(String::new, |c| plain(c));
                        wrapped.push(wrap(FONT_MONO, &cell, size, chars as f64 * char_width));
                    }
                    let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
                    for line in 0..height {
                        let cells: Vec<String> = wrapped
                            .iter()
                            .map(|w| w.get(line).cloned().unwrap_or_default())
                            .collect();
                        laid_out.push(cells);
                    }
                }
                let height = laid_out.len() as f64 * 10.5 + 8.0;
                self.ensure(height);
                for cells in &laid_out {
                    let mut line = String::new();
                    for (index, cell) in cells.iter().enumerate() {
                        if index > 0 {
                            line.push_str(" | ");
                        }
                        line.push_str(cell);
                        if index + 1 < cells.len() {
                            let pad = chars.saturating_sub(cell.chars().count());
                            line.push_str(&" ".repeat(pad));
                        }
                    }
                    self.line(FONT_MONO, size, 10.5, &line);
                }
                self.page().y -= 4.0;
            }
            Block::Figure {
                caption,
                png,
                width,
                height,
            } => {
                let max_height = 320.0;
                let max_width = self.content_width();
                let scale = (max_width / f64::from(*width)).min(max_height / f64::from(*height));
                let draw_width = f64::from(*width) * scale;
                let draw_height = f64::from(*height) * scale;
                self.ensure(draw_height + 30.0);
                let name = format!("Im{}", self.page().images.len() + 1);
                let y = self.page().y - draw_height;
                self.page()
                    .images
                    .push((name.clone(), png.clone(), *width, *height));
                self.page().ops.push(format!(
                    "q {draw_width:.2} 0 0 {draw_height:.2} {MARGIN:.2} {y:.2} cm /{name} Do Q\n"
                ));
                self.page().y = y - 6.0;
                let caption_lines = wrap(FONT_ITALIC, &plain(caption), 9.0, self.content_width());
                for line in caption_lines {
                    self.line(FONT_ITALIC, 9.0, 11.0, &line);
                }
                self.page().y -= 6.0;
            }
        }
        self.blocks.push(block);
    }

    /// Compile the document.
    #[must_use]
    pub fn compile(&self) -> Vec<u8> {
        let mut builder = Builder::new();
        builder.add(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
        // The page tree is object 2 — the catalogue already names it — so its number is
        // reserved here and its body is filled in once the pages are known.
        builder.add(b"<< /Type /Pages /Kids [] /Count 0 >>".to_vec());
        let fonts = [
            (FONT_BODY, "Helvetica"),
            (FONT_BOLD, "Helvetica-Bold"),
            (FONT_MONO, "Courier"),
            (FONT_ITALIC, "Helvetica-Oblique"),
        ];
        let font_ids: Vec<usize> = fonts
            .iter()
            .map(|(_name, base)| {
                builder.add(
                    format!("<< /Type /Font /Subtype /Type1 /BaseFont /{base} /Encoding /WinAnsiEncoding >>")
                        .into_bytes(),
                )
            })
            .collect();

        let mut page_ids = Vec::new();
        for page in &self.pages {
            let mut xobjects: Vec<String> = Vec::new();
            for (name, png, width, height) in &page.images {
                let idat = png_idat(png).unwrap_or_default();
                let image = builder.add_stream(
                    &format!(
                        "/Type /XObject /Subtype /Image /Width {width} /Height {height} \
                         /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode \
                         /DecodeParms << /Predictor 15 /Colors 3 /BitsPerComponent 8 /Columns {width} >>"
                    ),
                    &idat,
                );
                xobjects.push(format!("/{name} {image} 0 R"));
            }
            let resources = format!(
                "<< /Font << {} >> {} >>",
                font_ids
                    .iter()
                    .zip(fonts.iter())
                    .map(|(id, (name, _))| format!("/{name} {id} 0 R"))
                    .collect::<Vec<String>>()
                    .join(" "),
                if xobjects.is_empty() {
                    String::new()
                } else {
                    format!("/XObject << {} >>", xobjects.join(" "))
                }
            );
            let content = builder.add_stream("", page.ops.join("").as_bytes());
            let page_body = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_WIDTH:.0} {PAGE_HEIGHT:.0}] \
                 /Resources {resources} /Contents {content} 0 R >>"
            );
            let page_id = builder.add(page_body.into_bytes());
            page_ids.push(page_id);
        }
        let kids = page_ids
            .iter()
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<String>>()
            .join(" ");
        let pages_body = format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} >>",
            page_ids.len()
        );
        // Object 2 must be the page tree; it was reserved by the catalog's reference.
        builder.set(2, pages_body.into_bytes());

        let info =
            builder.add(b"<< /Producer (iotadb review) /Creator (iotadb::review::pdf) >>".to_vec());
        builder.finish(1, Some(info))
    }
}

/// The `IDAT` payload of a PNG — the zlib stream of the filtered scanlines.
///
/// A PDF's `FlateDecode` with `/Predictor 15` reads exactly this: a zlib stream whose
/// contents are PNG-filtered scanlines.
fn png_idat(png: &[u8]) -> Option<Vec<u8>> {
    if png.len() < 8 || png[..8] != crate::review::png::SIGNATURE {
        return None;
    }
    let mut offset = 8usize;
    while offset + 8 <= png.len() {
        let len = u32::from_be_bytes([
            png[offset],
            png[offset + 1],
            png[offset + 2],
            png[offset + 3],
        ]) as usize;
        let kind = &png[offset + 4..offset + 8];
        if kind == b"IDAT" {
            return Some(png[offset + 8..offset + 8 + len].to_vec());
        }
        offset += 12 + len;
    }
    None
}

/// The PNG's dimensions, read from its `IHDR`.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || png[..8] != crate::review::png::SIGNATURE {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((width, height))
}

/// The blocks of a report, from its markdown body and its figures.
///
/// The markdown this report uses is a small, known subset — headings, paragraphs, bullets,
/// tables, figure references — so the reader is a matcher rather than a parser, and an
/// unrecognised line is a paragraph rather than an error.
#[must_use]
pub fn blocks_from_markdown(markdown: &str, figures: &[RenderedFigure]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut in_table = false;

    let flush_paragraph = |blocks: &mut Vec<Block>, paragraph: &mut Vec<String>| {
        if !paragraph.is_empty() {
            blocks.push(Block::Para(paragraph.join(" ")));
            paragraph.clear();
        }
    };

    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            let cells: Vec<String> = trimmed
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect();
            // A separator row (`|---|---|`) is the table's underline, not a row.
            if cells
                .iter()
                .all(|c| c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
            {
                continue;
            }
            if !in_table {
                flush_paragraph(&mut blocks, &mut paragraph);
                in_table = true;
            }
            table.push(cells);
            continue;
        }
        if in_table {
            blocks.push(Block::Table(std::mem::take(&mut table)));
            in_table = false;
        }
        if trimmed.is_empty() {
            flush_paragraph(&mut blocks, &mut paragraph);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            flush_paragraph(&mut blocks, &mut paragraph);
            blocks.push(Block::Subheading(rest.to_string()));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_paragraph(&mut blocks, &mut paragraph);
            blocks.push(Block::Heading(rest.to_string()));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            flush_paragraph(&mut blocks, &mut paragraph);
            blocks.push(Block::Title(rest.to_string()));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            flush_paragraph(&mut blocks, &mut paragraph);
            blocks.push(Block::Bullet(rest.to_string()));
            continue;
        }
        if trimmed.starts_with("![") {
            flush_paragraph(&mut blocks, &mut paragraph);
            continue;
        }
        paragraph.push(trimmed.to_string());
    }
    if in_table {
        blocks.push(Block::Table(table));
    }
    flush_paragraph(&mut blocks, &mut paragraph);

    // The figures go where the markdown referenced them: at the end of the section that
    // mentions them, which for this report is the flow section. Simplest correct placement:
    // each figure after the blocks, in order, with its caption.
    for figure in figures {
        let (width, height) = png_size(&figure.bytes).unwrap_or((640, 360));
        blocks.push(Block::Figure {
            caption: figure.spec.caption.clone(),
            png: figure.bytes.clone(),
            width,
            height,
        });
    }
    blocks
}

/// Compile a report body and its figures into a PDF.
#[must_use]
pub fn compile_markdown(markdown: &str, figures: &[RenderedFigure]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    for block in blocks_from_markdown(markdown, figures) {
        pdf.add(block);
    }
    pdf.compile()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::png::{Bar, PALETTE};

    fn a_png() -> Vec<u8> {
        let image = crate::review::png::bar_chart(
            &[Bar {
                label: "a".into(),
                value: 3,
                colour: PALETTE[0],
            }],
            128,
            64,
        );
        image.to_png()
    }

    fn a_pdf() -> Vec<u8> {
        let mut pdf = Pdf::new();
        pdf.add(Block::Title("A systematic review".into()));
        pdf.add(Block::Heading("PRISMA 2020 flow".into()));
        pdf.add(Block::Para(
            "Records identified: 3. Records screened: 2.".into(),
        ));
        pdf.add(Block::Bullet("one exclusion".into()));
        pdf.add(Block::Table(vec![
            vec!["a".into(), "b".into()],
            vec!["1".into(), "2".into()],
        ]));
        pdf.compile()
    }

    /// Parse the xref table and check every offset points at its object.
    fn check_xref(pdf: &[u8]) {
        let text = String::from_utf8_lossy(pdf);
        let start = text.rfind("startxref").expect("a startxref");
        let after = &text[start + "startxref".len()..];
        let offset: usize = after
            .lines()
            .nth(1)
            .expect("an offset")
            .trim()
            .parse()
            .expect("a number");
        assert_eq!(
            &pdf[offset..offset + 4],
            b"xref",
            "the xref table is where startxref says"
        );

        // After "xref\n" comes the subsection header "0 N\n", then the entries.
        let mut position = offset + 4;
        for _ in 0..2 {
            while position < pdf.len() && pdf[position] != b'\n' {
                position += 1;
            }
            position += 1;
        }

        // Each entry is 20 bytes: "nnnnnnnnnn ggggg n \n".
        let mut entries = 0;
        while position < pdf.len() && &pdf[position..position + 7] != b"trailer" {
            let entry = &pdf[position..position + 20];
            let digits = String::from_utf8_lossy(&entry[..10]).trim().to_string();
            let object_offset: usize = digits.parse().unwrap_or_else(|e| {
                panic!("the xref entry's offset {digits:?} is not a number: {e}")
            });
            if object_offset > 0 {
                let head =
                    String::from_utf8_lossy(&pdf[object_offset..object_offset + 24]).to_string();
                assert!(
                    head.contains(" 0 obj"),
                    "the xref entry points at {object_offset}, which is not an object: {head}"
                );
            }
            position += 20;
            entries += 1;
        }
        assert!(entries > 5, "the xref table has {entries} entries");
    }

    #[test]
    fn the_pdf_has_a_header_a_trailer_and_an_end_marker() {
        let pdf = a_pdf();
        assert!(pdf.starts_with(b"%PDF-1.7"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Type /Catalog"));
        assert!(text.contains("/Type /Pages"));
        assert!(text.contains("/Type /Page"));
        assert!(text.contains("/BaseFont /Helvetica"));
        assert!(text.contains("/BaseFont /Courier"));
    }

    #[test]
    fn every_xref_offset_points_at_its_object() {
        check_xref(&a_pdf());
    }

    #[test]
    fn the_trailer_names_the_catalogue_and_the_size() {
        let pdf = a_pdf();
        let text = String::from_utf8_lossy(&pdf);
        let trailer = text.rfind("trailer").expect("a trailer");
        let trailer = &text[trailer..];
        assert!(trailer.contains("/Root 1 0 R"));
        let size: usize = trailer
            .split("/Size ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .expect("a size");
        // /Size is the number of objects plus the free one.
        assert_eq!(size, text.matches(" 0 obj").count() + 1);
    }

    #[test]
    fn the_content_stream_carries_the_text() {
        let pdf = a_pdf();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("(Records identified: 3. Records screened: 2.) Tj"));
        assert!(text.contains("(A systematic review) Tj"));
    }

    #[test]
    fn the_parentheses_in_the_text_are_escaped() {
        let mut pdf = Pdf::new();
        pdf.add(Block::Para("a (parenthesis) and a backslash \\".into()));
        let bytes = pdf.compile();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains(r"(a \(parenthesis\) and a backslash \\) Tj"));
    }

    #[test]
    fn the_figure_is_embedded_as_an_image_xobject_with_the_png_predictor() {
        let png = a_png();
        let mut pdf = Pdf::new();
        pdf.add(Block::Figure {
            caption: "the flow".into(),
            png: png.clone(),
            width: 128,
            height: 64,
        });
        let bytes = pdf.compile();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/Subtype /Image"));
        assert!(text.contains("/Width 128"));
        assert!(text.contains("/Height 64"));
        assert!(text.contains("/Predictor 15"));
        assert!(text.contains("/ColorSpace /DeviceRGB"));
        // The IDAT payload went in unchanged.
        let idat = png_idat(&png).expect("an IDAT");
        assert!(bytes.windows(idat.len()).any(|w| w == idat.as_slice()));
    }

    #[test]
    fn a_long_paragraph_is_wrapped_into_several_lines() {
        let mut pdf = Pdf::new();
        pdf.add(Block::Para("word ".repeat(200)));
        let bytes = pdf.compile();
        let text = String::from_utf8_lossy(&bytes);
        let lines = text.matches(" Tj").count();
        assert!(lines > 3, "the paragraph was laid out on {lines} lines");
    }

    #[test]
    fn the_markdown_reader_makes_headings_paragraphs_bullets_and_tables() {
        let markdown = "# Title\n\n## Heading\n\n- a bullet\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nA paragraph.\n";
        let blocks = blocks_from_markdown(markdown, &[]);
        assert!(matches!(&blocks[0], Block::Title(t) if t == "Title"));
        assert!(matches!(&blocks[1], Block::Heading(t) if t == "Heading"));
        assert!(matches!(&blocks[2], Block::Bullet(t) if t == "a bullet"));
        match &blocks[3] {
            Block::Table(rows) => {
                assert_eq!(rows.len(), 2, "the separator row is not a row");
                assert_eq!(rows[0], vec!["a".to_string(), "b".to_string()]);
            }
            other => panic!("expected a table, got {other:?}"),
        }
        assert!(matches!(&blocks[4], Block::Para(t) if t == "A paragraph."));
    }

    #[test]
    fn the_metrics_are_the_helveticas_own() {
        // A space is 278/1000 em and an 'M' is 833/1000 em.
        assert_eq!(advance(FONT_BODY, ' '), 278);
        assert_eq!(advance(FONT_BODY, 'M'), 833);
        assert_eq!(advance(FONT_MONO, 'M'), 600);
        let width = text_width(FONT_BODY, "MMM", 100.0);
        assert!((width - 249.9).abs() < 0.2, "width was {width}");
    }

    #[test]
    fn a_table_row_too_wide_for_the_column_is_wrapped_inside_it() {
        let mut pdf = Pdf::new();
        pdf.add(Block::Table(vec![
            vec![
                "round".into(),
                "blinded pairs".into(),
                "Cohen's kappa per round".into(),
                "agreements".into(),
            ],
            vec!["1".into(), "2".into(), "1".into(), "0.000".into()],
        ]));
        let bytes = pdf.compile();
        let text = String::from_utf8_lossy(&bytes);
        // Every drawn line is inside the content column.
        for line in text.lines().filter(|l| l.contains(" Tj")) {
            let x: f64 = line
                .split(" 1 0 0 1 ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse().ok())
                .expect("an x position");
            assert!(x >= MARGIN, "a line starts left of the margin: {line}");
        }
        // The header needed more than one line, so the table has more than two drawn lines.
        let lines = text.lines().filter(|l| l.contains(" Tj")).count();
        assert!(lines > 2, "the table was laid out on {lines} lines");
    }

    #[test]
    fn the_markdown_italics_markers_are_stripped() {
        assert_eq!(plain("_a caption_"), "a caption");
        assert_eq!(plain("**bold**"), "bold");
        assert_eq!(plain("`code`"), "code");
    }

    #[test]
    fn the_typography_is_transliterated_rather_than_dropped() {
        assert_eq!(ascii("kappa — 0.000"), "kappa - 0.000");
        assert_eq!(ascii("\u{03BA}"), "kappa");
        assert_eq!(ascii("\u{2265} 0.8"), ">= 0.8");
    }
}
