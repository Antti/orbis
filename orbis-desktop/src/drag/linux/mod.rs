//! Linux file managers request a text/uri-list. Publish a private, complete
//! subtree and keep its URI valid after the file manager finishes the gesture.
use super::Item;
use crate::operations::{Operation, Outcome, Result};
use orbis_cli::{ExtractError, ExtractProgress};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::{
    ffi::{CString, c_char, c_int, c_void},
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    time::Duration,
};

pub struct LinuxDrag {
    native: Option<NonNull<c_void>>,
    offer: Option<Offer>,
}

struct Offer {
    request: Option<Sender<()>>,
    output: Receiver<Staged>,
    supplied: bool,
}

unsafe extern "C" {
    fn orbis_attach_wayland(display: *mut c_void, surface: *mut c_void) -> *mut c_void;
    fn orbis_attach_x11(display: *mut c_void, window: usize) -> *mut c_void;
    fn orbis_linux_begin(source: *mut c_void) -> bool;
    fn orbis_linux_poll(source: *mut c_void) -> c_int;
    fn orbis_linux_supply(source: *mut c_void, uri: *const c_char);
    fn orbis_linux_cancel(source: *mut c_void);
    fn orbis_linux_destroy(source: *mut c_void);
}

impl LinuxDrag {
    pub fn attach(frame: &eframe::Frame) -> Self {
        let native = match (
            frame.display_handle().map(|h| h.as_raw()),
            frame.window_handle().map(|h| h.as_raw()),
        ) {
            (Ok(RawDisplayHandle::Wayland(d)), Ok(RawWindowHandle::Wayland(w))) => unsafe {
                orbis_attach_wayland(d.display.as_ptr(), w.surface.as_ptr())
            },
            (Ok(RawDisplayHandle::Xlib(d)), Ok(RawWindowHandle::Xlib(w)))
                if let Some(display) = d.display =>
            unsafe { orbis_attach_x11(display.as_ptr(), w.window as usize) },
            _ => std::ptr::null_mut(),
        };
        Self {
            native: NonNull::new(native),
            offer: None,
        }
    }

    pub fn begin(&mut self, item: Item) -> Result<Operation> {
        let native = self
            .native
            .ok_or("No file drag source is available for this window.")?;
        if !unsafe { orbis_linux_begin(native.as_ptr()) } {
            return Err(
                "Could not start a file drag. Hold the primary button and drag again.".into(),
            );
        }
        let (request, demand) = mpsc::channel();
        let (ready, output) = mpsc::channel();
        self.offer = Some(Offer {
            request: Some(request),
            output,
            supplied: false,
        });
        Ok(Operation::DragOut(Transfer {
            item,
            demand,
            ready,
        }))
    }

    pub fn poll(&mut self, cancel_pending: impl FnOnce()) -> bool {
        let Some(native) = self.native else {
            return false;
        };
        let source = native.as_ptr();
        // Dispatch the native queue even while idle to capture Wayland button serials.
        let status = unsafe { orbis_linux_poll(source) };
        let Some(offer) = &mut self.offer else {
            return false;
        };
        if status == 0 {
            if offer.request.is_none()
                && !offer.supplied
                && matches!(offer.output.try_recv(), Err(TryRecvError::Empty))
            {
                cancel_pending();
            }
            self.offer = None;
            return false;
        }
        if status == 2
            && let Some(request) = offer.request.take()
        {
            let _ = request.send(());
        }
        if !offer.supplied {
            match offer.output.try_recv() {
                Ok(staged) => {
                    unsafe { orbis_linux_supply(source, staged.uri.as_ptr()) };
                    // A successful URI handoff can outlive the source process.
                    let _ = staged.directory.keep();
                    offer.supplied = true;
                }
                Err(TryRecvError::Disconnected) => {
                    unsafe { orbis_linux_cancel(source) };
                    self.offer = None;
                    return false;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        true
    }
}

impl Drop for LinuxDrag {
    fn drop(&mut self) {
        if let Some(native) = self.native {
            unsafe { orbis_linux_destroy(native.as_ptr()) };
        }
    }
}

#[derive(Debug)]
pub struct Transfer {
    item: Item,
    demand: Receiver<()>,
    ready: Sender<Staged>,
}

#[derive(Debug)]
struct Staged {
    uri: CString,
    directory: tempfile::TempDir,
}

impl Transfer {
    pub fn run(self, progress: &impl ExtractProgress) -> Result<Outcome> {
        loop {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            match self.demand.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => break,
                Err(RecvTimeoutError::Disconnected) => return Ok(Outcome::DragDismissed),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .ok_or("Cannot locate the desktop cache directory.")?
            .join("orbis/drag");
        let staged = Staged::extract(&self.item, &cache, progress)?;
        let _ = self.ready.send(staged);
        Ok(Outcome::DragDismissed)
    }
}

impl Staged {
    fn extract(item: &Item, cache: &Path, progress: &impl ExtractProgress) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(cache)?;
        reap_old_transfers(cache)?;
        let directory = tempfile::Builder::new()
            .prefix("transfer-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(cache)?;
        let lease = fs::File::create_new(directory.path().join("lease"))?;
        lease.lock()?;
        let data = directory.path().join("data");
        fs::create_dir(&data)?;
        item.extract(&data, progress)?;
        let path = data.join(&item.path);
        const PATH_ENCODING: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
            .remove(b'/')
            .remove(b'-')
            .remove(b'.')
            .remove(b'_')
            .remove(b'~');
        let escaped =
            percent_encoding::percent_encode(path.as_os_str().as_encoded_bytes(), PATH_ENCODING);
        lease.set_modified(std::time::SystemTime::now())?;
        Ok(Self {
            uri: CString::new(format!("file://{escaped}\r\n"))?,
            directory,
        })
    }
}

// A file manager can use the URI after Orbis exits. A later session can reclaim
// both completed handoffs and interrupted writes once no extractor holds the lease.
fn reap_old_transfers(cache: &Path) -> std::io::Result<()> {
    let lifetime = Duration::from_secs(7 * 24 * 60 * 60);
    for entry in fs::read_dir(cache)?.flatten() {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"transfer-")
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let Ok(lease) = fs::File::open(entry.path().join("lease")) else {
            continue;
        };
        if lease.try_lock().is_ok()
            && lease
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age > lifetime)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common, operations};
    use orbis_cli::{ExtractionScope, SilentProgress};

    #[test]
    fn reaps_abandoned_transfers_and_preserves_an_active_writer() {
        let cache = tempfile::tempdir().unwrap();
        let active = cache.path().join("transfer-active");
        let abandoned = cache.path().join("transfer-abandoned");
        for path in [&active, &abandoned] {
            fs::create_dir(path).unwrap();
            fs::File::create(path.join("lease"))
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        let writer = fs::File::open(active.join("lease")).unwrap();
        writer.lock().unwrap();
        reap_old_transfers(cache.path()).unwrap();
        assert!(active.is_dir());
        assert!(!abandoned.exists());
    }

    #[test]
    fn uri_points_to_the_finished_subtree_and_quotes_path_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("test.pkg");
        fs::write(&pkg, common::pkg_with_sce_sys_file("payload.txt", b"game")).unwrap();
        let Outcome::Inspected(info) =
            operations::run(Operation::OpenPackage(pkg), &SilentProgress).unwrap()
        else {
            panic!()
        };
        let item = Item {
            package: info.source(None),
            path: "sce_sys".into(),
            scope: ExtractionScope::All,
        };
        let cache = temp.path().join("space # %");
        let staged = Staged::extract(&item, &cache, &SilentProgress).unwrap();
        let uri = staged
            .uri
            .to_str()
            .unwrap()
            .strip_suffix("\r\n")
            .unwrap()
            .strip_prefix("file://")
            .unwrap();
        assert!(uri.contains("space%20%23%20%25"));
        let path = PathBuf::from(
            percent_encoding::percent_decode_str(uri)
                .decode_utf8()
                .unwrap()
                .into_owned(),
        );
        assert_eq!(fs::read(path.join("payload.txt")).unwrap(), b"game");
        assert_eq!(fs::read(path.join("param.sfo")).unwrap(), b"NEW");
        drop(staged);
        assert!(!path.exists());
    }
}
