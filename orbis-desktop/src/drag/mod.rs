//! Outgoing file promises. The worker waits for a destination before reading the PKG.
mod appkit;
#[cfg(test)]
mod fixtures;

use crate::operations::{self, Failure, Operation, Outcome, OutputFolder, PackageSource, Result};
use objc2_foundation::{NSFileManager, NSURL};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use std::{
    os::unix::fs::PermissionsExt,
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
        let source =
            NSURL::from_file_path(stage.path().join(&self.path)).ok_or("Invalid staging path")?;
        let target = NSURL::from_file_path(destination).ok_or("Invalid drop destination")?;
        NSFileManager::defaultManager()
            .moveItemAtURL_toURL_error(&source, &target)
            .map_err(|error| error.localizedDescription().to_string())?;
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
    let (sender, requests) = mpsc::channel();
    let name = item.path.rsplit('/').next().unwrap_or_default();
    appkit::begin(frame, name, item.directory, sender)?;
    Ok(Operation::DragOut(Transfer { item, requests }))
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

    // Drive the registered AppKit method while the normal extraction worker runs.
    fn deliver(
        item: Item,
        destination: &Path,
        progress: &impl ExtractProgress,
    ) -> std::result::Result<(), String> {
        let name = item.path.rsplit('/').next().unwrap().to_owned();
        let directory = item.directory;
        let (sender, requests) = mpsc::channel();
        std::thread::scope(|threads| {
            let worker = threads.spawn(|| Transfer { item, requests }.run(progress));
            let completion = appkit::write_test_promise(&name, directory, sender, destination);
            let outcome = worker.join().unwrap();
            assert_eq!(outcome.is_ok(), completion.is_ok());
            completion
        })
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
            deliver(item, &target, &SilentProgress).unwrap();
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
            deliver(item, &destination, &progress).unwrap();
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
        let package = package(temp.path());
        let item = || Item {
            path: "sce_sys".into(),
            directory: true,
            scope: ExtractionScope::All,
            package: package.clone(),
        };
        let target = temp.path().join("existing");
        fs::create_dir(&target).unwrap();
        assert!(
            !deliver(item(), &target, &SilentProgress)
                .unwrap_err()
                .is_empty()
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        // A dismissed drag never opens the selected PKG.
        fs::remove_file(package.path()).unwrap();
        let (sender, requests) = mpsc::channel();
        sender.send(None).unwrap();
        assert!(matches!(
            Transfer {
                item: item(),
                requests
            }
            .run(&SilentProgress)
            .unwrap(),
            Outcome::DragDismissed
        ));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
