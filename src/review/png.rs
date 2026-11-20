//! A minimal PNG writer and a bar-chart renderer.
//!
//! The write-up pipeline needs to *render* a figure so a critic can look at it. A plotting
//! library would be a large dependency for one rectangle-and-axis job, and the review layer
//! already refuses to grow dependencies it does not need, so this is the whole of it: PNG
//! (truecolour, 8-bit, no interlacing) with **stored** deflate blocks, which every decoder
//! reads and which needs no compressor.
//!
//! ## What is drawn, and what is not
//!
//! Geometry: bars, a baseline, a grid, a legend swatch row, a border. **No glyphs** — there is
//! no font here, and inventing one would be a large table of half-remembered bitmaps. So the
//! figure carries no text: the labels live in the figure's *spec* (`title`, `categories`,
//! `values`), and the critic is given the spec alongside the image. That is enough for the
//! critic's job, which is to catch a figure that does not match its data or is drawn wrong —
//! and it is honest: a caption that claims a bar chart of five categories will show five bars,
//! and the critic can see that.
//!
//! ## The encoding
//!
//! ```text
//!   89 50 4E 47 0D 0A 1A 0A            the signature
//!   IHDR  width, height, 8, 2 (truecolour), 0, 0, 0
//!   IDAT  zlib: 78 01, stored deflate blocks, Adler-32
//!   IEND  empty
//! ```
//!
//! Every chunk carries a CRC-32 over its type and data, as the format requires — the writer
//! computes it, and the tests check it, because a PNG with a wrong CRC is a file that most
//! decoders will refuse.

/// An RGB image: three bytes per pixel, row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    /// The image's width in pixels.
    pub width: u32,
    /// The image's height in pixels.
    pub height: u32,
    /// The pixels, RGB, `width * height * 3` bytes.
    pub pixels: Vec<u8>,
}

/// The PNG signature.
pub const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

impl Image {
    /// A blank black image.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Image {
            width,
            height,
            pixels: vec![0u8; (width as usize) * (height as usize) * 3],
        }
    }

    /// Set one pixel. Out-of-range coordinates are ignored rather than panicking: a chart that
    /// draws slightly outside its canvas should clip, not crash.
    pub fn set(&mut self, x: i64, y: i64, colour: [u8; 3]) {
        if x < 0 || y < 0 || x >= i64::from(self.width) || y >= i64::from(self.height) {
            return;
        }
        let index = ((y as usize) * (self.width as usize) + (x as usize)) * 3;
        self.pixels[index..index + 3].copy_from_slice(&colour);
    }

    /// Fill a rectangle.
    pub fn fill(&mut self, x: i64, y: i64, w: u32, h: u32, colour: [u8; 3]) {
        for dy in 0..i64::from(h) {
            for dx in 0..i64::from(w) {
                self.set(x + dx, y + dy, colour);
            }
        }
    }

    /// Encode the image as a PNG.
    #[must_use]
    pub fn to_png(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len() / 2 + 128);
        out.extend_from_slice(&SIGNATURE);

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&self.width.to_be_bytes());
        ihdr.extend_from_slice(&self.height.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(2); // colour type: truecolour
        ihdr.push(0); // compression: deflate
        ihdr.push(0); // filter method
        ihdr.push(0); // interlace: none
        push_chunk(&mut out, b"IHDR", &ihdr);

        // The raw scanlines: one filter byte (0: none) per row, then the row's pixels.
        let stride = (self.width as usize) * 3;
        let mut raw = Vec::with_capacity((stride + 1) * self.height as usize);
        for row in 0..self.height as usize {
            raw.push(0);
            raw.extend_from_slice(&self.pixels[row * stride..(row + 1) * stride]);
        }
        push_chunk(&mut out, b"IDAT", &zlib_stored(&raw));
        push_chunk(&mut out, b"IEND", &[]);
        out
    }
}

/// Append a PNG chunk: length, type, data, CRC-32 over type and data.
fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// The CRC-32 the PNG format uses (IEEE 802.3, reflected, the same one zlib uses).
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// The Adler-32 the zlib format uses.
#[must_use]
pub fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for byte in data {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Wrap data in a zlib stream of **stored** (uncompressed) deflate blocks.
///
/// Stored blocks cost 5 bytes per 65535-byte block and need no compressor, and every zlib
/// reader accepts them — which is the point: the writer stays small enough to read.
#[must_use]
pub fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
    out.push(0x78); // CMF: deflate, 32K window
    out.push(0x01); // FLG: no dictionary, fastest — and 0x7801 % 31 == 0
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let len = std::cmp::min(65535, data.len() - offset);
            let final_block = u8::from(offset + len == data.len());
            out.push(final_block);
            out.extend_from_slice(&(len as u16).to_le_bytes());
            out.extend_from_slice(&(!(len as u16)).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + len]);
            offset += len;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// One bar of a chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bar {
    /// The bar's label — carried in the spec, not drawn.
    pub label: String,
    /// The bar's value.
    pub value: u64,
    /// The bar's colour.
    pub colour: [u8; 3],
}

/// The colours the chart uses, in the order bars are drawn.
pub const PALETTE: [[u8; 3]; 6] = [
    [0x2C, 0x6E, 0xC7],
    [0xC7, 0x4A, 0x2C],
    [0x3F, 0x8F, 0x5B],
    [0xA0, 0x4C, 0xA8],
    [0xC2, 0x9B, 0x27],
    [0x55, 0x55, 0x66],
];

/// Draw a bar chart: a baseline, a grid, one bar per value, and a legend swatch row.
///
/// The chart is drawn with no text — see the module docs — so the labels are carried by the
/// spec. The legend swatches are drawn in the same order and colours as the bars, which is
/// what lets a critic check the drawing against the data.
#[must_use]
pub fn bar_chart(bars: &[Bar], width: u32, height: u32) -> Image {
    let mut image = Image::new(width, height);
    let white = [0xFF, 0xFF, 0xFF];
    let grid = [0xE2, 0xE2, 0xE6];
    let axis = [0x33, 0x33, 0x38];
    image.fill(0, 0, width, height, white);

    let margin_left = 8u32;
    let margin_right = 8u32;
    let plot_bottom = height.saturating_sub(34); // the legend row lives under the baseline
    let plot_top = 8u32;
    let plot_width = width.saturating_sub(margin_left + margin_right);
    let plot_height = plot_bottom.saturating_sub(plot_top);

    // The grid: five horizontal rules.
    for i in 0..=5u32 {
        let y = plot_top + (plot_height * i) / 5;
        image.fill(i64::from(margin_left), i64::from(y), plot_width, 1, grid);
    }

    let max = bars.iter().map(|b| b.value).max().unwrap_or(0).max(1);
    let slot = plot_width / (bars.len().max(1) as u32);
    let bar_width = (slot * 3 / 4).max(1);
    for (index, bar) in bars.iter().enumerate() {
        let bar_height = u64::from(plot_height) * bar.value / max;
        let x = margin_left + slot * (index as u32) + (slot - bar_width) / 2;
        let y = plot_bottom.saturating_sub(bar_height as u32);
        image.fill(
            i64::from(x),
            i64::from(y),
            bar_width,
            bar_height as u32,
            bar.colour,
        );
    }

    // The baseline and the legend swatches.
    image.fill(
        i64::from(margin_left),
        i64::from(plot_bottom),
        plot_width,
        2,
        axis,
    );
    let swatch = 10u32;
    let mut legend_x = margin_left;
    for bar in bars {
        image.fill(
            i64::from(legend_x),
            i64::from(plot_bottom + 10),
            swatch,
            swatch,
            bar.colour,
        );
        legend_x += swatch + 6;
        if legend_x + swatch > width {
            break;
        }
    }
    // A border, so an empty canvas is visibly empty.
    let border = [0xC8, 0xC8, 0xD0];
    for x in 0..width {
        image.set(i64::from(x), 0, border);
        image.set(i64::from(x), i64::from(height) - 1, border);
    }
    for y in 0..height {
        image.set(0, i64::from(y), border);
        image.set(i64::from(width) - 1, i64::from(y), border);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny inflate for the stored blocks the writer produces — enough to check the bytes.
    fn inflate_stored(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 2usize; // the zlib header
        loop {
            let header = data[i];
            i += 1;
            let len = u16::from_le_bytes([data[i], data[i + 1]]) as usize;
            i += 4; // LEN and NLEN
            out.extend_from_slice(&data[i..i + len]);
            i += len;
            if header & 1 == 1 {
                break;
            }
        }
        out
    }

    #[test]
    fn the_png_has_the_signature_the_header_and_the_end_marker() {
        let image = Image::new(4, 3);
        let png = image.to_png();
        assert_eq!(&png[..8], &SIGNATURE);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 4);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 3);
        assert_eq!(png[png.len() - 8..png.len() - 4], *b"IEND");
    }

    #[test]
    fn every_chunk_carries_a_correct_crc() {
        let image = bar_chart(
            &[Bar {
                label: "a".into(),
                value: 3,
                colour: PALETTE[0],
            }],
            64,
            48,
        );
        let png = image.to_png();
        let mut offset = 8usize;
        let mut chunks = 0;
        while offset < png.len() {
            let len = u32::from_be_bytes([
                png[offset],
                png[offset + 1],
                png[offset + 2],
                png[offset + 3],
            ]) as usize;
            let kind = &png[offset + 4..offset + 8];
            let data = &png[offset + 8..offset + 8 + len];
            let crc = u32::from_be_bytes([
                png[offset + 8 + len],
                png[offset + 9 + len],
                png[offset + 10 + len],
                png[offset + 11 + len],
            ]);
            let mut crc_input = kind.to_vec();
            crc_input.extend_from_slice(data);
            assert_eq!(crc, crc32(&crc_input), "the CRC of chunk {kind:?} is wrong");
            offset += 12 + len;
            chunks += 1;
        }
        assert_eq!(chunks, 3, "IHDR, IDAT and IEND");
    }

    #[test]
    fn the_idat_holds_the_scanlines_a_decoder_would_expect() {
        let mut image = Image::new(2, 2);
        image.set(0, 0, [1, 2, 3]);
        image.set(1, 0, [4, 5, 6]);
        image.set(0, 1, [7, 8, 9]);
        image.set(1, 1, [10, 11, 12]);
        let png = image.to_png();

        // Pull the IDAT payload out and inflate it.
        let mut offset = 8usize;
        let mut idat = Vec::new();
        while offset < png.len() {
            let len = u32::from_be_bytes([
                png[offset],
                png[offset + 1],
                png[offset + 2],
                png[offset + 3],
            ]) as usize;
            let kind = &png[offset + 4..offset + 8];
            if kind == b"IDAT" {
                idat = png[offset + 8..offset + 8 + len].to_vec();
            }
            offset += 12 + len;
        }
        let raw = inflate_stored(&idat);
        assert_eq!(
            raw.len(),
            2 * (1 + 2 * 3),
            "two rows of one filter byte and six pixel bytes"
        );
        assert_eq!(raw[0], 0, "the filter byte is 0 (none)");
        assert_eq!(&raw[1..7], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(&raw[8..14], &[7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn adler_and_crc_agree_with_the_published_check_values() {
        assert_eq!(adler32(b"abc"), 0x024D_0127);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn a_bar_is_drawn_in_its_own_colour_and_the_chart_is_not_empty() {
        let bars = vec![
            Bar {
                label: "identified".into(),
                value: 10,
                colour: PALETTE[0],
            },
            Bar {
                label: "screened".into(),
                value: 6,
                colour: PALETTE[1],
            },
        ];
        let image = bar_chart(&bars, 120, 80);
        assert_eq!(image.pixels.len(), (120 * 80 * 3) as usize);
        // The first bar's colour appears in the canvas.
        assert!(image.pixels.chunks(3).any(|p| p == PALETTE[0]));
        assert!(image.pixels.chunks(3).any(|p| p == PALETTE[1]));
    }

    #[test]
    fn a_zero_valued_bar_does_not_panic_and_the_chart_still_renders() {
        let bars = vec![Bar {
            label: "none".into(),
            value: 0,
            colour: PALETTE[0],
        }];
        let image = bar_chart(&bars, 60, 40);
        assert_eq!(image.width, 60);
    }
}
