//! Table-driven CRC32 (IEEE polynomial 0xEDB88320, reflected). Pure integer arithmetic,
//! no dependencies. The standard zlib/PNG/Ethernet CRC32 — same polynomial as
//! `crc32fast`, computed via const tables derived from the reflected
//! polynomial.
//!
//! Aeneas-extractable: only `u32`/`u64` arithmetic, no `f32`/`f64`, no `unsafe`, no
//! `unwrap`/`expect`/indexing outside the table-build helper (an out-of-bounds index
//! there is impossible by construction — `b & 0xFF` is always in `[0, 256)`).

/// CRC32 reflected polynomial for IEEE 802.3 (the zlib/PNG variant).
const POLY: u32 = 0xEDB8_8320;

/// Compile-time base CRC32 table for one byte; `[u32; 256]`.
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

// For table t, advance a byte's contribution through t further zero
// bytes using the exact same reflected IEEE recurrence. These are not
// a new polynomial or hash; slicing only groups eight serial steps.
const SLICES: [[u32; 256]; 8] = {
    let mut slices = [[0u32; 256]; 8];
    slices[0] = TABLE;
    let mut i = 1;
    while i < 8 {
        let mut b = 0;
        while b < 256 {
            let v = slices[i - 1][b];
            slices[i][b] = (v >> 8) ^ TABLE[(v & 0xff) as usize];
            b += 1;
        }
        i += 1;
    }
    slices
};

#[inline]
fn eight(c: u32, bytes: &[u8; 8]) -> u32 {
    let a = c
        ^ (u32::from(bytes[0])
            | (u32::from(bytes[1]) << 8)
            | (u32::from(bytes[2]) << 16)
            | (u32::from(bytes[3]) << 24));
    SLICES[7][(a & 0xff) as usize]
        ^ SLICES[6][((a >> 8) & 0xff) as usize]
        ^ SLICES[5][((a >> 16) & 0xff) as usize]
        ^ SLICES[4][(a >> 24) as usize]
        ^ SLICES[3][bytes[4] as usize]
        ^ SLICES[2][bytes[5] as usize]
        ^ SLICES[1][bytes[6] as usize]
        ^ SLICES[0][bytes[7] as usize]
}

/// Compute CRC32 over `buf`. Init and final XOR are the unchanged IEEE/zlib
/// convention. Slicing-by-eight uses only integer operations and safe loads;
/// a shorter trailing slice uses the original scalar recurrence.
pub fn crc32(buf: &[u8]) -> u32 {
    let mut c = 0xffff_ffff;
    let mut k = 0;
    while buf.len() - k >= 8 {
        let bytes = [
            buf[k],
            buf[k + 1],
            buf[k + 2],
            buf[k + 3],
            buf[k + 4],
            buf[k + 5],
            buf[k + 6],
            buf[k + 7],
        ];
        c = eight(c, &bytes);
        k += 8;
    }
    while k < buf.len() {
        c = (c >> 8) ^ TABLE[((c ^ u32::from(buf[k])) & 0xff) as usize];
        k += 1;
    }
    c ^ 0xffff_ffff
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

    fn scalar(c: u32, input: &[u8]) -> u32 {
        let mut c = c;
        for b in input {
            c = (c >> 8) ^ TABLE[((c ^ u32::from(*b)) & 0xff) as usize];
        }
        c
    }
    // The transition is linear over GF(2). Exercise its zero vector and
    // all 96 one-bit basis inputs (32 state bits plus 64 data bits).
    #[test]
    fn slice_eight_matches_scalar_transition_basis() {
        assert_eq!(eight(0, &[0; 8]), scalar(0, &[0; 8]));
        for i in 0..32 {
            let c = 1u32 << i;
            assert_eq!(eight(c, &[0; 8]), scalar(c, &[0; 8]));
        }
        for i in 0..64 {
            let mut b = [0; 8];
            b[i / 8] = 1 << (i % 8);
            assert_eq!(eight(0, &b), scalar(0, &b));
        }
        let mut rng = 0x927e54a2u32;
        for _ in 0..4096 {
            let mut b = [0; 8];
            for x in &mut b {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                *x = rng as u8;
            }
            assert_eq!(eight(rng, &b), scalar(rng, &b));
        }
    }
    #[test]
    fn crc_all_lengths_alignments_and_boundaries_match_scalar() {
        let input: Vec<u8> = (0usize..65568)
            .map(|i| ((i * 37) ^ (i >> 4) ^ (i >> 9)) as u8)
            .collect();
        for off in 0..16 {
            for n in 0..=1024 {
                let data = &input[off..off + n];
                assert_eq!(crc32(data), scalar(0xffff_ffff, data) ^ 0xffff_ffff);
            }
            for n in [4095, 4096, 4097, 16383, 16384, 16385, 65535, 65536, 65537] {
                let data = &input[off..off + n];
                assert_eq!(crc32(data), scalar(0xffff_ffff, data) ^ 0xffff_ffff);
            }
        }
    }
}
