//! Explorer requests package contents by index from a virtual-file data object.
use super::Item;
use crate::operations::{Operation, Outcome, Result};
use orbis_cli::{ExtractError, ExtractProgress};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};
use virtual_file_transfer::{CancellationToken, SourceReader};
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
pub(crate) use selection::InvalidDragNames;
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
    stage: Arc<tempfile::TempDir>,
    requests: Receiver<Request>,
    cancel: Arc<OnceLock<CancellationToken>>,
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
        loop {
            if progress.is_cancelled() {
                if let Some(token) = self.cancel.get() {
                    token.cancel();
                }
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
                Err(RecvTimeoutError::Disconnected) => return Ok(Outcome::DragDismissed),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

struct Staging {
    directory: Arc<tempfile::TempDir>,
    parent: PathBuf,
    request: Sender<Request>,
    prepared: OnceLock<bool>,
}

impl Staging {
    fn open(self: &Arc<Self>, entry: &Entry) -> io::Result<SourceReader> {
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
        let file = File::open(
            self.directory
                .path()
                .join(&self.parent)
                .join(entry.name.as_ref()),
        )?;
        Ok(SourceReader::seekable(StagedFile {
            file,
            _staging: self.clone(),
        }))
    }
}

// The receiver may keep the IStream after releasing its IDataObject. Drop the
// file handle before releasing the temporary directory and the worker.
struct StagedFile {
    file: File,
    _staging: Arc<Staging>,
}

impl Read for StagedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Seek for StagedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

fn prepare_offer(item: Item) -> Result<(IDataObject, Transfer)> {
    item.selection.validate()?;
    let directory = Arc::new(tempfile::Builder::new().prefix("orbis-drag-").tempdir()?);
    let (request, requests) = mpsc::channel();
    let staging = Arc::new(Staging {
        directory: directory.clone(),
        parent: Path::new(&item.path)
            .parent()
            .unwrap_or(Path::new(""))
            .to_owned(),
        request,
        prepared: OnceLock::new(),
    });
    let cancel = Arc::new(OnceLock::new());
    let offer = data_object::offer(item.selection.clone(), staging, cancel.clone())?;
    Ok((
        offer,
        Transfer {
            item,
            stage: directory,
            requests,
            cancel,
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
