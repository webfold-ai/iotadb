//! Keep the temporary file open through sync. The existing seal implementation
//! still controls all file, rename, chunk-directory and index barriers.
use iotadb::{
    durable_fs::{Defect, FsOps, RealFs},
    Lorelake, SealReport,
};
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Default)]
struct Writer {
    pending: Option<(PathBuf, File)>,
}
impl FsOps for Writer {
    fn create_dir_all(&mut self, p: &Path) -> io::Result<()> {
        RealFs.create_dir_all(p)
    }
    fn write_file(&mut self, p: &Path, b: &[u8]) -> io::Result<()> {
        if self.pending.is_some() {
            return Err(io::Error::other("previous file awaiting sync"));
        }
        let mut f = File::create_new(p)?;
        f.write_all(b)?;
        self.pending = Some((p.to_owned(), f));
        Ok(())
    }
    fn sync_file(&mut self, p: &Path) -> io::Result<()> {
        let (path, f) = self
            .pending
            .as_ref()
            .ok_or_else(|| io::Error::other("missing staged file"))?;
        if path != p {
            return Err(io::Error::other("unexpected sync path"));
        }
        f.sync_all()?;
        self.pending.take();
        Ok(())
    }
    fn rename(&mut self, a: &Path, b: &Path) -> io::Result<()> {
        if self.pending.is_some() {
            return Err(io::Error::other("staged file not synced"));
        }
        RealFs.rename(a, b)
    }
    fn sync_dir(&mut self, p: &Path) -> io::Result<()> {
        RealFs.sync_dir(p)
    }
    fn file_len(&self, p: &Path) -> Option<u64> {
        RealFs.file_len(p)
    }
}
pub fn publish(lake: &Lorelake, dir: &Path) -> io::Result<SealReport> {
    iotadb::seal_to_dir_with(&mut Writer::default(), lake, dir, Defect::None)
}
