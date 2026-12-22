use super::{OrbisApp, contents::Selection};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    task::Poll,
    time::{Duration, Instant},
};

/// A directory hint is optional. An unresponsive mount must never hold up the UI.
pub(super) struct FolderCheck {
    result: Receiver<Option<PathBuf>>,
    deadline: Instant,
}

impl FolderCheck {
    pub(super) fn new<const N: usize>(paths: [Option<&Path>; N]) -> Self {
        let (send, result) = mpsc::channel();
        let paths = paths.map(|path| path.map(Path::to_owned));
        if paths.iter().any(Option::is_some) {
            // If spawning fails, the disconnected channel also selects the fallback.
            let _ = std::thread::Builder::new()
                .name("orbis-folder".into())
                .spawn(move || {
                    let folder = paths.into_iter().flatten().find(|path| path.is_dir());
                    let _ = send.send(folder);
                });
        }
        Self {
            result,
            deadline: Instant::now() + Duration::from_millis(350),
        }
    }

    pub(super) fn poll(&self) -> Poll<Option<PathBuf>> {
        match self.result.try_recv() {
            Ok(path) => Poll::Ready(path),
            Err(TryRecvError::Empty) if Instant::now() < self.deadline => Poll::Pending,
            Err(_) => Poll::Ready(None),
        }
    }
}

pub(super) enum FolderTarget {
    Package,
    Contents(Selection),
    UpdateBase,
    ExportBase,
    ExportDestination,
}

impl FolderTarget {
    pub(super) fn title(&self) -> &'static str {
        match self {
            Self::Package => "Destination",
            Self::Contents(_) => "Choose a folder for extracted files",
            Self::UpdateBase => "Extracted base game",
            Self::ExportBase => "Original base game",
            Self::ExportDestination => "Export destination",
        }
    }
}

pub(super) struct FolderPicker {
    target: FolderTarget,
    initial: FolderCheck,
}

impl FolderPicker {
    pub(super) fn new(target: FolderTarget, initial: FolderCheck) -> Self {
        Self { target, initial }
    }
}

impl OrbisApp {
    pub(super) fn pick_contents(&mut self, selection: Selection) {
        self.picker = Some(FolderPicker::new(
            FolderTarget::Contents(selection),
            self.contents_destination(),
        ));
    }

    pub(super) fn poll_picker(&mut self, frame: &eframe::Frame) {
        let Some(picker) = &self.picker else { return };
        let Poll::Ready(initial) = picker.initial.poll() else {
            return;
        };
        let target = self.picker.take().unwrap().target;
        let mut dialog = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title(target.title());
        if let Some(path) = initial {
            dialog = dialog.set_directory(path);
        }
        let selected = dialog.pick_folder();
        self.ctx.request_repaint();
        if let Some(path) = selected {
            self.apply_folder(target, path);
        }
    }

    fn apply_folder(&mut self, target: FolderTarget, path: PathBuf) {
        match target {
            FolderTarget::Package => {
                self.saved_parent = None;
                self.destinations.package = Some(path.clone().into_os_string());
                self.parent = Some(path);
                self.notice = None;
            }
            FolderTarget::Contents(selection) => self.extract_contents_to(selection, path),
            FolderTarget::UpdateBase => {
                self.base = super::UpdateBase::picked(path);
                self.update_target_changed();
            }
            FolderTarget::ExportBase => {
                if let Some(export) = &mut self.export {
                    export.set_base(path);
                }
            }
            FolderTarget::ExportDestination => {
                if let Some(export) = &mut self.export {
                    export.set_parent(path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::finish;

    // Keep the sender alive to simulate a filesystem call that has not returned.
    fn stalled() -> (mpsc::Sender<Option<PathBuf>>, FolderCheck) {
        let (send, result) = mpsc::channel();
        (
            send,
            FolderCheck {
                result,
                deadline: Instant::now() + Duration::from_secs(10),
            },
        )
    }

    #[test]
    fn stalled_destination_falls_back_once_and_discards_late_results() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("game.pkg");
        std::fs::write(&pkg, crate::features::signed_pkg()).unwrap();
        let mut app = OrbisApp::default();
        app.open(pkg);
        finish(&mut app);
        let (send, check) = stalled();
        app.parent = None;
        app.saved_parent = Some(check);
        app.poll();
        assert!(app.parent.is_none());
        assert!(app.package.is_some());

        app.saved_parent.as_mut().unwrap().deadline = Instant::now();
        app.poll();
        assert_eq!(app.parent.as_deref(), Some(temp.path()));
        assert!(send.send(Some(temp.path().join("slow"))).is_err());
    }

    #[test]
    fn picking_a_folder_or_closing_the_package_supersedes_an_unfinished_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = OrbisApp::default();
        let (send, check) = stalled();
        app.saved_parent = Some(check);
        app.apply_folder(FolderTarget::Package, temp.path().to_owned());
        assert!(send.send(Some(temp.path().join("old"))).is_err());
        assert_eq!(app.parent.as_deref(), Some(temp.path()));
        assert_eq!(
            app.destinations.package.as_deref(),
            Some(temp.path().as_os_str())
        );

        let (send, check) = stalled();
        app.saved_parent = Some(check);
        app.close_package();
        assert!(send.send(Some(temp.path().to_owned())).is_err());
        assert!(app.parent.is_none());
    }
}
