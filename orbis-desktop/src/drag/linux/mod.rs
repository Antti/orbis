//! Linux file managers request a text/uri-list. Publish a private, complete
//! subtree and keep its URI valid after the file manager finishes the gesture.
mod wayland;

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
    native: Option<Native>,
    offer: Option<Offer>,
}

struct Offer {
    request: Option<Sender<()>>,
    output: Receiver<CString>,
    accepted: Sender<()>,
}

#[derive(PartialEq, Eq)]
enum Status {
    Active,
    Requested,
    Cancelled,
    Finished,
}

enum Native {
    X11(NonNull<c_void>),
    Wayland(Box<wayland::Wayland>),
}

impl Native {
    fn begin(&mut self) -> bool {
        match self {
            Self::X11(source) => unsafe { orbis_x11_begin(source.as_ptr()) },
            Self::Wayland(source) => source.begin(),
        }
    }

    fn poll(&mut self) -> Status {
        match self {
            Self::X11(source) => match unsafe { orbis_x11_poll(source.as_ptr()) } {
                1 => Status::Active,
                2 => Status::Requested,
                3 => Status::Finished,
                _ => Status::Cancelled,
            },
            Self::Wayland(source) => source.poll(),
        }
    }

    fn supply(&mut self, uri: CString) {
        match self {
            Self::X11(source) => unsafe { orbis_x11_supply(source.as_ptr(), uri.as_ptr()) },
            Self::Wayland(source) => source.supply(uri),
        }
    }

    fn cancel(&mut self) {
        match self {
            Self::X11(source) => unsafe { orbis_x11_cancel(source.as_ptr()) },
            Self::Wayland(source) => source.cancel(),
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        if let Self::X11(source) = self {
            unsafe { orbis_x11_destroy(source.as_ptr()) };
        }
    }
}

unsafe extern "C" {
    fn orbis_attach_x11(display: *mut c_void, window: usize) -> *mut c_void;
    fn orbis_x11_begin(source: *mut c_void) -> bool;
    fn orbis_x11_poll(source: *mut c_void) -> c_int;
    fn orbis_x11_supply(source: *mut c_void, uri: *const c_char);
    fn orbis_x11_cancel(source: *mut c_void);
    fn orbis_x11_destroy(source: *mut c_void);
}

impl LinuxDrag {
    pub fn attach(frame: &eframe::Frame) -> Self {
        let native = match (
            frame.display_handle().map(|h| h.as_raw()),
            frame.window_handle().map(|h| h.as_raw()),
        ) {
            (Ok(RawDisplayHandle::Wayland(d)), Ok(RawWindowHandle::Wayland(w))) => unsafe {
                wayland::Wayland::attach(d.display.as_ptr(), w.surface.as_ptr())
                    .map(|w| Native::Wayland(Box::new(w)))
            },
            (Ok(RawDisplayHandle::Xlib(d)), Ok(RawWindowHandle::Xlib(w)))
                if let Some(display) = d.display =>
            {
                NonNull::new(unsafe { orbis_attach_x11(display.as_ptr(), w.window as usize) })
                    .map(Native::X11)
            }
            _ => None,
        };
        Self {
            native,
            offer: None,
        }
    }

    pub fn begin(&mut self, item: Item, start: impl FnOnce(Operation) -> Result<()>) -> Result<()> {
        let native = self
            .native
            .as_mut()
            .ok_or("No file drag source is available for this window.")?;
        let (offer, transfer) = Transfer::offer(item);
        start(Operation::DragOut(transfer))?;
        if !native.begin() {
            return Err(
                "Could not start a file drag. Hold the primary button and drag again.".into(),
            );
        }
        self.offer = Some(offer);
        Ok(())
    }

    pub fn poll(&mut self, cancel_pending: impl FnOnce()) -> bool {
        let Some(native) = &mut self.native else {
            return false;
        };
        // Dispatch even while idle to capture Wayland button serials.
        let status = native.poll();
        let Some(offer) = &mut self.offer else {
            return false;
        };
        match status {
            Status::Finished => {
                let _ = offer.accepted.send(());
                self.offer = None;
                return false;
            }
            Status::Cancelled => {
                if offer.request.is_none() {
                    cancel_pending();
                }
                self.offer = None;
                return false;
            }
            Status::Requested => {
                if let Some(request) = offer.request.take() {
                    let _ = request.send(());
                }
            }
            Status::Active => {}
        }
        match offer.output.try_recv() {
            Ok(uri) => native.supply(uri),
            Err(TryRecvError::Disconnected) => {
                native.cancel();
                self.offer = None;
                return false;
            }
            Err(TryRecvError::Empty) => {}
        }
        true
    }
}

#[derive(Debug)]
pub struct Transfer {
    item: Item,
    demand: Receiver<()>,
    ready: Sender<CString>,
    completion: Receiver<()>,
}

#[derive(Debug)]
struct Staged {
    uri: CString,
    directory: tempfile::TempDir,
    lease: fs::File,
}

impl Transfer {
    fn offer(item: Item) -> (Offer, Self) {
        let (request, demand) = mpsc::channel();
        let (ready, output) = mpsc::channel();
        let (accepted, completion) = mpsc::channel();
        (
            Offer {
                request: Some(request),
                output,
                accepted,
            },
            Self {
                item,
                demand,
                ready,
                completion,
            },
        )
    }

    pub fn run(self, progress: &impl ExtractProgress) -> Result<Outcome> {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .ok_or("Cannot locate the desktop cache directory.")?
            .join("orbis/drag");
        self.run_in(&cache, progress)
    }

    fn run_in(self, cache: &Path, progress: &impl ExtractProgress) -> Result<Outcome> {
        if wait_for(&self.demand, progress)? {
            let staged = Staged::extract(&self.item, cache, progress)?;
            if self.ready.send(staged.uri).is_ok() && wait_for(&self.completion, progress)? {
                // Receivers may open the file after acknowledging the drop or after Orbis exits.
                let _ = staged.lease.set_modified(std::time::SystemTime::now());
                let _ = staged.directory.keep();
            }
        }
        Ok(Outcome::DragDismissed)
    }
}

fn wait_for(signal: &Receiver<()>, progress: &impl ExtractProgress) -> Result<bool> {
    loop {
        match signal.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => return Ok(true),
            Err(RecvTimeoutError::Disconnected) => return Ok(false),
            Err(RecvTimeoutError::Timeout) if progress.is_cancelled() => {
                return Err(ExtractError::Cancelled.into());
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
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
        Ok(Self {
            lease,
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

    fn transfer_fixture(root: &Path, selection: &str) -> (Offer, Transfer) {
        let pkg = root.join("fixture.pkg");
        fs::write(&pkg, crate::drag::fixtures::pkg_with_empty_folder()).unwrap();
        let Outcome::Inspected(info) =
            operations::run(Operation::OpenPackage(pkg), &SilentProgress).unwrap()
        else {
            panic!("expected package")
        };
        let item = Item {
            package: info.source(None),
            path: selection.into(),
            scope: ExtractionScope::Filesystem,
        };
        Transfer::offer(item)
    }

    fn uri_path(uri: &CString) -> PathBuf {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let path = uri
            .to_str()
            .unwrap()
            .strip_suffix("\r\n")
            .unwrap()
            .strip_prefix("file://")
            .unwrap();
        PathBuf::from(OsString::from_vec(
            percent_encoding::percent_decode_str(path).collect(),
        ))
    }

    #[test]
    fn accepted_folder_uris_preserve_standalone_and_nested_empty_directories() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        for selection in ["sce_sys/empty", "sce_sys"] {
            let (mut offer, transfer) = transfer_fixture(root.path(), selection);
            std::thread::scope(|threads| {
                let worker = threads.spawn(|| transfer.run_in(&cache, &SilentProgress));
                offer.request.take().unwrap().send(()).unwrap();
                let uri = offer.output.recv().unwrap();
                let path = uri_path(&uri);
                offer.accepted.send(()).unwrap();
                worker.join().unwrap().unwrap();
                let empty = if selection == "sce_sys" {
                    assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
                    assert_eq!(fs::read(path.join("payload.txt")).unwrap(), b"game");
                    path.join("empty")
                } else {
                    path.to_owned()
                };
                assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
            });
        }
    }

    #[test]
    fn cancelling_before_or_after_preview_discards_staging() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        for preview in [false, true] {
            let (mut offer, transfer) = transfer_fixture(root.path(), "sce_sys");
            std::thread::scope(|threads| {
                let worker = threads.spawn(|| transfer.run_in(&cache, &SilentProgress));
                if preview {
                    offer.request.take().unwrap().send(()).unwrap();
                    offer.output.recv().unwrap();
                    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
                }
                drop(offer);
                worker.join().unwrap().unwrap();
                assert!(!cache.exists() || fs::read_dir(&cache).unwrap().count() == 0);
            });
        }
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
        assert!(staged.uri.to_str().unwrap().contains("space%20%23%20%25"));
        let path = uri_path(&staged.uri);
        assert_eq!(fs::read(path.join("payload.txt")).unwrap(), b"game");
        assert_eq!(fs::read(path.join("param.sfo")).unwrap(), b"NEW");
        drop(staged);
        assert!(!path.exists());
    }
}
