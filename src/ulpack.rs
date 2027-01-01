//! CPU implementation of ULPack algorithms 1–2 (arXiv:2610.14184).
//! Local ULP1 framing. External reference and target hashes are mandatory.
//! Four byte-renormalized lanes, deterministic per-tensor tables.
use crate::sha256_bytes;
use std::{
    collections::BTreeMap,
    io::{self, Read},
};
type Result<T> = io::Result<T>;
fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid ULP1 frame")
}
fn check(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(bad())
    }
}
const L: u32 = 1 << 23;
const M: u32 = 4096;
const MAX: usize = 4 << 20;
fn put(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes())
}
fn get(r: &mut &[u8]) -> Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn byte(r: &mut &[u8]) -> Result<u8> {
    let (&b, t) = r.split_first().ok_or_else(bad)?;
    *r = t;
    Ok(b)
}
fn take<'a>(r: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = r.split_at_checked(n).ok_or_else(bad)?;
    *r = b;
    Ok(a)
}
type Row = Vec<(u8, u32, u32)>;
fn encode_stage(out: &mut Vec<u8>, events: &[(u32, u8)]) {
    let mut counts = BTreeMap::<u32, [u32; 33]>::new();
    for &(k, v) in events {
        counts.entry(k).or_insert([0; 33])[v as usize] += 1
    }
    put(out, counts.len() as u32);
    let mut rows = BTreeMap::new();
    for (k, c) in counts {
        let total = c.iter().sum::<u32>() as u64;
        let used = c.iter().filter(|&&x| x != 0).count() as u32;
        let mut row = Row::new();
        let mut sum = 0;
        let mut start = 0;
        put(out, k);
        out.push(used as u8);
        for (v, n) in c.into_iter().enumerate() {
            if n == 0 {
                continue;
            }
            sum += u64::from(n);
            let end = (sum * u64::from(M - used) / total) as u32 + 1 + row.len() as u32;
            row.push((v as u8, start, end - start));
            out.push(v as u8);
            out.extend_from_slice(&((end - start) as u16).to_le_bytes());
            start = end;
        }
        rows.insert(k, row);
    }
    let mut states = [L; 4];
    let mut stream = Vec::new();
    for (i, &(k, v)) in events.iter().enumerate().rev() {
        let &(_, start, f) = rows[&k].iter().find(|x| x.0 == v).unwrap();
        let s = &mut states[i % 4];
        while *s >= ((L / M) << 8) * f {
            stream.push(*s as u8);
            *s >>= 8
        }
        *s = (*s / f) * M + *s % f + start;
    }
    for s in states {
        put(out, s)
    }
    put(out, stream.len() as u32);
    out.extend(stream.into_iter().rev());
}
struct Stage<'a> {
    states: [u32; 4],
    rows: BTreeMap<u32, Row>,
    stream: &'a [u8],
    i: usize,
}
impl<'a> Stage<'a> {
    fn read(r: &mut &'a [u8], max: u8) -> Result<Self> {
        let n = get(r)?;
        check(n <= 16384)?;
        let mut rows = BTreeMap::new();
        for _ in 0..n {
            let k = get(r)?;
            let m = byte(r)?;
            check(m > 0 && m <= max + 1)?;
            let mut row = Row::new();
            let mut start = 0;
            for _ in 0..m {
                let v = byte(r)?;
                let f = byte(r)? as u32 + 256 * byte(r)? as u32;
                check(v <= max && f > 0 && row.last().is_none_or(|x| x.0 < v))?;
                row.push((v, start, f));
                start += f;
            }
            check(start == M && rows.insert(k, row).is_none())?;
        }
        let mut states = [0; 4];
        for x in &mut states {
            *x = get(r)?;
            check((L..L * 256).contains(x))?
        }
        let len = get(r)? as usize;
        Ok(Self {
            states,
            rows,
            stream: take(r, len)?,
            i: 0,
        })
    }
    fn next(&mut self, key: u32) -> Result<u32> {
        let x = &mut self.states[self.i % 4];
        self.i += 1;
        let a = *x % M;
        let &(v, start, f) = self
            .rows
            .get(&key)
            .ok_or_else(bad)?
            .iter()
            .find(|&&(_, s, f)| a < s + f)
            .ok_or_else(bad)?;
        *x = (*x / M) * f + (a - start);
        while *x < L {
            *x = (*x << 8) | u32::from(byte(&mut self.stream)?);
        }
        Ok(v as u32)
    }
    fn done(&self) -> bool {
        self.stream.is_empty() && self.states == [L; 4]
    }
}
#[derive(Clone, Copy)]
struct Format {
    bytes: usize,
    shift: u32,
    mask: u32,
    sign: u32,
}
impl Format {
    fn new(dtype: &str) -> Result<Self> {
        let (bytes, shift) = match dtype {
            "BF16" => (2, 7),
            "F16" => (2, 10),
            "F32" => (4, 23),
            _ => return Err(bad()),
        };
        let sign = 1 << (8 * bytes - 1);
        Ok(Self {
            bytes,
            shift,
            sign,
            mask: sign | (sign - 1),
        })
    }
    fn word(self, b: &[u8]) -> u32 {
        let mut a = [0; 4];
        a[..self.bytes].copy_from_slice(b);
        u32::from_le_bytes(a)
    }
    fn exp(self, x: u32) -> usize {
        ((x & (self.sign - 1)) >> self.shift) as usize
    }
    fn key(self, x: u32) -> u32 {
        if x & self.sign != 0 {
            self.mask ^ x
        } else {
            x ^ self.sign
        }
    }
    fn inv(self, x: u32) -> u32 {
        if x & self.sign == 0 {
            self.mask ^ x
        } else {
            x ^ self.sign
        }
    }
}
/// Encode one little-endian dense tensor. Limit each call to 4 MiB of source.
pub fn encode(dtype: &str, base: &[u8], target: &[u8]) -> Result<Vec<u8>> {
    let f = Format::new(dtype)?;
    check(base.len() == target.len() && base.len() <= MAX && base.len() % f.bytes == 0)?;
    let mut out = b"ULP1".to_vec();
    out.push(f.shift as u8);
    put(&mut out, base.len() as u32);
    let mut shifts = [32u8; 256];
    let mut residuals = Vec::new();
    for (a, b) in base.chunks_exact(f.bytes).zip(target.chunks_exact(f.bytes)) {
        let r = f.word(a);
        let e = f.exp(r);
        let d = f.key(f.word(b)).wrapping_sub(f.key(r)) & f.mask;
        let z = ((d << 1) ^ 0u32.wrapping_sub(u32::from(d & f.sign != 0))) & f.mask;
        // Shift signed displacements before folding, preserving the sign for negative deltas.
        shifts[e] = shifts[e].min(d.trailing_zeros() as u8);
        residuals.push((e, z));
    }
    for x in &mut shifts {
        if *x == 32 {
            *x = 0
        }
    }
    out.extend(shifts);
    let mut stages = [vec![], vec![], vec![]];
    let mut tail = Vec::new();
    let (mut acc, mut bits, mut total) = (0u64, 0u32, 0u32);
    for (e, z) in residuals {
        let s = shifts[e];
        let z = if s == 0 { z } else { (z >> s) | (z & 1) };
        let n = 32 - z.leading_zeros();
        let k = e as u32 * 33 + n;
        stages[0].push((e as u32, n as u8));
        if n >= 2 {
            let a = z >> (n - 2) & 1;
            stages[1].push((k, a as u8));
            if n >= 3 {
                stages[2].push((2 * k + a, ((z >> (n - 3)) & 1) as u8));
            }
        }
        let low = n.saturating_sub(3);
        acc |= u64::from(z & ((1 << low) - 1)) << bits;
        bits += low;
        total += low;
        while bits >= 8 {
            tail.push(acc as u8);
            acc >>= 8;
            bits -= 8
        }
    }
    if bits != 0 {
        tail.push(acc as u8)
    }
    for stage in stages {
        encode_stage(&mut out, &stage)
    }
    put(&mut out, total);
    out.extend(tail);
    Ok(out)
}
/// Decode only against independently pinned reference and result bytes.
pub fn decode(
    dtype: &str,
    base: &[u8],
    base_pin: &str,
    mut r: &[u8],
    target_pin: &str,
) -> Result<Vec<u8>> {
    let f = Format::new(dtype)?;
    let w = (8 * f.bytes) as u8;
    check(base.len() <= MAX && base.len() % f.bytes == 0 && sha256_bytes(base) == base_pin)?;
    check(
        take(&mut r, 4)? == b"ULP1"
            && byte(&mut r)? == f.shift as u8
            && get(&mut r)? as usize == base.len(),
    )?;
    let shifts = take(&mut r, 256)?;
    check(shifts.iter().all(|&s| s < w))?;
    let mut lens = Stage::read(&mut r, w)?;
    let mut first = Stage::read(&mut r, 1)?;
    let mut second = Stage::read(&mut r, 1)?;
    let mut remaining = get(&mut r)?;
    let (mut acc, mut bits) = (0u64, 0u32);
    let mut out = Vec::with_capacity(base.len());
    for a in base.chunks_exact(f.bytes) {
        let x = f.word(a);
        let e = f.exp(x);
        let n = lens.next(e as u32)?;
        let k = e as u32 * 33 + n;
        let mut z = if n > 0 { 1u32 << (n - 1) } else { 0 };
        if n >= 2 {
            let a = first.next(k)?;
            z |= a << (n - 2);
            if n >= 3 {
                z |= second.next(2 * k + a)? << (n - 3)
            }
        }
        let low = n.saturating_sub(3);
        remaining = remaining.checked_sub(low).ok_or_else(bad)?;
        while bits < low {
            acc |= u64::from(byte(&mut r)?) << bits;
            bits += 8
        }
        z |= acc as u32 & ((1 << low) - 1);
        acc >>= low;
        bits -= low;
        check(n + u32::from(shifts[e]) <= u32::from(w))?;
        let d = ((z >> 1) ^ 0u32.wrapping_sub(z & 1)) << shifts[e];
        let y = f.inv(f.key(x).wrapping_add(d) & f.mask);
        out.extend_from_slice(&y.to_le_bytes()[..f.bytes]);
    }
    check(
        lens.done()
            && first.done()
            && second.done()
            && r.is_empty()
            && acc == 0
            && remaining == 0
            && sha256_bytes(&out) == target_pin,
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exhaustive_words_and_damage() {
        for kind in ["BF16", "F16", "F32"] {
            let base: Vec<u8> = (0..=u16::MAX).flat_map(u16::to_le_bytes).collect();
            for target in [
                base.clone(),
                base.iter().map(|x| !x).collect(),
                base.iter().rev().copied().collect(),
                vec![0; base.len()],
            ] {
                let b = sha256_bytes(&base);
                let t = sha256_bytes(&target);
                let bytes = encode(kind, &base, &target).unwrap();
                assert_eq!(decode(kind, &base, &b, &bytes, &t).unwrap(), target);
                for i in [0, 1, 100, bytes.len() - 1] {
                    assert!(decode(kind, &base, &b, &bytes[..i], &t).is_err());
                }
                assert!(decode(kind, &base, &b, &bytes, "wrong").is_err());
                assert!(decode(kind, &base, "wrong", &bytes, &t).is_err());
            }
        }
    }
}
