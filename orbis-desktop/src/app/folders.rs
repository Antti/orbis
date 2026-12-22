use super::{ExtractionDestinations, OrbisApp, contents::Selection};
use std::{
    path::{Path, PathBuf},
    task::{Poll, ready},
};

mod lookup;
#[cfg(target_os = "macos")]
use crate::macos;
pub(super) use lookup::FolderCheck;
use lookup::Lookups;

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

enum Picker {
    Checking(FolderCheck),
    #[cfg(target_os = "macos")]
    Open(macos::Sheet),
}

impl Picker {
    fn poll(
        &mut self,
        frame: &eframe::Frame,
        _ctx: &eframe::egui::Context,
        title: &str,
    ) -> Poll<Option<PathBuf>> {
        let check = match self {
            Self::Checking(check) => check,
            #[cfg(target_os = "macos")]
            Self::Open(sheet) => return sheet.poll(),
        };
        let initial = ready!(check.poll());
        #[cfg(target_os = "macos")]
        {
            let Some(sheet) = macos::Sheet::open(frame, _ctx, title, initial.as_deref()) else {
                return Poll::Ready(None);
            };
            *self = Self::Open(sheet);
            Poll::Pending
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut dialog = rfd::FileDialog::new().set_parent(frame).set_title(title);
            if let Some(path) = initial {
                dialog = dialog.set_directory(path);
            }
            Poll::Ready(dialog.pick_folder())
        }
    }
}

#[derive(Default)]
pub(super) struct Folders {
    lookups: Lookups,
    restoring: Option<FolderCheck>,
    picker: Option<(FolderTarget, Picker)>,
}

impl Folders {
    pub(super) fn pick(&mut self, target: FolderTarget, initial: Option<&Path>) {
        self.picker = Some((target, Picker::Checking(self.lookups.check([initial]))));
    }

    pub(super) fn picking(&self) -> bool {
        self.picker.is_some()
    }

    pub(super) fn checking(&self) -> bool {
        self.restoring.is_some() || matches!(self.picker, Some((_, Picker::Checking(_))))
    }

    pub(super) fn reset(&mut self) {
        self.restoring = None;
        self.picker = None;
    }
}

impl OrbisApp {
    pub(super) fn restore_parent(&mut self, package: &Path) {
        match ExtractionDestinations::remembered(self.destinations.package.as_deref()) {
            Some(path) => self.folders.restoring = Some(self.folders.lookups.check([Some(path)])),
            None => self.parent = package.parent().map(PathBuf::from),
        }
    }

    pub(super) fn poll_parent(&mut self) {
        if let Some(check) = &self.folders.restoring
            && let Poll::Ready(path) = check.poll()
        {
            self.folders.restoring = None;
            self.parent =
                path.or_else(|| self.package.as_ref()?.path().parent().map(PathBuf::from));
        }
    }

    pub(super) fn contents_destination(&mut self) -> FolderCheck {
        let saved = ExtractionDestinations::remembered(self.destinations.contents.as_deref());
        self.folders.lookups.check([saved, self.parent.as_deref()])
    }

    pub(super) fn pick_contents(&mut self, selection: Selection) {
        self.folders.picker = Some((
            FolderTarget::Contents(selection),
            Picker::Checking(self.contents_destination()),
        ));
    }

    pub(super) fn poll_picker(&mut self, frame: &eframe::Frame) {
        let Some((target, picker)) = &mut self.folders.picker else {
            return;
        };
        if let Poll::Ready(selected) = picker.poll(frame, &self.ctx, target.title()) {
            let (target, _) = self.folders.picker.take().unwrap();
            if let Some(path) = selected {
                self.apply_folder(target, path);
            }
            self.ctx.request_repaint();
        }
    }

    fn apply_folder(&mut self, target: FolderTarget, path: PathBuf) {
        match target {
            FolderTarget::Package => {
                self.folders.restoring = None;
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
    use std::time::{Duration, Instant};

    #[test]
    fn stalled_destination_falls_back_once_and_discards_late_results() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("game.pkg");
        std::fs::write(&pkg, crate::features::signed_pkg()).unwrap();
        let mut app = OrbisApp::default();
        app.open(pkg);
        finish(&mut app);
        app.parent = None;
        app.folders.restoring = Some(FolderCheck::pending(Path::new("slow"), Instant::now()));
        app.poll();
        assert_eq!(app.parent.as_deref(), Some(temp.path()));
        assert!(!app.folders.checking());
    }

    #[test]
    fn picking_a_folder_or_closing_the_package_supersedes_an_unfinished_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = OrbisApp::default();
        let stalled =
            || FolderCheck::pending(Path::new("old"), Instant::now() + Duration::from_secs(10));
        app.folders.restoring = Some(stalled());
        app.apply_folder(FolderTarget::Package, temp.path().to_owned());
        assert!(!app.folders.checking());
        assert_eq!(app.parent.as_deref(), Some(temp.path()));
        assert_eq!(
            app.destinations.package.as_deref(),
            Some(temp.path().as_os_str())
        );

        app.folders.restoring = Some(stalled());
        app.close_package();
        assert!(!app.folders.checking());
        assert!(app.parent.is_none());
    }
}
