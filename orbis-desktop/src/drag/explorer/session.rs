//! The worker owns the staging directory. A Shell stream leases a file handle
//! that the session can close even if Explorer retains the COM object.
use super::Staging;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{Arc, Mutex, Weak},
};
use virtual_file_transfer::{CancellationToken, SourceReader};

type Handle = Mutex<Option<File>>;

#[derive(Default)]
struct Active {
    streams: Option<CancellationToken>,
    readers: Vec<Weak<Handle>>,
}

pub(super) struct Session(Mutex<Option<Active>>);

impl Session {
    pub(super) fn new() -> Self {
        Self(Mutex::new(Some(Active::default())))
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.0.lock().unwrap().is_none()
    }

    pub(super) fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        if let Some(active) = state.take() {
            if let Some(token) = active.streams {
                token.cancel();
            }
            for reader in active.readers.into_iter().filter_map(|r| r.upgrade()) {
                reader.lock().unwrap().take();
            }
        }
    }

    pub(super) fn attach(&self, token: CancellationToken) -> io::Result<()> {
        let mut state = self.0.lock().unwrap();
        state.as_mut().ok_or_else(cancelled)?.streams = Some(token);
        Ok(())
    }

    pub(super) fn open(&self, path: &Path, stage: Arc<Staging>) -> io::Result<SourceReader> {
        let mut state = self.0.lock().unwrap();
        let active = state.as_mut().ok_or_else(cancelled)?;
        let file = Arc::new(Mutex::new(Some(File::open(path)?)));
        active.readers.retain(|r| r.strong_count() > 0);
        active.readers.push(Arc::downgrade(&file));
        Ok(SourceReader::seekable(StagedFile {
            file,
            _stage: stage,
        }))
    }

    #[cfg(test)]
    pub(super) fn has_stream_table(&self) -> bool {
        self.0.lock().unwrap().as_ref().unwrap().streams.is_some()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) fn cancelled() -> io::Error {
    io::Error::other("The drag was cancelled")
}

struct StagedFile {
    file: Arc<Handle>,
    // An ordinary copy remains active until its final reader is released.
    _stage: Arc<Staging>,
}

impl Read for StagedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(cancelled)?
            .read(buffer)
    }
}

impl Seek for StagedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(cancelled)?
            .seek(pos)
    }
}
