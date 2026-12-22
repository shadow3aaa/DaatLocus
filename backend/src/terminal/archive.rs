//! DL.Terminal captured byte prefix. One unshared host file for all logs;
//! adjacent writes to the same stream coalesce into one indexed extent.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub(super) struct Spool(Arc<Mutex<(File, u64)>>);

impl Spool {
    pub(super) fn new(dir: Option<&Path>) -> io::Result<Self> {
        let file = match dir {
            Some(dir) => tempfile::tempfile_in(dir)?,
            None => tempfile::tempfile()?,
        };
        Ok(Self(Arc::new(Mutex::new((file, 0)))))
    }
}

struct Extent {
    start: u64,
    file: u64,
    len: u64,
}

pub(super) struct Stream {
    spool: Spool,
    extents: Vec<Extent>,
    pub(super) len: u64,
    pub(super) missing: u64,
    pub(super) error: Option<String>,
}

impl Stream {
    pub(super) fn new(spool: Spool) -> Self {
        Self {
            spool,
            extents: Vec::new(),
            len: 0,
            missing: 0,
            error: None,
        }
    }

    pub(super) fn append(&mut self, bytes: &[u8]) {
        if self.error.is_some() {
            self.missing = self.missing.saturating_add(bytes.len() as u64);
            return;
        }
        let mut guard = self.spool.0.lock().unwrap_or_else(|e| e.into_inner());
        let (file, end) = &mut *guard;
        let offset = *end;
        let mut written = 0;
        let result = (|| -> io::Result<()> {
            file.seek(SeekFrom::Start(offset))?;
            while written < bytes.len() {
                match file.write(&bytes[written..]) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })();
        let n = written as u64;
        if n != 0 {
            if let Some(last) = self
                .extents
                .last_mut()
                .filter(|last| last.file + last.len == offset)
            {
                last.len += n;
            } else {
                self.extents.push(Extent {
                    start: self.len,
                    file: offset,
                    len: n,
                });
            }
            self.len += n;
            *end += n;
        }
        if let Err(e) = result {
            self.error = Some(format!("Terminal archive write failed: {e}"));
            self.missing = (bytes.len() - written) as u64;
        }
    }

    pub(super) fn read(&self, start: u64, end: u64) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; (end - start) as usize];
        if start == end {
            return Ok(bytes);
        }
        let first = self.extents.partition_point(|e| e.start + e.len <= start);
        let mut guard = self.spool.0.lock().unwrap_or_else(|e| e.into_inner());
        let file = &mut guard.0;
        for extent in &self.extents[first..] {
            if extent.start >= end {
                break;
            }
            let left = start.max(extent.start);
            let right = end.min(extent.start + extent.len);
            file.seek(SeekFrom::Start(extent.file + (left - extent.start)))?;
            file.read_exact(&mut bytes[(left - start) as usize..(right - start) as usize])?;
        }
        Ok(bytes)
    }
}
