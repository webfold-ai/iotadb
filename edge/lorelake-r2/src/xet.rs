//! Xet wire operations. The module only handles bounded, synchronous slices.
//! Addresses are the public Xet protocol domains (xet-core 2e226f8).
use super::INPUT;
use std::{cell::RefCell, fmt::Write, io::Read};

const LEAF: [u8; 32] = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];
const PARENT: [u8; 32] = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];
const MAX: usize = 128 * 1024;
type Node = ([u8; 32], u64);
thread_local! { static RESULT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) }; }

fn display(hash: &[u8; 32]) -> String {
    let mut result = String::with_capacity(64);
    for word in hash.chunks_exact(8) {
        write!(
            result,
            "{:016x}",
            u64::from_le_bytes(word.try_into().unwrap())
        )
        .unwrap();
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
        let len = if pos >= 8192 {
            pos
        } else if limit == MAX || end {
            limit
        } else {
            break;
        };
        leaf(&bytes[..len], &mut out);
        bytes = &bytes[len..];
    }
    out
}

fn decode(bytes: &[u8], scheme: u32, len: usize) -> Option<Vec<u8>> {
    if len == 0 || len > MAX || bytes.len() > MAX + 1024 {
        return None;
    }
    if scheme == 0 {
        return (bytes.len() == len).then(|| bytes.to_vec());
    }
    if !matches!(scheme, 1 | 2) {
        return None;
    }
    let mut plain = Vec::with_capacity(len);
    let mut frame = lz4_flex::frame::FrameDecoder::new(bytes);
    frame
        .by_ref()
        .take(len as u64 + 1)
        .read_to_end(&mut plain)
        .ok()?;
    if plain.len() != len || !frame.into_inner().is_empty() {
        return None;
    }
    if scheme == 2 {
        let mut regrouped = vec![0; len];
        let mut input = plain.into_iter();
        for lane in 0..4 {
            for b in regrouped.iter_mut().skip(lane).step_by(4) {
                *b = input.next()?;
            }
        }
        return Some(regrouped);
    }
    Some(plain)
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
                        .chunks_exact(36)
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
                    .chunks_exact(36)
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
            assert!(decode(&bytes[..bytes.len() / 2], scheme, data.len()).is_none());
        }
        assert!(decode(&data, 3, data.len()).is_none());
        assert!(decode(&data, 0, MAX + 1).is_none());
    }
}
