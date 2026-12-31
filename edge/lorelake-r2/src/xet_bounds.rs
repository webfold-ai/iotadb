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

// Forward copying is essential when a match overlaps its own destination.
pub fn copy_match(out: &mut [u8], mut pos: usize, end: usize, distance: usize) {
    while pos < end {
        out[pos] = out[pos - distance];
        pos += 1;
    }
}

pub fn regroup(input: &[u8], out: &mut [u8], mut pos: usize) {
    while pos < input.len() {
        out[pos] = input[lane_source(pos, input.len())];
        pos += 1;
    }
}

fn copy_literal(input: &[u8], out: &mut [u8], mut pos: usize, end: usize, mut at: usize) {
    while pos < end {
        out[pos] = input[at];
        pos += 1;
        at += 1;
    }
}

// LZ4 instructions carry the literal offset, backward distance (zero for
// literals), and exclusive output end. Recheck even the parser's bounds.
pub fn replay(input: &[u8], out: &mut [u8], runs: &[(usize, usize, usize)]) -> bool {
    let mut i = 0;
    let mut pos = 0;
    while i < runs.len() {
        let (at, distance, end) = runs[i];
        if end <= pos || end > out.len() {
            return false;
        }
        if distance == 0 {
            if at > input.len() || end - pos > input.len() - at {
                return false;
            }
            copy_literal(input, out, pos, end, at);
        } else {
            if distance > pos {
                return false;
            }
            copy_match(out, pos, end, distance);
        }
        pos = end;
        i += 1;
    }
    pos == out.len()
}
