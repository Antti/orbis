mod appkit;

use super::Item;
use crate::operations::{Failure, Operation, Outcome, OutputFolder, Result};
use objc2::rc::Retained;
use objc2_foundation::{NSFileManager, NSSearchPathDirectory, NSSearchPathDomainMask, NSURL};
use orbis_cli::{ExtractError, ExtractProgress};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::Duration,
};

// Foundation allocates a fresh directory in the user's domain on the destination volume.
// Keeping partial files here avoids inheriting a shared drop folder's access control list.
struct StagingDirectory(Retained<NSURL>);

impl StagingDirectory {
    fn for_drop_folder(parent: &Path) -> Result<Self> {
        let folder = NSURL::from_directory_path(parent).ok_or("Invalid drop folder")?;
        NSFileManager::defaultManager()
            .URLForDirectory_inDomain_appropriateForURL_create_error(
                NSSearchPathDirectory::ItemReplacementDirectory,
                NSSearchPathDomainMask::UserDomainMask,
                Some(&folder),
                true,
            )
            .map(Self)
            .map_err(|error| error.localizedDescription().to_string().into())
    }

    fn path(&self) -> Result<PathBuf> {
        self.0
            .to_file_path()
            .ok_or_else(|| "Invalid staging path".into())
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = NSFileManager::defaultManager().removeItemAtURL_error(&self.0);
    }
}

impl Item {
    fn write(&self, destination: &Path, progress: &impl ExtractProgress) -> Result<Outcome> {
        let parent = destination.parent().ok_or("Missing drop destination")?;
        let target = NSURL::from_file_path(destination).ok_or("Invalid drop destination")?;
        let stage = StagingDirectory::for_drop_folder(parent)?;
        let root = stage.path()?;
        self.extract(&root, progress)?;
        let source = NSURL::from_file_path(root.join(&self.selection.root().path))
            .ok_or("Invalid staging path")?;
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

pub fn begin(
    frame: &eframe::Frame,
    item: Item,
    start: impl FnOnce(Operation) -> Result<()>,
) -> Result<()> {
    let (sender, requests) = mpsc::channel();
    let row = item.selection.root();
    let name = row.path.rsplit('/').next().unwrap_or_default().to_owned();
    let directory = row.bytes.is_none();
    start(Operation::DragOut(Transfer { item, requests }))?;
    appkit::begin(frame, &name, directory, sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drag::fixtures::{listing, select};
    use orbis_cli::{ExtractionScope, SilentProgress};
    use std::fs;

    // Drive the registered AppKit method while the normal extraction worker runs.
    fn deliver(
        item: Item,
        destination: &Path,
        progress: &impl ExtractProgress,
    ) -> std::result::Result<(), String> {
        let row = item.selection.root();
        let name = row.path.rsplit('/').next().unwrap().to_owned();
        let directory = row.bytes.is_none();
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
        let contents = listing(temp.path());
        for (path, directory, scope, name) in [
            (
                "sce_sys/param.sfo",
                false,
                ExtractionScope::Metadata,
                "renamed.sfo",
            ),
            ("sce_sys", true, ExtractionScope::All, "folder 2"),
        ] {
            let item = select(&contents, path, scope);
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
    fn replacement_directory_avoids_inherited_drop_permissions_and_cleans_up() {
        use std::{os::unix::fs::MetadataExt, process::Command};

        fn has_shared_acl(path: &Path) -> bool {
            let listing = Command::new("/bin/ls")
                .arg("-lde")
                .arg(path)
                .output()
                .unwrap();
            assert!(listing.status.success());
            String::from_utf8(listing.stdout)
                .unwrap()
                .lines()
                .any(|line| line.contains("allow list,search,readattr"))
        }

        let shared = tempfile::tempdir().unwrap();
        let status = Command::new("/bin/chmod")
            .args([
                "+a",
                "everyone allow list,search,readattr,directory_inherit,file_inherit",
            ])
            .arg(shared.path())
            .status()
            .unwrap();
        assert!(status.success());
        let control = shared.path().join("control");
        fs::create_dir(&control).unwrap();
        assert!(has_shared_acl(&control));

        let stage = StagingDirectory::for_drop_folder(shared.path()).unwrap();
        let root = stage.path().unwrap();
        let metadata = fs::metadata(&root).unwrap();
        assert_eq!(metadata.dev(), fs::metadata(shared.path()).unwrap().dev());
        assert_eq!(metadata.mode() & 0o777, 0o700);
        assert!(!has_shared_acl(&root));
        fs::write(root.join("partial"), b"partial output").unwrap();
        drop(stage);
        assert!(!root.exists());
    }

    #[test]
    fn folder_promises_preserve_standalone_and_nested_empty_directories() {
        let root = tempfile::tempdir().unwrap();
        let contents = listing(root.path());
        for selection in ["sce_sys/empty", "sce_sys"] {
            let destination = root.path().join(selection.rsplit('/').next().unwrap());
            let item = select(&contents, selection, ExtractionScope::Filesystem);
            deliver(item, &destination, &SilentProgress).unwrap();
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
        let contents = listing(temp.path());
        let item = || select(&contents, "sce_sys", ExtractionScope::All);
        let target = temp.path().join("existing");
        fs::create_dir(&target).unwrap();
        assert!(
            !deliver(item(), &target, &SilentProgress)
                .unwrap_err()
                .is_empty()
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        // A dismissed drag never opens the selected PKG.
        fs::remove_file(contents.package.path()).unwrap();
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
