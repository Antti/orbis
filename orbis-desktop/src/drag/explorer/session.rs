//! The worker owns the staging directory. A Shell stream leases a file handle
//! that the session can close even if Explorer retains the COM object.
use super::{Selection, Staging, data_object::OfferedFiles, sync_progress::SourceUi};
use crate::operations::{Failure, Outcome, Result};
use orbis_cli::ExtractError;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use virtual_file_transfer::{CancellationToken, SourceReader};
use windows::{
    Win32::{
        Foundation::{DRAGDROP_S_CANCEL, E_ABORT, E_FAIL, ERROR_CANCELLED},
        UI::Shell::{COPYENGINE_E_CANCELLED, COPYENGINE_E_USER_CANCELLED},
    },
    core::{Error, HRESULT},
};

type Handle = Mutex<Option<File>>;

struct Active {
    files: Arc<OfferedFiles>,
    streams: Option<CancellationToken>,
    readers: Vec<Weak<Handle>>,
}

#[derive(Clone)]
pub(super) enum Completion {
    Done,
    Cancelled,
    Failed(Error),
}

impl Completion {
    pub(super) fn from_shell(result: HRESULT, effects: u32) -> Self {
        if matches!(
            result,
            E_ABORT | DRAGDROP_S_CANCEL | COPYENGINE_E_USER_CANCELLED | COPYENGINE_E_CANCELLED
        ) || result == ERROR_CANCELLED.to_hresult()
            || (result.is_ok() && effects == 0)
        {
            Self::Cancelled
        } else if result.is_err() {
            Self::Failed(Error::from_hresult(result))
        } else {
            Self::Done
        }
    }

    pub(super) fn from_error(error: &(dyn std::error::Error + 'static)) -> Self {
        let failure = Failure::from_error(error);
        if failure.cancelled {
            Self::Cancelled
        } else {
            Self::Failed(Error::new(E_FAIL, failure.details))
        }
    }

    pub(super) fn outcome(self) -> Result<Outcome> {
        match self {
            Self::Done => Ok(Outcome::DragDismissed),
            Self::Cancelled => Err(ExtractError::Cancelled.into()),
            Self::Failed(error) => Err(error.into()),
        }
    }
}

enum State {
    Active(Active),
    Finished(Completion),
}

impl State {
    fn active(&self) -> windows::core::Result<&Active> {
        match self {
            Self::Active(active) => Ok(active),
            Self::Finished(Completion::Failed(error)) => Err(error.clone()),
            Self::Finished(_) => Err(E_ABORT.into()),
        }
    }

    fn active_mut(&mut self) -> io::Result<&mut Active> {
        match self {
            Self::Active(active) => Ok(active),
            Self::Finished(_) => Err(cancelled()),
        }
    }
}

#[cfg(test)]
type DialogObserver = fn(&windows::Win32::UI::Shell::IProgressDialog) -> windows::core::Result<()>;

pub(super) struct Session {
    state: Mutex<State>,
    pub(super) ui: SourceUi,
    total: AtomicU64,
    processed: AtomicU64,
    #[cfg(test)]
    pub(super) dialog_opened: std::sync::OnceLock<DialogObserver>,
}

impl Session {
    pub(super) fn new(selection: Selection) -> Self {
        Self {
            state: Mutex::new(State::Active(Active {
                files: Arc::new(OfferedFiles::new(selection)),
                streams: None,
                readers: Vec::new(),
            })),
            ui: SourceUi::current(),
            total: AtomicU64::new(0),
            processed: AtomicU64::new(0),
            #[cfg(test)]
            dialog_opened: Default::default(),
        }
    }

    pub(super) fn check_active(&self) -> windows::core::Result<()> {
        self.state.lock().unwrap().active().map(|_| ())
    }

    pub(super) fn is_finished(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Finished(_))
    }

    pub(super) fn files(&self) -> windows::core::Result<Arc<OfferedFiles>> {
        Ok(self.state.lock().unwrap().active()?.files.clone())
    }

    pub(super) fn finish(&self, completion: Completion) -> Completion {
        let mut state = self.state.lock().unwrap();
        if let State::Finished(first) = &*state {
            return first.clone();
        }
        if let State::Active(active) =
            std::mem::replace(&mut *state, State::Finished(completion.clone()))
        {
            if let Some(token) = active.streams {
                token.cancel();
            }
            for reader in active.readers.into_iter().filter_map(|r| r.upgrade()) {
                reader.lock().unwrap().take();
            }
            // Releasing the cached COM object can call back into the apartment.
            drop(state);
            drop(active.files);
        }
        completion
    }

    pub(super) fn set_total(&self, bytes: u64) {
        self.processed.store(0, Ordering::Relaxed);
        self.total.store(bytes, Ordering::Relaxed);
    }

    pub(super) fn advance(&self, bytes: u64) {
        self.processed.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(super) fn bytes(&self) -> (u64, u64) {
        (
            self.processed.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub(super) fn attach(&self, token: CancellationToken) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.active_mut()?.streams = Some(token);
        Ok(())
    }

    pub(super) fn open(&self, path: &Path, stage: Arc<Staging>) -> io::Result<SourceReader> {
        let mut state = self.state.lock().unwrap();
        let active = state.active_mut()?;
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
        self.state
            .lock()
            .unwrap()
            .active()
            .unwrap()
            .streams
            .is_some()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.finish(Completion::Cancelled);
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
