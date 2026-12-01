//! Outgoing file promises. The worker waits for a destination before reading the PKG.
#[cfg(test)]
mod fixtures;

use crate::operations::{self, Failure, Operation, Outcome, OutputFolder, PackageSource, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::Duration,
};

#[derive(Debug)]
pub struct Item {
    pub package: PackageSource,
    pub path: String,
    pub directory: bool,
    pub scope: ExtractionScope,
}

impl Item {
    fn write(&self, destination: &Path, progress: &impl ExtractProgress) -> Result<Outcome> {
        let parent = destination.parent().ok_or("Missing drop destination")?;
        let mut pkg = self.package.open()?;
        // Stage beside the drop so moving a completed folder does not copy its payload again.
        let stage = tempfile::Builder::new()
            .prefix(".orbis-drag-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let report = operations::extract_paths(
            &mut pkg,
            stage.path(),
            false,
            self.scope,
            std::slice::from_ref(&self.path),
            progress,
        )?;
        if !report.skipped.is_empty() {
            return Err(ExtractError::Incomplete {
                skipped: report.skipped.len(),
            }
            .into());
        }
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        let source = CString::new(stage.path().join(&self.path).as_os_str().as_bytes())?;
        let target = CString::new(destination.as_os_str().as_bytes())?;
        // Both strings live through the call. Foundation returns an owned diagnostic on failure.
        let error = unsafe { orbis_move_item(source.as_ptr(), target.as_ptr()) };
        if !error.is_null() {
            let message = unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned();
            unsafe { orbis_free_message(error) };
            return Err(message.into());
        }
        Ok(Outcome::Finished {
            title: "Selection extracted".into(),
            message: destination.display().to_string(),
            output: OutputFolder::Directory(parent.to_owned()),
            incomplete: false,
        })
    }
}

type Reply = Sender<std::result::Result<(), String>>;
type DropRequest = Option<(PathBuf, Reply)>;

#[derive(Debug)]
pub struct Transfer {
    item: Item,
    requests: Receiver<DropRequest>,
}

impl Transfer {
    pub fn run(self, progress: &impl ExtractProgress) -> Result<Outcome> {
        loop {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            match self.requests.recv_timeout(Duration::from_millis(100)) {
                Ok(Some((destination, reply))) => {
                    let result = self.item.write(&destination, progress);
                    let _ = reply.send(
                        result
                            .as_ref()
                            .map(|_| ())
                            .map_err(|e| Failure::from_error(e.as_ref()).details),
                    );
                    return result;
                }
                Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                    return Ok(Outcome::DragDismissed);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

pub fn begin(frame: &eframe::Frame, item: Item) -> Result<Operation> {
    let RawWindowHandle::AppKit(handle) = frame.window_handle()?.as_raw() else {
        return Err("Finder dragging requires an AppKit window".into());
    };
    let name = CString::new(item.path.rsplit('/').next().unwrap_or_default())?;
    let (sender, requests) = mpsc::channel::<DropRequest>();
    // The native delegate owns the sender even if the session cannot start.
    let started = unsafe {
        orbis_begin_file_drag(
            handle.ns_view.as_ptr(),
            name.as_ptr(),
            item.directory,
            Box::into_raw(Box::new(sender)).cast(),
        )
    };
    if !started {
        return Err("Drag the item with the primary mouse button held down.".into());
    }
    Ok(Operation::DragOut(Transfer { item, requests }))
}

unsafe extern "C" {
    fn orbis_begin_file_drag(
        view: *mut c_void,
        name: *const c_char,
        directory: bool,
        sender: *mut c_void,
    ) -> bool;
    fn orbis_move_item(source: *const c_char, destination: *const c_char) -> *mut c_char;
    fn orbis_free_message(message: *mut c_char);
}

// Only the native promise delegate calls these functions. Its strong reference is live for the
// entire callback, and dealloc drops its boxed sender exactly once.
#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_drag_write(
    sender: *const Sender<DropRequest>,
    path: *const c_char,
) -> *mut c_char {
    let destination = Path::new(std::ffi::OsStr::from_bytes(
        unsafe { CStr::from_ptr(path) }.to_bytes(),
    ))
    .to_owned();
    let (reply, result) = mpsc::channel();
    let message = if unsafe { &*sender }.send(Some((destination, reply))).is_ok() {
        match result.recv() {
            Ok(Ok(())) => return std::ptr::null_mut(),
            Ok(Err(message)) => message,
            Err(_) => "Extraction stopped before completing the drop.".into(),
        }
    } else {
        "The drag was cancelled.".into()
    };
    CString::new(message.replace('\0', " ")).unwrap().into_raw()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_drag_free_error(message: *mut c_char) {
    drop(unsafe { CString::from_raw(message) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_drag_cancel(sender: *const Sender<DropRequest>) {
    let _ = unsafe { &*sender }.send(None);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_drag_release(sender: *mut Sender<DropRequest>) {
    drop(unsafe { Box::from_raw(sender) });
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbis_cli::SilentProgress;
    use std::fs;

    fn package(root: &Path) -> PackageSource {
        let path = root.join("test.pkg");
        fs::write(&path, super::fixtures::pkg_with_empty_folder()).unwrap();
        let Outcome::Inspected(info) =
            operations::run(Operation::OpenPackage(path), &SilentProgress).unwrap()
        else {
            panic!("expected package information");
        };
        info.source(None)
    }

    #[test]
    fn fulfills_file_and_folder_promises_under_the_receivers_name() {
        let temp = tempfile::tempdir().unwrap();
        let package = package(temp.path());
        for (path, directory, scope, name) in [
            (
                "sce_sys/param.sfo",
                false,
                ExtractionScope::Metadata,
                "renamed.sfo",
            ),
            ("sce_sys", true, ExtractionScope::All, "folder 2"),
        ] {
            let item = Item {
                path: path.into(),
                directory,
                scope,
                package: package.clone(),
            };
            let target = temp.path().join(name);
            let (sender, requests) = mpsc::channel();
            let (reply, result) = mpsc::channel();
            sender.send(Some((target.clone(), reply))).unwrap();
            Transfer { item, requests }.run(&SilentProgress).unwrap();
            result.recv().unwrap().unwrap();
            if directory {
                assert_eq!(fs::read(target.join("payload.txt")).unwrap(), b"game");
                assert_eq!(fs::read(target.join("param.sfo")).unwrap(), b"NEW");
            } else {
                assert_eq!(fs::read(target).unwrap(), b"NEW");
            }
        }
        assert!(!temp.path().join("sce_sys").exists());
    }

    #[test]
    fn folder_promises_preserve_standalone_and_nested_empty_directories_in_private_staging() {
        struct ObserveStage<'a>(&'a Path, std::sync::atomic::AtomicBool);
        impl ExtractProgress for ObserveStage<'_> {
            fn is_cancelled(&self) -> bool {
                let Some(stage) = fs::read_dir(self.0).unwrap().flatten().find(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b".orbis-drag-")
                }) else {
                    return false;
                };
                assert_eq!(
                    stage.metadata().unwrap().permissions().mode() & 0o777,
                    0o700
                );
                self.1.store(true, std::sync::atomic::Ordering::Relaxed);
                false
            }
        }

        let root = tempfile::tempdir().unwrap();
        let package = package(root.path());
        for selection in ["sce_sys/empty", "sce_sys"] {
            let destination = root.path().join(selection.rsplit('/').next().unwrap());
            let progress = ObserveStage(root.path(), false.into());
            let item = Item {
                path: selection.into(),
                package: package.clone(),
                directory: true,
                scope: ExtractionScope::Filesystem,
            };
            let (sender, requests) = mpsc::channel();
            // Drive the same synchronous callback that AppKit invokes for a promise.
            let path = CString::new(destination.as_os_str().as_bytes()).unwrap();
            std::thread::scope(|threads| {
                let receiver = threads.spawn(move || {
                    let error = unsafe { orbis_drag_write(&sender, path.as_ptr()) };
                    assert!(error.is_null());
                });
                Transfer { item, requests }.run(&progress).unwrap();
                receiver.join().unwrap();
            });
            assert!(progress.1.load(std::sync::atomic::Ordering::Relaxed));
            let empty = if selection == "sce_sys" {
                assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
                assert_eq!(fs::read(destination.join("payload.txt")).unwrap(), b"game");
                destination.join("empty")
            } else {
                destination
            };
            assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
        }
    }

    #[test]
    fn failed_or_dismissed_promises_preserve_the_destination() {
        let temp = tempfile::tempdir().unwrap();
        let item = Item {
            path: "sce_sys".into(),
            directory: true,
            scope: ExtractionScope::All,
            package: package(temp.path()),
        };
        let target = temp.path().join("existing");
        fs::create_dir(&target).unwrap();
        assert!(item.write(&target, &SilentProgress).is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        // A dismissed drag never opens the selected PKG.
        fs::remove_file(item.package.path()).unwrap();
        let (sender, requests) = mpsc::channel();
        sender.send(None).unwrap();
        assert!(matches!(
            Transfer { item, requests }.run(&SilentProgress).unwrap(),
            Outcome::DragDismissed
        ));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
