//! Selective CoreWeave Tensorizer loading. Trust the external index and
//! per-tensor SHA-256 pins, never offsets or checksums supplied by the archive.
//! Supports flat floating tensors in plaintext files. Rejects meta tensors,
//! encrypted files and nested paths. No Python runtime or whole-file staging.
use crate::{sha256_bytes, Lorelake, TensorMeta};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read};
fn bad() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "unsupported or invalid Tensorizer record",
    )
}
fn number<const N: usize>(r: &mut &[u8]) -> io::Result<usize> {
    let mut a = [0; 8];
    r.read_exact(&mut a[..N])?;
    usize::try_from(u64::from_le_bytes(a)).map_err(|_| bad())
}
fn string<const N: usize>(r: &mut &[u8]) -> io::Result<String> {
    let n = number::<N>(r)?;
    let (s, rest) = r.split_at_checked(n).ok_or_else(bad)?;
    *r = rest;
    Ok(std::str::from_utf8(s).map_err(|_| bad())?.to_owned())
}
/// Validated absolute byte ranges. A selected range still needs its own digest.
pub struct Index(BTreeMap<String, TensorMeta>);
impl Index {
    /// Fetch exactly the 73-byte prefix and the declared metadata region.
    /// Pin covers their concatenation including any reserved padding.
    pub fn open(
        size: usize,
        pin: &str,
        mut fetch: impl FnMut(usize, &mut [u8]) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut buf = vec![0; 73];
        if size < 73 {
            return Err(bad());
        }
        fetch(0, &mut buf)?;
        if &buf[..5] != b"|TZR|" {
            return Err(bad());
        }
        let version = number::<4>(&mut &buf[5..])?;
        let flags = buf[9];
        if !matches!((version, flags), (1 | 2 | 4, 0) | (5, 0 | 2))
            || buf[10..41].iter().any(|&x| x != 0)
        {
            return Err(bad());
        }
        let count = number::<8>(&mut &buf[57..])?;
        let len = number::<8>(&mut &buf[65..])?;
        if count == 0 || count > 65536 || len > 16 * 1024 * 1024 || len > size - 73 {
            return Err(bad());
        }
        buf.resize(73 + len, 0);
        fetch(73, &mut buf[73..])?;
        if sha256_bytes(&buf) != pin {
            return Err(bad());
        }
        let mut r = &buf[73..];
        let mut map = BTreeMap::new();
        let mut floor = buf.len();
        for _ in 0..count {
            let long = flags == 2
                && match number::<4>(&mut r)? {
                    1 => false,
                    5 => true,
                    _ => return Err(bad()),
                };
            let name = string::<2>(&mut r)?;
            if name.is_empty() || name.chars().any(char::is_control) || number::<1>(&mut r)? > 2 {
                return Err(bad());
            }
            let (dtype, mut bytes) = match string::<1>(&mut r)?.as_str() {
                "<f4" => ("F32", 4usize),
                "<f2" => ("F16", 2),
                "<V2\0torch.bfloat16" if version >= 2 => ("BF16", 2),
                _ => return Err(bad()),
            };
            let rank = number::<1>(&mut r)?;
            if rank > 32 {
                return Err(bad());
            }
            let mut shape = Vec::with_capacity(rank);
            for _ in 0..rank {
                let d = if long {
                    number::<8>(&mut r)?
                } else {
                    number::<4>(&mut r)?
                };
                bytes = bytes.checked_mul(d).ok_or_else(bad)?;
                shape.push(d)
            }
            let header = number::<8>(&mut r)?;
            let start = number::<8>(&mut r)?;
            let n = number::<8>(&mut r)?;
            let end = start.checked_add(n).ok_or_else(bad)?;
            if header < floor || start <= header || n == 0 || bytes != n || end > size {
                return Err(bad());
            }
            floor = end;
            let meta = TensorMeta {
                name: name.clone(),
                dtype: dtype.into(),
                shape,
                start,
                end,
            };
            if map.insert(name, meta).is_some() {
                return Err(bad());
            }
        }
        Ok(Self(map))
    }
    /// Inspect the shape and absolute extent before allocating destination memory.
    pub fn get(&self, name: &str) -> Option<&TensorMeta> {
        self.0.get(name)
    }
    /// Read one tensor into caller memory. Erase partial or corrupted output on error.
    pub fn load(
        &self,
        name: &str,
        pin: &str,
        out: &mut [u8],
        mut fetch: impl FnMut(usize, &mut [u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let result = (|| {
            let m = self.get(name).ok_or_else(bad)?;
            if out.len() != m.end - m.start {
                return Err(bad());
            }
            for (i, window) in out.chunks_mut(1024 * 1024).enumerate() {
                fetch(m.start + i * 1024 * 1024, window)?;
            }
            if sha256_bytes(out) != pin {
                return Err(bad());
            }
            Ok(())
        })();
        if result.is_err() {
            out.fill(0)
        }
        result
    }
}
/// Adapt one resident or disk-backed Lorelake chunk to the same range API.
pub fn chunk<'a>(
    lake: &'a Lorelake,
    id: &'a str,
) -> impl FnMut(usize, &mut [u8]) -> io::Result<()> + 'a {
    let mut buf = Vec::new();
    move |off, out| {
        if !lake.read_chunk_range(id, off as u64, out.len(), &mut buf) || buf.len() != out.len() {
            return Err(bad());
        }
        out.copy_from_slice(&buf);
        Ok(())
    }
}
/// Read across an authorized, immutable Lorelake version. Resolve resident
/// lengths and disk metadata once. Only selected ranges pull chunk bytes.
/// The caller must authorize the version before opening it and pin both the
/// index and each tensor independently of this directory.
pub struct Revision<'a> {
    lake: &'a Lorelake,
    version: &'a crate::Version,
    ends: Vec<usize>,
    buf: Vec<u8>,
}
impl<'a> Revision<'a> {
    pub fn open(lake: &'a Lorelake, id: &str) -> io::Result<Self> {
        let version = lake.get_version(id).ok_or_else(bad)?;
        if version.chunk_hashes.len() > 1_048_576 || version.content_hash() != id {
            return Err(bad());
        }
        let mut ends = Vec::with_capacity(version.chunk_hashes.len());
        let mut offset = 0usize;
        for hash in &version.chunk_hashes {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad());
            }
            let len = if let Some(data) = lake.chunks.chunks.get(hash) {
                data.len()
            } else {
                let dir = lake.chunks.backed.get(hash).ok_or_else(bad)?;
                usize::try_from(std::fs::metadata(crate::chunk_path(dir, hash))?.len())
                    .map_err(|_| bad())?
            };
            if len == 0 {
                return Err(bad());
            }
            offset = offset.checked_add(len).ok_or_else(bad)?;
            ends.push(offset);
        }
        if offset != version.total_bytes {
            return Err(bad());
        }
        Ok(Self {
            lake,
            version,
            ends,
            buf: Vec::new(),
        })
    }
    pub fn index(&mut self, pin: &str) -> io::Result<Index> {
        Index::open(self.version.total_bytes, pin, |at, out| self.read(at, out))
    }
    pub fn load(&mut self, index: &Index, name: &str, pin: &str, out: &mut [u8]) -> io::Result<()> {
        index.load(name, pin, out, |at, buf| self.read(at, buf))
    }
    fn read(&mut self, mut at: usize, mut out: &mut [u8]) -> io::Result<()> {
        if at
            .checked_add(out.len())
            .is_none_or(|end| end > self.version.total_bytes)
        {
            return Err(bad());
        }
        let mut i = self.ends.partition_point(|&end| end <= at);
        while !out.is_empty() {
            let start = if i == 0 { 0 } else { self.ends[i - 1] };
            let n = out.len().min(self.ends[i] - at);
            if !self.lake.read_chunk_range(
                &self.version.chunk_hashes[i],
                (at - start) as u64,
                n,
                &mut self.buf,
            ) || self.buf.len() != n
            {
                return Err(bad());
            }
            out[..n].copy_from_slice(&self.buf);
            out = &mut out[n..];
            at += n;
            i += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_ranges() {
        let mut data = vec![0u8; 73];
        data[..5].copy_from_slice(b"|TZR|");
        data[5] = 1;
        data[57] = 1;
        data.extend_from_slice(b"\x01\0a\x02\x03<f4\x01\x01\0\0\0");
        let floor = data.len() + 24;
        data[65] = (floor - 73) as u8;
        for x in [floor, floor + 64, 4] {
            data.extend_from_slice(&(x as u64).to_le_bytes())
        }
        let pin = sha256_bytes(&data);
        data.resize(floor + 64, 0);
        data.extend_from_slice(&1f32.to_le_bytes());
        let mut lake = Lorelake::new(8, 16, 32);
        let id = lake.commit("model", &data);
        let mut revision = Revision::open(&lake, &id).unwrap();
        let index = revision.index(&pin).unwrap();
        let mut value = [0; 4];
        revision
            .load(&index, "a", &sha256_bytes(&1f32.to_le_bytes()), &mut value)
            .unwrap();
        assert_eq!(value, 1f32.to_le_bytes());
        let mut fetch = |off: usize, b: &mut [u8]| {
            b.copy_from_slice(&data[off..off + b.len()]);
            Ok(())
        };
        assert!(Index::open(data.len(), "bad", &mut fetch).is_err());
        assert!(Index::open(data.len() - 1, &pin, &mut fetch).is_err());
        let idx = Index::open(data.len(), &pin, &mut fetch).unwrap();
        let mut out = [0; 4];
        idx.load(
            "a",
            &sha256_bytes(&1f32.to_le_bytes()),
            &mut out,
            &mut fetch,
        )
        .unwrap();
        assert_eq!(out, 1f32.to_le_bytes());
        assert!(idx.load("a", "bad", &mut out, &mut fetch).is_err());
        assert_eq!(out, [0; 4]);
    }
}
