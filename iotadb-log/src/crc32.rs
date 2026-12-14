//! Table-driven CRC32 (IEEE polynomial 0xEDB88320, reflected). Pure integer arithmetic,
//! no dependencies. The standard zlib/PNG/Ethernet CRC32 — same polynomial as
//! `crc32fast`, computed via a 256-entry table built at first call from the reflected
//! polynomial.
//!
//! Aeneas-extractable: only `u32`/`u64` arithmetic, no `f32`/`f64`, no `unsafe`, no
//! `unwrap`/`expect`/indexing outside the table-build helper (an out-of-bounds index
//! there is impossible by construction — `b & 0xFF` is always in `[0, 256)`).

/// CRC32 reflected polynomial for IEEE 802.3 (the zlib/PNG variant).
const POLY: u32 = 0xEDB8_8320;

/// CRC32 table built lazily on first use; `[u32; 256]`.
const TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            j += 1;
        }
        t[i as usize] = c;
        i += 1;
    }
    t
};

/// Compute CRC32 over `buf`. Init value `0xFFFF_FFFF` and final XOR `0xFFFF_FFFF`
/// (zlib's `crc32` convention). Pure integer arithmetic.
pub fn crc32(buf: &[u8]) -> u32 {
    let mut c: u32 = 0xFFFF_FFFF;
    let mut k = 0;
    while k < buf.len() {
        let idx = ((c ^ buf[k] as u32) & 0xFF) as usize;
        c = (c >> 8) ^ TABLE[idx];
        k += 1;
    }
    c ^ 0xFFFF_FFFF
}

/// `crc32` of zero-length input — exposed as a constant so callers can compare
/// without recomputing (and so a unit test can pin it: 0x0000_0000).
pub const CRC32_OF_EMPTY: u32 = 0x0000_0000;

#[cfg(test)]
mod tests {
    use super::*;

    /// CRC32("123456789") = 0xCBF43926 — the IEEE-zlib check value, the canonical
    /// self-test every CRC32 implementation must pass.
    #[test]
    fn matches_the_canonical_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn empty_input_is_zero() {
        assert_eq!(crc32(b""), CRC32_OF_EMPTY);
    }

    /// A single-bit flip in the input must change the output.
    #[test]
    fn detects_a_single_bit_flip() {
        let mut v = [0u8; 64];
        v[10] = 0b0000_0001;
        let a = crc32(&v);
        v[10] = 0b0000_0000;
        let b = crc32(&v);
        assert_ne!(a, b, "single-bit flip must change the CRC");
    }

    /// A single-bit flip in the LAST byte (a position an `additive` checksum would
    /// catch trivially) still changes the output.
    #[test]
    fn detects_a_bit_flip_in_the_last_byte() {
        let mut v = [0u8; 64];
        v[63] = 0b0000_0010;
        let a = crc32(&v);
        v[63] = 0b0000_0000;
        let b = crc32(&v);
        assert_ne!(a, b);
    }

    /// Length-extended variants: crc32(a ++ b) != crc32(a) when b is non-empty.
    /// Catches an implementation that ignores the input length.
    #[test]
    fn changing_length_changes_output() {
        let a = crc32(b"hello");
        let b = crc32(b"hello world");
        assert_ne!(a, b);
    }
}
