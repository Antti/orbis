//! Explorer requests package contents by index from a virtual-file data object.
use super::Item;
use crate::operations::{Operation, Outcome, Result};
use orbis_cli::{ExtractError, ExtractProgress};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use session::Session;
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};
use virtual_file_transfer::SourceReader;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    Graphics::Gdi::ScreenToClient,
    System::{
        Com::IDataObject,
        Ole::{DROPEFFECT_COPY, OleInitialize, OleUninitialize},
    },
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON},
        Shell::{IDataObjectAsyncCapability, SHDoDragDrop},
        WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, PostMessageW, SM_SWAPBUTTON, WM_LBUTTONUP,
        },
    },
};
use windows::core::Interface;

mod data_object;
mod directories;
mod selection;
mod session;
mod shell_offer;
pub(crate) use selection::ExplorerIndex;
pub(super) use selection::Selection;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub(super) struct Entry {
    name: Arc<str>,
    bytes: Option<u64>,
}

type Request = Sender<bool>;

pub struct Transfer {
    item: Item,
    stage: tempfile::TempDir,
    requests: Receiver<Request>,
    session: Arc<Session>,
}

impl std::fmt::Debug for Transfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transfer")
            .field("item", &self.item)
            .finish_non_exhaustive()
    }
}

impl Transfer {
    pub fn run(self, progress: &impl ExtractProgress) -> Result<Outcome> {
        let progress = StagingProgress {
            inner: progress,
            session: &self.session,
        };
        let result = self.serve(&progress);
        self.session.cancel();
        self.stage.close()?;
        result
    }

    fn serve(&self, progress: &impl ExtractProgress) -> Result<Outcome> {
        loop {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            match self.requests.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => {
                    let result = self.item.extract(self.stage.path(), progress);
                    let _ = reply.send(result.is_ok());
                    result?;
                    progress.phase("Copying to File Explorer");
                }
                // Explorer releases the data object and its readers after copying.
                Err(RecvTimeoutError::Disconnected) if progress.is_cancelled() => {
                    return Err(ExtractError::Cancelled.into());
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(Outcome::DragDismissed),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

struct Staging {
    directory: PathBuf,
    session: Weak<Session>,
    parent: PathBuf,
    request: Sender<Request>,
    prepared: OnceLock<bool>,
}

impl Staging {
    fn open(self: &Arc<Self>, entry: &Entry) -> io::Result<SourceReader> {
        let session = self.session.upgrade().ok_or_else(session::cancelled)?;
        if session.is_cancelled() {
            return Err(session::cancelled());
        }
        if entry.bytes.is_none() {
            return Ok(SourceReader::seekable(io::Cursor::new([])));
        }
        let prepared = self.prepared.get_or_init(|| {
            let (reply, result) = mpsc::channel();
            self.request.send(reply).is_ok() && result.recv() == Ok(true)
        });
        if !prepared {
            return Err(io::Error::other("Could not extract the dragged item"));
        }
        session.open(
            &self.directory.join(&self.parent).join(entry.name.as_ref()),
            self.clone(),
        )
    }
}

// Keep extraction's normal progress reporting and cancellation checkpoints.
struct StagingProgress<'a, P> {
    inner: &'a P,
    session: &'a Session,
}

impl<P: ExtractProgress> ExtractProgress for StagingProgress<'_, P> {
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled() || self.session.is_cancelled()
    }
    fn phase(&self, name: &str) {
        self.inner.phase(name);
    }
    fn warning(&self, warning: &str) {
        self.inner.warning(warning);
    }
    fn bytes_total(&self, bytes: u64) {
        self.inner.bytes_total(bytes);
    }
    fn bytes_processed(&self, bytes: u64) {
        self.inner.bytes_processed(bytes);
    }
    fn entry_start(&self, path: &Path, current: usize, total: usize) {
        self.inner.entry_start(path, current, total);
    }
    fn entry_skipped(&self, path: &Path, reason: &str) {
        self.inner.entry_skipped(path, reason);
    }
    fn entries_completed(&self, extracted: usize, skipped: usize) {
        self.inner.entries_completed(extracted, skipped);
    }
    fn pfs_start(&self, total: usize) {
        self.inner.pfs_start(total);
    }
    fn pfs_directory(&self, path: &Path) {
        self.inner.pfs_directory(path);
    }
    fn pfs_file(&self, path: &Path, size: u64) {
        self.inner.pfs_file(path, size);
    }
    fn pfs_file_completed(&self, written: u64) {
        self.inner.pfs_file_completed(written);
    }
    fn pfs_completed(&self) {
        self.inner.pfs_completed();
    }
}

fn prepare_offer(item: Item) -> Result<(IDataObject, Transfer)> {
    item.selection.validate()?;
    let directory = tempfile::Builder::new().prefix("orbis-drag-").tempdir()?;
    let session = Arc::new(Session::new());
    let (request, requests) = mpsc::channel();
    let staging = Arc::new(Staging {
        directory: directory.path().to_owned(),
        session: Arc::downgrade(&session),
        parent: Path::new(&item.path)
            .parent()
            .unwrap_or(Path::new(""))
            .to_owned(),
        request,
        prepared: OnceLock::new(),
    });
    let deferred = data_object::offer(item.selection.clone(), staging)?;
    let offer = shell_offer::offer(deferred, Arc::downgrade(&session))?;
    Ok((
        offer,
        Transfer {
            item,
            stage: directory,
            requests,
            session,
        },
    ))
}

struct OleApartment;
impl OleApartment {
    fn enter() -> windows::core::Result<Self> {
        unsafe {
            OleInitialize(None)?;
        }
        Ok(Self)
    }
}
impl Drop for OleApartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() }
    }
}

pub fn begin(frame: &eframe::Frame, item: Item, start: impl FnOnce(Operation)) -> Result<()> {
    let RawWindowHandle::Win32(window) = frame.window_handle()?.as_raw() else {
        return Err("File Explorer dragging requires a Windows window.".into());
    };
    let hwnd = HWND(window.hwnd.get() as *mut _);
    let _ole = OleApartment::enter()?;
    let button = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } == 0 {
        VK_LBUTTON
    } else {
        VK_RBUTTON
    };
    let held = || unsafe { GetAsyncKeyState(button.0.into()) < 0 };
    let (offer, transfer) = prepare_offer(item)?;
    if !held() {
        return Err(
            "The mouse button was released before the drag started. Drag the item again.".into(),
        );
    }
    let capability = offer.cast::<IDataObjectAsyncCapability>()?;
    unsafe {
        capability.SetAsyncMode(true)?;
    }
    start(Operation::DragOut(transfer));
    let result = unsafe { SHDoDragDrop(Some(hwnd), &offer, None, DROPEFFECT_COPY) };
    if !unsafe { capability.InOperation()? }.as_bool() {
        unsafe {
            capability.SetAsyncMode(false)?;
        }
    }
    // OLE consumes the mouse-up in its modal loop. Let winit release its
    // capture as well, so the next click begins a fresh gesture.
    if !held() {
        let mut p = POINT::default();
        unsafe {
            if GetCursorPos(&mut p).is_ok() && ScreenToClient(hwnd, &mut p).as_bool() {
                let xy = u32::from(p.x as u16) | (u32::from(p.y as u16) << 16);
                let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), LPARAM(xy as isize));
            }
        }
    }
    result?;
    Ok(())
}
