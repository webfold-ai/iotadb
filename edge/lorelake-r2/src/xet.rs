//! Xet wire operations. The module only handles bounded, synchronous slices.
//! Addresses are the public Xet protocol domains (xet-core 2e226f8).
use super::INPUT;
use std::{cell::RefCell, fmt::Write};

const LEAF: [u8; 32] = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];
const PARENT: [u8; 32] = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];
#[path = "xet_bounds.rs"]
mod bounds;
use bounds::MAX;
type Node = ([u8; 32], u64);
thread_local! { static RESULT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) }; }

fn display(hash: &[u8; 32]) -> String {
    let mut result = String::with_capacity(64);
    for word in hash.as_chunks::<8>().0 {
        write!(result, "{:016x}", u64::from_le_bytes(*word)).unwrap();
    }
    result
}

fn root(mut nodes: Vec<Node>, file: bool) -> String {
    if nodes.is_empty() {
        return "0".repeat(64);
    }
    while nodes.len() > 1 {
        let mut next = Vec::new();
        let mut rest = &nodes[..];
        while !rest.is_empty() {
            let n = (2..rest.len().min(9))
                .find(|&i| rest[i].0[24] & 3 == 0)
                .map_or(rest.len().min(9), |i| i + 1);
            let mut text = String::new();
            let mut total = 0;
            for (hash, len) in &rest[..n] {
                writeln!(text, "{} : {}", display(hash), len).unwrap();
                total += len;
            }
            next.push((
                *blake3::keyed_hash(&PARENT, text.as_bytes()).as_bytes(),
                total,
            ));
            rest = &rest[n..];
        }
        nodes = next;
    }
    let raw = nodes[0].0;
    if file {
        display(blake3::keyed_hash(&[0; 32], &raw).as_bytes())
    } else {
        display(&raw)
    }
}

fn leaf(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(blake3::keyed_hash(&LEAF, bytes).as_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
}

// Return full CDC chunks only. The caller replays the unfinished suffix.
fn scan(mut bytes: &[u8], end: bool) -> Vec<u8> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let mut gear = gearhash::Hasher::default();
        let skip = 8192 - 65;
        let mut pos = skip.min(bytes.len());
        let limit = bytes.len().min(MAX);
        while let Some(n) = gear.next_match(&bytes[pos..limit], 0xffff000000000000) {
            pos += n;
            if pos >= 8192 {
                break;
            }
        }
        let len = bounds::chunk_len(pos, limit, end);
        if len == 0 {
            break;
        }
        leaf(&bytes[..len], &mut out);
        bytes = &bytes[len..];
    }
    out
}

fn decode(bytes: &[u8], scheme: u32, len: usize) -> Option<Vec<u8>> {
    if !bounds::frame_allowed(scheme, bytes.len(), len) {
        return None;
    }
    if scheme == 0 {
        return Some(bytes.to_vec());
    }
    let mut decoded = vec![0; len];
    if !bounds::verified_frame(bytes, &mut decoded) {
        return None;
    }
    if scheme == 2 {
        let mut plain = vec![0; len];
        bounds::regroup(&decoded, &mut plain, 0);
        return Some(plain);
    }
    Some(decoded)
}

// Output is copied before the next call. No request state is kept across awaits.
#[no_mangle]
pub extern "C" fn xet_op(op: u32, arg: u32) -> usize {
    INPUT.with(|buf| {
        RESULT.with(|result| {
            let bytes = buf.borrow();
            let mut out = result.borrow_mut();
            *out = match op {
                0 => scan(&bytes, arg != 0),
                1 if bytes.len() % 36 == 0 => {
                    let nodes = bytes
                        .as_chunks::<36>()
                        .0
                        .iter()
                        .map(|r| {
                            (
                                r[..32].try_into().unwrap(),
                                u32::from_le_bytes(r[32..].try_into().unwrap()) as u64,
                            )
                        })
                        .collect();
                    root(nodes, arg != 0).into_bytes()
                }
                2..=4 => decode(&bytes, op - 2, arg as usize).unwrap_or_default(),
                5 => {
                    let mut v = Vec::new();
                    leaf(&bytes, &mut v);
                    v
                }
                // xet-core metadata_shard/chunk_verification.rs
                6 if bytes.len().is_multiple_of(32) => blake3::keyed_hash(
                    &[
                        127, 24, 87, 214, 206, 86, 237, 102, 18, 127, 249, 19, 231, 165, 195, 243,
                        164, 205, 38, 213, 181, 219, 73, 230, 65, 36, 152, 127, 40, 251, 148, 195,
                    ],
                    &bytes,
                )
                .as_bytes()
                .to_vec(),
                _ => Vec::new(),
            };
            out.len()
        })
    })
}

#[no_mangle]
pub extern "C" fn xet_output() -> usize {
    RESULT.with(|v| v.borrow().as_ptr() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdc_is_independent_of_transport_boundaries() {
        let bytes: Vec<_> = (0..500_003u64)
            .map(|i| (i.wrapping_mul(7139) ^ (i >> 5)) as u8)
            .collect();
        let whole = scan(&bytes, true);
        for stride in [8191, 8192, 8193, 65536, 131071, 131072, 197653] {
            let mut parts = Vec::new();
            let mut carry = Vec::new();
            for part in bytes.chunks(stride) {
                carry.extend_from_slice(part);
                let records = scan(&carry, false);
                let consumed: usize = records
                    .as_chunks::<36>()
                    .0
                    .iter()
                    .map(|r| u32::from_le_bytes(r[32..].try_into().unwrap()) as usize)
                    .sum();
                carry.drain(..consumed);
                parts.extend(records);
            }
            parts.extend(scan(&carry, true));
            assert_eq!(parts, whole);
        }
    }

    #[test]
    fn bounded_decoding_and_lane_order() {
        use std::io::Write;
        let data: Vec<_> = (0..4099).map(|i| (i % 137) as u8).collect();
        for scheme in [1, 2] {
            let mut frame = lz4_flex::frame::FrameEncoder::new(Vec::new());
            if scheme == 2 {
                for lane in 0..4 {
                    frame
                        .write_all(
                            &data
                                .iter()
                                .skip(lane)
                                .step_by(4)
                                .copied()
                                .collect::<Vec<_>>(),
                        )
                        .unwrap();
                }
            } else {
                frame.write_all(&data).unwrap();
            }
            let bytes = frame.finish().unwrap();
            assert_eq!(decode(&bytes, scheme, data.len()).unwrap(), data);
            assert!(decode(&bytes, scheme, data.len() - 1).is_none());
            for cut in 1..=4 {
                assert!(decode(&bytes[..bytes.len() - cut], scheme, data.len()).is_none());
            }
            assert!(decode(&bytes[..bytes.len() / 2], scheme, data.len()).is_none());
        }
        assert!(decode(&data, 3, data.len()).is_none());
        assert!(decode(&data, 0, MAX + 1).is_none());
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use hegel::{generators as gs, TestCase};
    use proptest::prelude::*;

    // Feed the production CDC scanner irregular transport splits, then check
    // coverage, ordered content identity, and carry bounds separately.
    #[hegel::test(test_cases = 128)]
    fn arbitrary_splits(tc: TestCase) {
        let n: usize = tc.draw(gs::integers().min_value(1).max_value(3 * MAX));
        let mut seed: u64 = tc.draw(gs::integers());
        let data: Vec<_> = (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 32) as u8
            })
            .collect();
        let mut cursor = 0;
        let mut actual = Vec::new();
        let mut stop = 0;
        while stop < n {
            let width: usize = tc.draw(gs::integers().min_value(4096).max_value(MAX + 1));
            stop = n.min(stop + width);
            let batch = scan(&data[cursor..stop], stop == n);
            for record in batch.as_chunks::<36>().0 {
                let len = u32::from_le_bytes(record[32..].try_into().unwrap()) as usize;
                assert!((1..=MAX).contains(&len) && cursor + len <= stop);
                assert!(len >= 8192 || cursor + len == n);
                assert_eq!(
                    &record[..32],
                    blake3::keyed_hash(&LEAF, &data[cursor..cursor + len]).as_bytes()
                );
                cursor += len;
            }
            assert!(stop - cursor < MAX);
            actual.extend(batch);
        }
        assert_eq!(cursor, n);
        assert_eq!(actual, scan(&data, true));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]
        #[test]
        fn lane_roundtrip(data in prop::collection::vec(any::<u8>(), 1..8193)) {
            use std::io::Write;
            let grouped: Vec<_> = (0..4).flat_map(|i| data.iter().skip(i).step_by(4).copied()).collect();
            let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
            encoder.write_all(&grouped).unwrap();
            let frame = encoder.finish().unwrap();
            prop_assert_eq!(decode(&frame,2,data.len()),Some(data.clone()));
            prop_assert!(decode(&frame,2,data.len()+1).is_none());
            prop_assert!(decode(&frame,2,data.len()-1).is_none());
        }
        #[test]
        fn malformed_frames_do_not_escape_bounds(bytes in prop::collection::vec(any::<u8>(),0..512),
            declared in 0usize..=MAX+1, scheme in 0u32..5) {
            if let Some(result) = decode(&bytes,scheme,declared) {
                prop_assert!((1..=MAX).contains(&declared));
                prop_assert_eq!(result.len(), declared);
                prop_assert!(scheme<=2);
                if scheme == 0 { prop_assert_eq!(result,bytes); }
            }
        }
    }
}

#[cfg(test)]
mod decoder_checks {
    use super::*;
    use lz4_flex::frame::{BlockMode, BlockSize, FrameEncoder, FrameInfo};
    use std::io::Write;

    #[test]
    fn multi_block_and_checksums() {
        let data: Vec<_> = (0..MAX).map(|i| ((i % 65521) % 251) as u8).collect();
        for mode in [BlockMode::Linked, BlockMode::Independent] {
            for check in [false, true] {
                let info = FrameInfo::new()
                    .block_mode(mode)
                    .block_size(BlockSize::Max64KB)
                    .content_size(Some(MAX as u64))
                    .block_checksums(check)
                    .content_checksum(check);
                let mut encoder = FrameEncoder::with_frame_info(info, Vec::new());
                encoder.write_all(&data).unwrap();
                let mut bytes = encoder.finish().unwrap();
                assert_eq!(decode(&bytes, 1, MAX).unwrap(), data);
                *bytes.last_mut().unwrap() ^= 1;
                assert!(decode(&bytes, 1, MAX).is_none());
            }
        }
    }

    #[test]
    fn independent_guards() {
        use std::io::Read;
        for n in [1, 3, 4, 7, 12, 15, 16, 17, 31, 32, 33, 65536, 65537, MAX] {
            let data: Vec<_> = (0..n).map(|i| (i % 113) as u8).collect();
            let info = FrameInfo::new()
                .block_size(BlockSize::Max64KB)
                .block_checksums(true)
                .content_checksum(true)
                .content_size(Some(n as u64));
            let mut enc = FrameEncoder::with_frame_info(info, Vec::new());
            enc.write_all(&data).unwrap();
            let bytes = enc.finish().unwrap();
            let mut oracle = Vec::new();
            lz4_flex::frame::FrameDecoder::new(bytes.as_slice())
                .read_to_end(&mut oracle)
                .unwrap();
            assert_eq!(decode(&bytes, 1, n), Some(oracle));
            let mut p = 15;
            let mut corrupt = vec![14, bytes.len() - 4];
            loop {
                let size = u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()) & 0x7fff_ffff;
                if size == 0 {
                    break;
                }
                p += 4 + size as usize;
                corrupt.push(p);
                p += 4;
            }
            for i in corrupt {
                let mut bad = bytes.clone();
                bad[i] ^= 1;
                assert!(decode(&bad, 1, n).is_none());
            }
            for (i, mask) in [(6, 1), (10, 1), (13, 128), (5, 1), (5, 128)] {
                let mut bad = bytes.clone();
                bad[i] ^= mask;
                bad[14] = (bounds::xxh(&bad, 4, 14) >> 8) as u8;
                assert!(decode(&bad, 1, n).is_none());
            }
        }
    }

    #[test]
    fn replay_rejects_bad_programs() {
        let mut out = [0; 12];
        assert!(bounds::replay(b"abc", &mut out, &[(0, 0, 3), (0, 3, 12)]));
        assert_eq!(&out, b"abcabcabcabc");
        for op in [
            (0, 4, 12),
            (0, 1, 13),
            (0, 1, 3),
            (usize::MAX, 0, 12),
            (0, 0, 12),
            (0, 1, 11),
        ] {
            assert!(!bounds::replay(b"abc", &mut out, &[(0, 0, 3), op]));
        }
        for bad in [
            &[240, 255][..],
            &[0, 0, 0],
            &[0, 1, 0],
            &[0x1f, 1, 1, 0, 255],
        ] {
            assert!(bounds::compressed(bad, 0, bad.len(), 0, 0, &mut Vec::new()).is_none());
        }
    }
}

#[cfg(test)]
mod wire_checks {
    use super::*;

    #[test]
    fn saturated_lengths_and_cutoffs() {
        // An exact multiple of 255 still needs its terminating zero.
        for count in 0..=514 {
            let mut bytes = vec![255; count];
            assert!(bounds::length(&bytes, 0, count, 15).is_none());
            bytes.push(0);
            let n = 15 + 255 * count;
            assert_eq!(
                bounds::length(&bytes, 0, bytes.len(), 15),
                (n <= MAX).then_some((bytes.len(), n))
            );
        }
        let mut bytes = vec![255; (MAX - 15) / 255];
        bytes.push(((MAX - 15) % 255) as u8);
        assert_eq!(
            bounds::length(&bytes, 0, bytes.len(), 15),
            Some((bytes.len(), MAX))
        );
        *bytes.last_mut().unwrap() += 1;
        assert!(bounds::length(&bytes, 0, bytes.len(), 15).is_none());
    }

    #[test]
    fn raw_then_back_reference_obeys_block_dictionary() {
        // Test the structural parser directly. The header-check byte is a
        // placeholder because checksum enforcement belongs to the outer gate.
        let mut frame = vec![4, 34, 77, 24, 0x40, 0x40, 0];
        frame.extend_from_slice(&0x8000_0003u32.to_le_bytes());
        frame.extend_from_slice(b"abc");
        let block = [0x05, 3, 0, 0x50, b'1', b'2', b'3', b'4', b'5'];
        frame.extend_from_slice(&(block.len() as u32).to_le_bytes());
        frame.extend_from_slice(&block);
        frame.extend_from_slice(&0u32.to_le_bytes());
        let mut dst = [0; 17];
        assert!(bounds::frame(&frame, &mut dst));
        assert_eq!(&dst, b"abcabcabcabc12345");
        for i in 0..frame.len() {
            assert!(bounds::parse(&frame[..i]).is_none());
        }
        frame[4] |= 0x20;
        assert!(bounds::parse(&frame).is_none());
        frame[4] &= !0x20;
        frame[19] = 4;
        assert!(bounds::parse(&frame).is_none());
        frame[19] = 3;
        frame.push(0);
        assert!(bounds::parse(&frame).is_none());
    }
}
