//! Linux worker adapter. Standard input must be a seekable snapshot file.
//! Arguments: object SHA, index SHA, then name, dtype, shape and SHA per tensor.
//! Stdout contains only concatenated, verified little-endian tensor bytes.
use iotadb::{sha256_file, tensorizer::Index};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid tensor selection")
}
fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(6..=258).contains(&args.len()) || (args.len() - 2) % 4 != 0 {
        return Err(invalid());
    }
    let path = Path::new("/proc/self/fd/0");
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || sha256_file(path)? != args[0] {
        return Err(invalid());
    }
    let size = usize::try_from(meta.len()).map_err(|_| invalid())?;
    let mut read = |offset: usize, out: &mut [u8]| {
        file.seek(SeekFrom::Start(offset as u64))?;
        file.read_exact(out)
    };
    let index = Index::open(size, &args[1], &mut read)?;
    let mut output = Vec::new();
    for spec in args[2..].chunks_exact(4) {
        let m = index.get(&spec[0]).ok_or_else(invalid)?;
        let shape = m
            .shape
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        if m.dtype != spec[1] || shape != spec[2] {
            return Err(invalid());
        }
        let pos = output.len();
        let end = pos
            .checked_add(m.end - m.start)
            .filter(|&n| n <= 256 * 1024 * 1024)
            .ok_or_else(invalid)?;
        output.try_reserve_exact(end - pos).map_err(|_| invalid())?;
        output.resize(end, 0);
        index.load(&spec[0], &spec[3], &mut output[pos..], &mut read)?;
    }
    io::stdout().lock().write_all(&output)
}
