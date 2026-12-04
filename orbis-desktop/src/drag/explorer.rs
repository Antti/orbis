//! Explorer requests package contents by index from a virtual-file data object.
use super::Item;
use crate::operations::{Operation, Outcome, Result};
#[cfg(test)]
use orbis_cli::ExtractError;
use orbis_cli::{ExtractProgress, SelectedPackageFile};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use session::{Completion, Session};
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
mod sync_progress;
pub(crate) use selection::ExplorerIndex;
pub(super) use selection::Selection;
#[cfg(test)]
mod tests;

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
        let result = self.session.finish(self.serve(&progress));
        self.stage.close()?;
        result.outcome()
    }

    fn serve(&self, progress: &impl ExtractProgress) -> Completion {
        loop {
            if progress.is_cancelled() {
                return Completion::Cancelled;
            }
            match self.requests.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => {
                    if let Err(error) = self.item.extract(self.stage.path(), progress) {
                        let end = self.session.finish(Completion::from_error(error.as_ref()));
                        let _ = reply.send(false);
                        return end;
                    }
                    let _ = reply.send(true);
                    progress.phase("Copying to File Explorer");
                }
                // Also handles receivers that never negotiate async completion.
                Err(RecvTimeoutError::Disconnected) if progress.is_cancelled() => {
                    return Completion::Cancelled;
                }
                Err(RecvTimeoutError::Disconnected) => return Completion::Done,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

struct Staging {
    directory: PathBuf,
    source: Weak<SelectedPackageFile>,
    session: Weak<Session>,
    parent: PathBuf,
    request: Sender<Request>,
    prepared: OnceLock<bool>,
}

impl Staging {
    fn validate_source(&self, session: &Session) -> windows::core::Result<()> {
        use windows::{Win32::Foundation::E_ABORT, core::Error};
        let source = self.source.upgrade().ok_or_else(|| Error::from(E_ABORT))?;
        if let Err(error) = source.validate() {
            session.finish(Completion::from_error(&error));
            return session.check_active();
        }
        Ok(())
    }

    fn open(self: &Arc<Self>, name: &str, directory: bool) -> io::Result<SourceReader> {
        let session = self.session.upgrade().ok_or_else(session::cancelled)?;
        if session.is_finished() {
            return Err(session::cancelled());
        }
        if directory {
            self.validate_source(&session).map_err(io::Error::other)?;
            return Ok(SourceReader::seekable(io::Cursor::new([])));
        }
        let prepared = session.ui.while_blocked(|| {
            self.prepared.get_or_init(|| {
                let (reply, result) = mpsc::channel();
                self.request.send(reply).is_ok() && sync_progress::wait_for_stage(&result, &session)
            })
        });
        if !prepared {
            return Err(io::Error::other("Could not extract the dragged item"));
        }
        session.open(&self.directory.join(&self.parent).join(name), self.clone())
    }
}

// Keep extraction's normal progress reporting and cancellation checkpoints.
struct StagingProgress<'a, P> {
    inner: &'a P,
    session: &'a Session,
}

impl<P: ExtractProgress> ExtractProgress for StagingProgress<'_, P> {
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled() || self.session.is_finished()
    }
    fn phase(&self, name: &str) {
        self.inner.phase(name);
    }
    fn warning(&self, warning: &str) {
        self.inner.warning(warning);
    }
    fn bytes_total(&self, bytes: u64) {
        self.session.set_total(bytes);
        self.inner.bytes_total(bytes);
    }
    fn bytes_processed(&self, bytes: u64) {
        self.session.advance(bytes);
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

fn prepare_offer(item: Item, ui: sync_progress::SourceUi) -> Result<(IDataObject, Transfer)> {
    item.selection.validate()?;
    let directory = tempfile::Builder::new().prefix("orbis-drag-").tempdir()?;
    let session = Arc::new(Session::new(item.selection.clone(), ui));
    let (request, requests) = mpsc::channel();
    let staging = Arc::new(Staging {
        directory: directory.path().to_owned(),
        source: item.package.file_ref(),
        session: Arc::downgrade(&session),
        parent: Path::new(&item.path)
            .parent()
            .unwrap_or(Path::new(""))
            .to_owned(),
        request,
        prepared: OnceLock::new(),
    });
    let deferred = data_object::offer(staging)?;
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

pub fn begin(
    frame: &eframe::Frame,
    item: Item,
    start: impl FnOnce(Operation) -> Result<()>,
) -> Result<()> {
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
    let (offer, transfer) = prepare_offer(item, sync_progress::SourceUi::current())?;
    if !held() {
        return Err(
            "The mouse button was released before the drag started. Drag the item again.".into(),
        );
    }
    run_drag(offer, transfer, start, |offer| {
        let result = unsafe { SHDoDragDrop(Some(hwnd), offer, None, DROPEFFECT_COPY) };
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
        result.map(|_| ())
    })
}

// The worker must own the selection before the Shell can request anything.
// EndOperation owns completion only when the target has negotiated an async drop.
fn run_drag(
    offer: IDataObject,
    transfer: Transfer,
    start: impl FnOnce(Operation) -> Result<()>,
    native_drop: impl FnOnce(&IDataObject) -> windows::core::Result<()>,
) -> Result<()> {
    let capability = offer.cast::<IDataObjectAsyncCapability>()?;
    let session = transfer.session.clone();
    start(Operation::DragOut(transfer))?;
    let outcome = (|| -> windows::core::Result<()> {
        unsafe {
            capability.SetAsyncMode(true)?;
        }
        session.ui.while_blocked(|| native_drop(&offer))?;
        if !unsafe { capability.InOperation()? }.as_bool() {
            unsafe {
                capability.SetAsyncMode(false)?;
            }
            session.finish(Completion::Done);
        }
        Ok(())
    })();
    if let Err(error) = &outcome {
        session.finish(Completion::Failed(error.clone()));
    }
    Ok(outcome?)
}
