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

pub fn complete(low: usize, expected: usize, high: usize) -> bool {
    low == expected && high == 0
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

// Parse the modern Xet LZ4 subset into the same runs consumed by replay.
// Use absolute cursors so a literal cannot be rebased onto a different block.
pub fn length(a: &[u8], mut p: usize, limit: usize, mut n: usize) -> Option<(usize, usize)> {
    if n == 15 {
        loop {
            if p >= limit {
                return None;
            }
            let b = a[p] as usize;
            p += 1;
            n += b;
            if n > 131072 {
                return None;
            }
            if b != 255 {
                break;
            }
        }
    }
    Some((p, n))
}

pub struct Sequence {
    pub next: usize,
    pub literal: usize,
    pub middle: usize,
    pub distance: usize,
    pub finish: usize,
}

#[expect(
    clippy::question_mark,
    reason = "Expose explicit failure branches to Charon"
)]
pub fn sequence(a: &[u8], p: usize, limit: usize, base: usize, pos: usize) -> Option<Sequence> {
    let tag = a[p] as usize;
    let (literal, n) = match length(a, p + 1, limit, tag / 16) {
        Some(pair) => pair,
        None => return None,
    };
    let after = literal + n;
    let middle = pos + n;
    if middle > 131072 {
        return None;
    }
    if after == limit {
        return Some(Sequence {
            next: after,
            literal,
            middle,
            distance: 0,
            finish: middle,
        });
    }
    if after + 2 > limit {
        return None;
    }
    let distance = a[after] as usize + 256 * a[after + 1] as usize;
    if distance == 0 || base + distance > middle {
        return None;
    }
    let (next, extra) = match length(a, after + 2, limit, tag % 16) {
        Some(pair) => pair,
        None => return None,
    };
    let finish = middle + 4 + extra;
    if finish > 131072 || next >= limit {
        return None;
    }
    Some(Sequence {
        next,
        literal,
        middle,
        distance,
        finish,
    })
}

pub fn descriptor(a: &[u8]) -> Option<(usize, usize)> {
    if a.len() < 7 {
        return None;
    }
    if a[0] != 4 || a[1] != 34 || a[2] != 77 || a[3] != 24 {
        return None;
    }
    let flags = a[4] as usize;
    if flags / 64 != 1 || flags % 4 != 0 {
        return None;
    }
    let start = if flags / 8 % 2 == 1 { 15 } else { 7 };
    if start > a.len() {
        return None;
    }
    Some((start, flags))
}

// The compressed block word is little-endian. Separating the flag before
// the multiply keeps all arithmetic in range even on wasm32.
pub fn block_word(a: &[u8], p: usize) -> (usize, bool) {
    let hi = a[p + 3] as usize;
    let n =
        a[p] as usize + 256 * a[p + 1] as usize + 65536 * a[p + 2] as usize + 16777216 * (hi % 128);
    (n, hi >= 128)
}

pub type Run = (usize, usize, usize);

#[expect(
    clippy::question_mark,
    reason = "Expose explicit failure branches to Charon"
)]
pub fn compressed(
    a: &[u8],
    mut p: usize,
    limit: usize,
    base: usize,
    mut pos: usize,
    runs: &mut Vec<Run>,
) -> Option<usize> {
    while p < limit {
        let s = match sequence(a, p, limit, base, pos) {
            Some(x) => x,
            None => return None,
        };
        if s.middle != pos {
            runs.push((s.literal, 0, s.middle));
        }
        if s.distance != 0 {
            runs.push((0, s.distance, s.finish));
        }
        pos = s.finish;
        p = s.next;
    }
    Some(pos)
}

#[expect(
    clippy::question_mark,
    reason = "Expose explicit failure branches to Charon"
)]
pub fn parse(a: &[u8]) -> Option<Vec<Run>> {
    if a.len() > 132096 {
        return None;
    }
    let (mut p, flags) = match descriptor(a) {
        Some(pair) => pair,
        None => return None,
    };
    let check = if flags / 16 % 2 == 1 { 4 } else { 0 };
    let mut runs = Vec::new();
    let mut pos = 0;
    while p + 4 <= a.len() {
        let (size, raw) = block_word(a, p);
        p += 4;
        if size == 0 {
            if raw || !terminal(a.len() - p, flags / 4 % 2 == 1) {
                return None;
            }
            return Some(runs);
        }
        if !block_fits(a.len() - p, size, check) {
            return None;
        }
        let limit = p + size;
        let before = pos;
        if raw {
            pos += size;
            if pos > 131072 {
                return None;
            }
            runs.push((p, 0, pos));
        } else {
            let base = if flags / 32 % 2 == 1 { pos } else { 0 };
            pos = match compressed(a, p, limit, base, pos, &mut runs) {
                Some(n) => n,
                None => return None,
            };
        }
        if !valid_block(a, p, limit, check, before, pos) {
            return None;
        }
        p = limit + check;
    }
    None
}

pub fn frame(a: &[u8], out: &mut [u8]) -> bool {
    match parse(a) {
        Some(runs) => replay(a, out, &runs),
        None => false,
    }
}

// XXH32, seed zero. The descriptor hashes FLG through the optional size,
// blocks hash stored bytes, and the trailer hashes bytes before BG4 undo.
fn le(a: &[u8], p: usize) -> u32 {
    a[p] as u32 | (a[p + 1] as u32) << 8 | (a[p + 2] as u32) << 16 | (a[p + 3] as u32) << 24
}
fn round(v: u32, w: u32) -> u32 {
    v.wrapping_add(w.wrapping_mul(2246822519))
        .rotate_left(13)
        .wrapping_mul(2654435761)
}
fn avalanche(mut h: u32) -> u32 {
    h = (h ^ (h >> 15)).wrapping_mul(2246822519);
    h = (h ^ (h >> 13)).wrapping_mul(3266489917);
    h ^ (h >> 16)
}
pub fn xxh(a: &[u8], mut p: usize, end: usize) -> u32 {
    let len = (end - p) as u32;
    let mut h = 374761393u32;
    if len >= 16 {
        let mut v1 = 606290984u32;
        let mut v2 = 2246822519u32;
        let mut v3 = 0u32;
        let mut v4 = 1640531535u32;
        while p + 16 <= end {
            v1 = round(v1, le(a, p));
            v2 = round(v2, le(a, p + 4));
            v3 = round(v3, le(a, p + 8));
            v4 = round(v4, le(a, p + 12));
            p += 16;
        }
        h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
    }
    tail(a, p, end, h.wrapping_add(len))
}
fn tail(a: &[u8], mut p: usize, end: usize, mut h: u32) -> u32 {
    while p + 4 <= end {
        h = h
            .wrapping_add(le(a, p).wrapping_mul(3266489917))
            .rotate_left(17)
            .wrapping_mul(668265263);
        p += 4;
    }
    while p < end {
        h = h
            .wrapping_add((a[p] as u32).wrapping_mul(374761393))
            .rotate_left(11)
            .wrapping_mul(2654435761);
        p += 1;
    }
    avalanche(h)
}

// In this bounded profile only BD=0x40 can constrain an otherwise legal
// block. The next larger BD permits 256 KiB, beyond the whole input cap.
fn valid_block(a: &[u8], p: usize, end: usize, check: usize, before: usize, after: usize) -> bool {
    if a[5] == 64 && (end - p > 65536 || after > before + 65536) {
        return false;
    }
    check == 0 || xxh(a, p, end) == le(a, end)
}

fn supported(bd: u8) -> bool {
    bd == 64 || bd == 80 || bd == 96 || bd == 112
}

fn envelope(a: &[u8], out: &[u8]) -> bool {
    if a.len() < 11 || out.len() > 131072 {
        return false;
    }
    if !supported(a[5]) {
        return false;
    }
    let flags = a[4] as usize;
    let header = if flags / 8 % 2 == 1 { 14 } else { 6 };
    if a.len() < header + 5 {
        return false;
    }
    if (xxh(a, 4, header) >> 8) as u8 != a[header] {
        return false;
    }
    if header == 14 && !complete(le(a, 6) as usize, out.len(), le(a, 10) as usize) {
        return false;
    }
    flags / 4 % 2 == 0 || xxh(out, 0, out.len()) == le(a, a.len() - 4)
}

pub fn verified_frame(a: &[u8], out: &mut [u8]) -> bool {
    frame(a, out) && envelope(a, out)
}
