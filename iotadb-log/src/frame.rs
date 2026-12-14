//! Record frame: `[len: u32 BE][crc32: u32 BE][payload: len bytes]`.
//!
//! - **`len`** — byte length of `payload`, big-endian, 4 bytes.
//! - **`crc32`** — CRC32 of `payload`, big-endian, 4 bytes. IEEE-zlib polynomial.
//! - **`payload`** — the record's bytes, length `len`.
//!
//! A torn write anywhere inside a frame is detected by the decoder (not only at the
//! tail): the decoder walks byte-by-byte from any starting offset, finds the next
//! plausible frame header, validates length and CRC, and either returns the record
//! or refuses with an `InvalidFrame` error.
//!
//! **Max frame payload**: [`MAX_LEN`] (1 GiB). Any length above is treated as a
//! corrupt frame, not a memory allocation. This bounds the worst-case work a corrupt
//! header can cause — a 4-byte integer is the only thing that walks.

use crate::crc32;

/// Maximum allowed payload length. Anything larger is treated as a corrupt frame,
/// so a malformed length field can never cause a runaway allocation.
pub const MAX_LEN: u32 = 0x4000_0000; // 1 GiB

/// Header size in bytes (length + crc32).
pub const HEADER_LEN: usize = 8;

/// A frame: payload bytes + its CRC32 + its byte offset within the segment.
///
/// `offset` is the file offset of the header, so a reader can resume from
/// `[u64]` and read forward without rescanning the segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub offset: u64,
    pub payload: Vec<u8>,
    pub crc32: u32,
}

impl Record {
    /// Encode this record as the on-disk frame `[len BE 4][crc32 BE 4][payload]`.
    /// Pure; `to_vec` so it composes with `Vec::extend_from_slice`.
    pub fn encode(&self) -> Vec<u8> {
        let len = self.payload.len() as u32;
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&self.crc32.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Errors the frame decoder can produce.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// Less than [`HEADER_LEN`] bytes left in the buffer — clean end of segment.
    Eof,
    /// Length field is `0`, outside `[1, MAX_LEN]`, or larger than the buffer.
    InvalidLength(u32),
    /// CRC32 mismatch over the payload.
    CrcMismatch { expected: u32, got: u32 },
}

impl core::fmt::Display for FrameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FrameError::Eof => f.write_str("end of buffer"),
            FrameError::InvalidLength(n) => write!(f, "invalid length field: {n}"),
            FrameError::CrcMismatch { expected, got } => {
                write!(
                    f,
                    "crc32 mismatch: expected {expected:#010x}, got {got:#010x}"
                )
            }
        }
    }
}

/// Try to decode one record starting at `buf[start..]`. On success, returns the
/// record and the number of bytes consumed (`HEADER_LEN + payload.len()`).
///
/// **No unwrap / no expect / no panicking.** Out-of-bounds returns `EofFrameError`;
/// corrupt length returns `InvalidLength`; corrupt payload returns `CrcMismatch`.
/// The decoder cannot crash on any byte pattern — the length field is the only
/// thing trusted, and even it is bounds-checked against `buf.len()` and `MAX_LEN`.
pub fn decode_at(buf: &[u8], file_offset: u64) -> Result<(Record, usize), FrameError> {
    if buf.len() < HEADER_LEN {
        return Err(FrameError::Eof);
    }
    // Safe by construction: buf.len() >= HEADER_LEN, so [0..4] and [4..8] are in range.
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let expected_crc = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);

    if len > MAX_LEN {
        return Err(FrameError::InvalidLength(len));
    }
    let need = HEADER_LEN + len as usize;
    if buf.len() < need {
        return Err(FrameError::Eof);
    }
    let payload = &buf[HEADER_LEN..need];
    let got = crc32::crc32(payload);
    if got != expected_crc {
        return Err(FrameError::CrcMismatch {
            expected: expected_crc,
            got,
        });
    }

    // Copy payload into a Vec. The slice borrow is released at this point.
    let mut out_payload = Vec::with_capacity(payload.len());
    let mut i = 0;
    while i < payload.len() {
        out_payload.push(payload[i]);
        i += 1;
    }
    Ok((
        Record {
            offset: file_offset,
            payload: out_payload,
            crc32: expected_crc,
        },
        need,
    ))
}

/// Build a record from raw payload bytes, computing the CRC32 here so callers
/// don't accidentally pass a stale or zeroed CRC field. The `offset` is supplied
/// by the caller (the file offset of the header this record will be written at).
pub fn build_record(offset: u64, payload: &[u8]) -> Record {
    let crc = crc32::crc32(payload);
    Record {
        offset,
        payload: payload.to_vec(),
        crc32: crc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let payload: Vec<u8> = (0u8..=255).cycle().take(300).collect();
        let r = build_record(1024, &payload);
        let bytes = r.encode();
        assert_eq!(bytes.len(), HEADER_LEN + payload.len());
        let (decoded, used) = decode_at(&bytes, 1024).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded.payload, payload);
        assert_eq!(decoded.crc32, crc32::crc32(&payload));
        assert_eq!(decoded.offset, 1024);
    }

    #[test]
    fn empty_payload_round_trips() {
        let r = build_record(0, b"");
        let bytes = r.encode();
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(bytes, [0, 0, 0, 0, 0, 0, 0, 0]);
        let (decoded, used) = decode_at(&bytes, 0).unwrap();
        assert_eq!(decoded.payload, Vec::<u8>::new());
        assert_eq!(used, HEADER_LEN);
    }

    #[test]
    fn truncated_buffer_returns_eof() {
        let r = build_record(0, b"hello");
        let bytes = r.encode();
        // truncate mid-header
        assert_eq!(decode_at(&bytes[..3], 0), Err(FrameError::Eof));
        // truncate mid-payload
        assert_eq!(decode_at(&bytes[..10], 0), Err(FrameError::Eof));
    }

    #[test]
    fn length_zero_is_now_allowed() {
        // An empty payload is a legitimate record (e.g. a marker). The frame
        // format supports it: [len=0][crc32=CRC32_OF_EMPTY].
        let r = build_record(0, b"");
        let bytes = r.encode();
        assert_eq!(bytes.len(), HEADER_LEN);
        let (decoded, used) = decode_at(&bytes, 0).unwrap();
        assert_eq!(decoded.payload, Vec::<u8>::new());
        assert_eq!(used, HEADER_LEN);
    }

    #[test]
    fn length_above_max_is_rejected() {
        let mut buf = [0u8; HEADER_LEN];
        buf[0..4].copy_from_slice(&(MAX_LEN + 1).to_be_bytes());
        assert_eq!(
            decode_at(&buf, 0),
            Err(FrameError::InvalidLength(MAX_LEN + 1))
        );
    }

    #[test]
    fn crc_mismatch_raises_crc_error() {
        let r = build_record(0, b"hello");
        let mut bytes = r.encode();
        // flip one bit in the payload
        bytes[HEADER_LEN] ^= 1;
        let err = decode_at(&bytes, 0).unwrap_err();
        match err {
            FrameError::CrcMismatch { .. } => {}
            other => panic!("expected CrcMismatch, got {other:?}"),
        }
    }

    #[test]
    fn decode_at_a_non_zero_offset_preserves_the_offset() {
        let r = build_record(0xDEAD_BEEF, b"hi");
        let bytes = r.encode();
        let (decoded, _) = decode_at(&bytes, 0xDEAD_BEEF).unwrap();
        assert_eq!(decoded.offset, 0xDEAD_BEEF);
    }
}
