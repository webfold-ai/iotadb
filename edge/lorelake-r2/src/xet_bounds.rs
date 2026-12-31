//! Shared production and Charon entry points. All lengths are in bytes.
pub const MAX: usize = 128 * 1024;

pub fn frame_allowed(scheme: u32, encoded: usize, decoded: usize) -> bool {
    decoded != 0
        && decoded <= MAX
        && encoded <= MAX + 1024
        && (if scheme == 0 {
            encoded == decoded
        } else {
            scheme == 1 || scheme == 2
        })
}

// A zero length defers a partial chunk to the next transport block.
pub fn chunk_len(pos: usize, limit: usize, end: bool) -> usize {
    if pos >= 8192 {
        pos
    } else if limit == MAX || end {
        limit
    } else {
        0
    }
}

pub fn complete(produced: usize, expected: usize, trailing: usize) -> bool {
    produced == expected && trailing == 0
}

// Destination i belongs to lane i mod 4. The uneven lanes at the start
#[expect(
    clippy::manual_div_ceil,
    reason = "Expose checked arithmetic to Aeneas"
)]
pub fn lane_source(i: usize, len: usize) -> usize {
    let lane = i % 4;
    let row = i / 4;
    if lane == 0 {
        row
    } else if lane == 1 {
        row + (len + 3) / 4
    } else if lane == 2 {
        row + (len + 3) / 4 + (len + 2) / 4
    } else {
        row + (len + 3) / 4 + (len + 2) / 4 + (len + 1) / 4
    }
}

// The caller has already consumed the four-byte block header. Subtract
// only after the bound check, including on 32-bit Worker targets.
pub fn block_fits(left: usize, payload: usize, check: usize) -> bool {
    payload > 0 && payload <= left && check <= left - payload
}

pub fn terminal(left: usize, checksum: bool) -> bool {
    if checksum {
        left == 4
    } else {
        left == 0
    }
}
