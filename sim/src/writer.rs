//! The simulated writer: a real file, with the power failures injected on purpose.
//!
//! `iotadb-log`'s production writer writes straight to the file and `fsync`s on demand; its test
//! writer (`FaultyWriter`) keeps everything in memory. Neither can answer the question this
//! simulation asks: **after a crash, which acknowledged records are still there?** — because the
//! answer depends on what reached the *disk*, not on what the process held in memory.
//!
//! [`SimWriter`] is therefore a real file with a pending buffer:
//!
//! * `write` buffers the bytes (they are in the process, not yet on the disk);
//! * `sync` writes the pending bytes to the file and `fsync`s them (now they are on the disk);
//! * a **crash** drops the pending buffer, so the file keeps exactly the last synced prefix —
//!   the model of a power loss;
//! * a **torn write** writes only part of the pending buffer and then dies, so the file ends
//!   mid-frame and the recovery scan has to find the longest valid prefix;
//! * **ENOSPC** refuses the write with `io::ErrorKind::StorageFull`, the way a full disk does.
//!
//! The file is real, so the "restart" in the simulation is a genuine re-open of a genuine file.
//!
//! The fault is armed through a shared [`Control`] handle, because the log owns the writer and
//! the runner needs to reach it.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iotadb_log::writer::{Writer, WriterError};

/// The fault armed on the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Armed {
    /// No fault armed.
    #[default]
    None,
    /// The next write is refused with `ENOSPC`.
    Enospc,
    /// The next sync drops the pending bytes and reports a crash.
    Crash,
    /// The next sync writes only `keep` bytes of the pending buffer and then dies.
    TornWrite {
        /// How many bytes of the pending buffer reach the file.
        keep: usize,
    },
}

/// The shared control block: what the runner arms, what the writer obeys.
#[derive(Debug, Default)]
pub struct Control {
    /// The fault to apply to the next write or sync.
    pub armed: Armed,
    /// When set, the next operation finds the process dead.
    pub dead: bool,
    /// How many times a sync reached the disk.
    pub syncs: u64,
    /// How many bytes are on the disk.
    pub file_bytes: u64,
}

/// A handle to the writer's control block.
#[derive(Clone, Debug)]
pub struct ControlHandle(Arc<Mutex<Control>>);

impl ControlHandle {
    /// Arm a fault.
    pub fn arm(&self, fault: Armed) {
        let mut c = self.0.lock().expect("control lock");
        c.armed = fault;
    }

    /// Disarm every fault.
    pub fn disarm(&self) {
        let mut c = self.0.lock().expect("control lock");
        c.armed = Armed::None;
    }

    /// Kill the writer: the next operation finds the process dead.
    pub fn kill(&self) {
        let mut c = self.0.lock().expect("control lock");
        c.dead = true;
    }

    /// How many syncs reached the disk.
    pub fn syncs(&self) -> u64 {
        self.0.lock().expect("control lock").syncs
    }

    /// How many bytes are on the disk.
    pub fn file_bytes(&self) -> u64 {
        self.0.lock().expect("control lock").file_bytes
    }

    /// Is the writer dead (the process crashed)?
    pub fn is_dead(&self) -> bool {
        self.0.lock().expect("control lock").dead
    }
}

/// A writer over a real file that can be told to fail.
#[derive(Debug)]
pub struct SimWriter {
    path: PathBuf,
    file: Option<File>,
    pending: Vec<u8>,
    control: ControlHandle,
}

impl SimWriter {
    /// Open (or create) the file at `path` for append.
    pub fn open(path: impl AsRef<Path>) -> io::Result<SimWriter> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        let file_bytes = file.metadata()?.len();
        let control = ControlHandle(Arc::new(Mutex::new(Control {
            armed: Armed::None,
            dead: false,
            syncs: 0,
            file_bytes,
        })));
        Ok(SimWriter {
            path,
            file: Some(file),
            pending: Vec::new(),
            control,
        })
    }

    /// The path this writer owns.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A handle to the control block, so the runner can arm faults.
    pub fn control(&self) -> ControlHandle {
        self.control.clone()
    }

    /// Arm a fault.
    pub fn arm(&mut self, fault: Armed) {
        self.control.arm(fault);
    }

    /// Is the writer in the crashed state?
    pub fn is_crashed(&self) -> bool {
        self.control.0.lock().expect("control lock").dead
    }

    /// Simulate a power loss: the pending bytes never reach the disk.
    pub fn simulate_crash(&mut self) {
        self.pending.clear();
        let mut c = self.control.0.lock().expect("control lock");
        c.dead = true;
        c.armed = Armed::None;
        self.file = None;
    }

    /// The number of bytes currently buffered but not yet on the disk.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn write_all_to_file(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("the writer is crashed"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let mut c = self.control.0.lock().expect("control lock");
        c.file_bytes += bytes.len() as u64;
        Ok(())
    }
}

impl Writer for SimWriter {
    fn write(&mut self, bytes: &[u8]) -> Result<(), WriterError> {
        if self.control.0.lock().expect("control lock").dead {
            return Err(WriterError::SimulatedCrash);
        }
        let armed = self.control.0.lock().expect("control lock").armed;
        if armed == Armed::Enospc {
            // The disk is full: the bytes are refused, and they stay refused until the fault is
            // disarmed, because a full disk does not become empty by trying again.
            return Err(WriterError::Io(io::Error::new(
                io::ErrorKind::StorageFull,
                "No space left on device",
            )));
        }
        self.pending.extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self) -> Result<(), WriterError> {
        if self.control.0.lock().expect("control lock").dead {
            return Err(WriterError::SimulatedCrash);
        }
        let armed = self.control.0.lock().expect("control lock").armed;
        match armed {
            Armed::Crash => {
                self.pending.clear();
                let mut c = self.control.0.lock().expect("control lock");
                c.dead = true;
                c.armed = Armed::None;
                self.file = None;
                return Err(WriterError::SimulatedCrash);
            }
            Armed::TornWrite { keep } => {
                let keep = keep.min(self.pending.len());
                let head: Vec<u8> = self.pending[..keep].to_vec();
                // The flush is cut short: the first `keep` bytes land, the rest never do.
                if let Err(e) = self.write_all_to_file(&head) {
                    return Err(WriterError::Io(e));
                }
                self.pending.clear();
                let mut c = self.control.0.lock().expect("control lock");
                c.dead = true;
                c.armed = Armed::None;
                self.file = None;
                return Err(WriterError::SimulatedCrash);
            }
            _ => {}
        }
        let pending = std::mem::take(&mut self.pending);
        if let Err(e) = self.write_all_to_file(&pending) {
            // The bytes are lost; put them back so a retry can try again.
            self.pending = pending;
            return Err(WriterError::Io(e));
        }
        let mut c = self.control.0.lock().expect("control lock");
        c.syncs += 1;
        Ok(())
    }

    fn current_len(&self) -> u64 {
        // Only what is ON THE DISK counts. Bytes still in the pending buffer are in the process,
        // and a power loss takes them with it. The length is read from the file itself (not from
        // a cached counter), so a second writer handle on the same file sees the first one's
        // bytes as soon as they are synced — the cross-process property the journal promises.
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }

    fn read_into(&self, start: u64, out: &mut [u8]) -> Result<usize, WriterError> {
        let mut file = File::open(&self.path).map_err(WriterError::Io)?;
        file.seek(SeekFrom::Start(start)).map_err(WriterError::Io)?;
        let mut got = 0;
        while got < out.len() {
            match file.read(&mut out[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(WriterError::Io(e)),
            }
        }
        Ok(got)
    }

    fn truncate(&mut self, len: u64) -> Result<(), WriterError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.path)
            .map_err(WriterError::Io)?;
        file.set_len(len).map_err(WriterError::Io)?;
        file.sync_all().map_err(WriterError::Io)?;
        let mut c = self.control.0.lock().expect("control lock");
        c.file_bytes = len;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_reach_the_file_only_on_sync() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("w.log");
        let mut w = SimWriter::open(&path).expect("open");
        w.write(b"hello").expect("write");
        assert_eq!(w.current_len(), 0, "not synced: nothing on the disk");
        w.sync().expect("sync");
        assert_eq!(w.current_len(), 5);
        assert_eq!(std::fs::read(&path).expect("read"), b"hello");
    }

    #[test]
    fn a_crash_drops_the_pending_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("w.log");
        let mut w = SimWriter::open(&path).expect("open");
        w.write(b"durable").expect("write");
        w.sync().expect("sync");
        w.write(b"lost").expect("write");
        w.simulate_crash();
        assert_eq!(w.current_len(), 7);
        assert_eq!(std::fs::read(&path).expect("read"), b"durable");
    }

    #[test]
    fn enospc_refuses_the_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("w.log");
        let mut w = SimWriter::open(&path).expect("open");
        w.arm(Armed::Enospc);
        let err = w.write(b"x").expect_err("enospc");
        match err {
            WriterError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::StorageFull),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn a_torn_write_leaves_a_partial_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("w.log");
        let mut w = SimWriter::open(&path).expect("open");
        w.write(b"0123456789").expect("write");
        w.arm(Armed::TornWrite { keep: 4 });
        assert!(w.sync().is_err());
        assert_eq!(std::fs::read(&path).expect("read"), b"0123");
    }

    #[test]
    fn the_control_handle_reaches_the_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("w.log");
        let mut w = SimWriter::open(&path).expect("open");
        let control = w.control();
        control.arm(Armed::Enospc);
        assert!(w.write(b"x").is_err());
        control.disarm();
        assert!(w.write(b"x").is_ok());
    }
}
