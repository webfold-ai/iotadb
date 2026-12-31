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
