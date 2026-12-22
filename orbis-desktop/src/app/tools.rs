use super::view::{folder_picker, path_label, warning};
use super::*;
use crate::theme::{self, heading, muted};

pub(super) struct ExportState {
    base: Option<GameTarget>,
    pub(super) return_to_game: Option<GameTarget>,
    parent: Option<PathBuf>,
    name: String,
    resume: bool,
    pub preview: Option<Box<orbis_cli::install::ExportPreview>>,
}

impl Default for ExportState {
    fn default() -> Self {
        Self {
            base: None,
            return_to_game: None,
            parent: None,
            name: "merged-game".into(),
            resume: true,
            preview: None,
        }
    }
}

impl ExportState {
    pub(super) fn set_base(&mut self, path: PathBuf) {
        self.base = Some(GameTarget::open(path));
        self.preview = None;
    }

    pub(super) fn set_parent(&mut self, path: PathBuf) {
        self.parent = Some(path);
        self.preview = None;
    }

    pub(super) fn from_base(base: GameTarget) -> Self {
        Self {
            base: Some(base),
            ..Self::default()
        }
    }

    fn output(&self) -> Option<PathBuf> {
        self.parent
            .as_ref()
            .filter(|_| operations::folder_name_valid(&self.name))
            .map(|p| p.join(&self.name))
    }

    fn check_export(&mut self) -> Option<Operation> {
        self.preview = None;
        Some(Operation::PreviewExport {
            base: self.base.clone()?,
            output: self.output()?,
            resume: self.resume,
        })
    }

    fn change_destination(&mut self, parent: PathBuf) -> Option<Operation> {
        self.set_parent(parent);
        self.check_export()
    }
}

impl OrbisApp {
    pub(super) fn passcode_input_id() -> egui::Id {
        egui::Id::unique("package-passcode-input")
    }

    pub(super) fn reset_passcode_input(&mut self) {
        self.passcode_input = Default::default();
        let id = Self::passcode_input_id();
        if let Some(mut state) = egui::TextEdit::load_state(&self.ctx, id) {
            // egui shares undo/redo history with cloned widget state and Memory.
            // Clear that shared history before removing the stored editor state.
            state.clear_undoer();
        }
        self.ctx
            .data_mut(|data| data.remove::<egui::text_edit::TextEditState>(id));
    }

    pub(super) fn passcode_settings(&mut self, ui: &mut egui::Ui, prompt: PasscodePrompt) {
        if prompt == PasscodePrompt::Hidden {
            return;
        }
        let required = prompt == PasscodePrompt::Required;
        let label = if self.passcode.is_some() {
            "Package passcode · validated"
        } else if required {
            "Package passcode required"
        } else {
            "Package passcode (optional)"
        };
        egui::CollapsingHeader::new(label)
            .default_open(required)
            .show(ui, |ui| {
                ui.label(muted(ui, "Enter a known 32-character passcode to unlock encrypted metadata. It is kept only for this open package and is never saved in reports."));
                ui.add(egui::TextEdit::singleline(&mut *self.passcode_input).id(Self::passcode_input_id()).password(true).char_limit(32).hint_text("32-character package passcode"));
                ui.horizontal(|ui| {
                    if ui.add_enabled(self.passcode_input.len() == 32, egui::Button::new("Validate passcode")).clicked() {
                        self.validate_passcode();
                    }
                    if ui.add_enabled(self.passcode.is_some(), egui::Button::new("Clear passcode")).clicked() {
                        self.clear_passcode();
                    }
                });
                if self.passcode.is_some() {
                    ui.label("Passcode accepted for this package. Details above show any entries that remain unavailable.");
                }
            });
        ui.add_space(6.0);
    }

    pub(super) fn clear_passcode(&mut self) {
        self.passcode = None;
        self.pending_passcode = None;
        self.reset_passcode_input();
        self.refresh_package();
    }

    pub(super) fn validate_passcode(&mut self) {
        let value = std::mem::take(&mut self.passcode_input);
        self.reset_passcode_input();
        match operations::Passcode::new(value) {
            Ok(passcode) => {
                self.pending_passcode = Some(Arc::new(passcode));
                self.refresh_package();
            }
            Err(error) => self.local_error("Invalid passcode", error.into()),
        }
    }

    fn refresh_package(&mut self) {
        if let Some(info) = &self.package {
            self.verification = None;
            self.update_target.discard_preview();
            self.refreshing_package = true;
            let passcode = self
                .pending_passcode
                .clone()
                .or_else(|| self.passcode.clone());
            self.start(Operation::Inspect(info.source(passcode)));
        }
    }

    pub(super) fn verification_details(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let Some(report) = &self.verification else {
            return;
        };
        ui.add_space(10.0);
        ui.label(heading(report.title(), 15.0));
        ui.label(if report.metadata_only {
            "Scope: metadata only. Game data was not verified."
        } else {
            "Scope: full package integrity and readability."
        });
        ui.label(format!(
            "{} SHA-256 · {} HMAC · {} unavailable · {} failed",
            report.summary.digests,
            report.summary.macs,
            report.summary.unavailable,
            report.summary.failed
        ));
        if let Some(readability) = &report.readability {
            ui.label(format!(
                "{} files read ({}) · {} skipped",
                readability.files,
                human_size(readability.bytes),
                readability.skipped.len()
            ));
        }
        for (reason, count) in &report.unavailable_reasons {
            ui.label(muted(ui, format!("{reason}: {count}")));
        }
        ui.label(
            muted(
                ui,
                "Stored-data consistency does not establish publisher authenticity.",
            )
            .size(12.0),
        );
        if ui
            .add_enabled(
                self.job.is_none(),
                egui::Button::new("Save verification report…"),
            )
            .clicked()
            && let Some(destination) = rfd::FileDialog::new()
                .set_parent(frame)
                .set_title("Save verification summary to a new JSON file")
                .add_filter("JSON report", &["json"])
                .set_file_name("orbis-verification.json")
                .save_file()
        {
            if let Err(error) = report.save(&destination) {
                self.local_error(
                    "Could not save report",
                    format!("{error}. Choose a new filename; existing files are preserved."),
                );
            } else {
                self.notice = Some(Notice {
                    title: "Verification report saved".into(),
                    message: destination.display().to_string(),
                    details: String::new(),
                    output: destination
                        .parent()
                        .map(|p| OutputFolder::Directory(p.to_owned())),
                    kind: NoticeKind::Success,
                });
            }
        }
    }

    pub(super) fn export_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(heading("Export merged game", 21.0));
        ui.label(muted(ui, "Copy an original base and its managed separate update into one independent folder. With no installed update, export the base alone."));
        ui.add_space(10.0);
        let state = self.export.as_mut().unwrap();
        let mut changed = false;
        if let Some(picker) = folder_picker(
            ui,
            FolderTarget::ExportBase,
            state.base.as_ref().map(GameTarget::path),
        ) {
            self.picker = Some(picker);
        }
        if let Some(picker) =
            folder_picker(ui, FolderTarget::ExportDestination, state.parent.as_deref())
        {
            self.picker = Some(picker);
        }
        ui.horizontal(|ui| {
            ui.label("Folder name");
            changed |= ui.text_edit_singleline(&mut state.name).changed();
        });
        if !operations::folder_name_valid(&state.name) {
            warning(ui, "Use 1–100 letters, numbers, hyphens, or underscores.");
        }
        changed |= ui
            .checkbox(
                &mut state.resume,
                "Resume and retain completed files after interruption",
            )
            .changed();
        if changed {
            state.preview = None;
        }
        if let Some(output) = state.output() {
            path_label(ui, &output, "Output: ");
        }
        ui.label(muted(ui, "Close the emulator and keep the source files unchanged. An in-place merge must be restored before export. Existing conflicting files are never replaced.").size(12.0));
        if let Some(preview) = &state.preview {
            let plan = preview.plan();
            ui.separator();
            ui.label(heading(&plan.title_id, 16.0));
            ui.label(format!(
                "Base {} · Update {}",
                plan.base_version,
                plan.update_version.as_deref().unwrap_or("none")
            ));
            ui.label(format!(
                "{} files ({}) · {} from update",
                plan.files,
                human_size(plan.bytes),
                plan.update_files
            ));
            ui.label(format!(
                "Space reserve: {} · {} free now",
                human_size(plan.filesystem.required_free_bytes),
                human_size(plan.filesystem.available_bytes)
            ));
            if plan.filesystem.reclaimable_bytes > 0 {
                ui.label(format!(
                    "Resuming may free {} from interrupted copies.",
                    human_size(plan.filesystem.reclaimable_bytes)
                ));
            }
            if let Some(work) = preview.resume_plan() {
                ui.label(format!(
                    "{} files reusable · {} files to copy ({})",
                    work.reusable_files,
                    work.remaining_files,
                    human_size(work.remaining_bytes)
                ));
            }
            ui.label(muted(ui, "The space reserve includes staging and filesystem overhead. Resuming checks completed files and reserves space for missing files. The finished export is verified automatically.").size(12.0));
        }
        ui.add_space(10.0);
        if ui.button("Back").clicked() {
            let target = state.return_to_game.take();
            self.export = None;
            if let Some(target) = target {
                self.refresh_game(target);
            }
        }
    }

    pub(super) fn export_footer(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let state = self.export.as_mut().unwrap();
        let mut operation = None;
        let shortfall = state
            .preview
            .as_ref()
            .map_or(0, |preview| preview.plan().filesystem.shortfall_bytes());
        if shortfall > 0 {
            warning(
                ui,
                &format!(
                    "This destination needs {} more free space.",
                    human_size(shortfall)
                ),
            );
        }
        ui.horizontal_wrapped(|ui| {
            if shortfall > 0 {
                if ui.add(theme::primary("Choose another drive…")).clicked()
                    && let Some(parent) = rfd::FileDialog::new()
                        .set_parent(frame)
                        .set_title("Choose a folder for the export")
                        .pick_folder()
                {
                    operation = state.change_destination(parent);
                }
            } else if state.preview.is_some()
                && ui.add(theme::primary("Export and verify")).clicked()
            {
                operation = state.preview.take().map(Operation::Export);
            }
            let check_button = if state.preview.is_some() {
                egui::Button::new("Check again")
            } else {
                theme::primary("Check export")
            };
            if operation.is_none()
                && ui
                    .add_enabled(
                        state.base.is_some() && state.output().is_some(),
                        check_button,
                    )
                    .clicked()
            {
                operation = state.check_export();
            }
            ui.label(muted(ui, "The original game and update stay unchanged.").size(12.0));
        });
        if let Some(operation) = operation {
            self.start(operation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{DroppedPath, click, finish, frame, opened_game};
    use super::*;
    use orbis_cli::{SilentProgress, install::ExportPreview};
    use std::fs;

    #[test]
    fn closing_an_update_pkg_from_export_returns_to_the_original_game_on_back() {
        use crate::common;
        let temp = tempfile::tempdir().unwrap();
        let base = common::base_game(temp.path());
        let mut app = OrbisApp::new(&egui::Context::default(), Some(base.clone()));
        finish(&mut app);
        let target = opened_game(&app).target.clone();
        let path = temp.path().join("update.pkg");
        fs::write(&path, common::update("01.12", "base.txt", b"PATCH")).unwrap();
        app.open_package(path, UpdateBase::Game(target));
        finish(&mut app);
        let file = app.package.as_ref().unwrap().file_weak_ref();
        click(&mut app, "Export game…");
        app.export.as_mut().unwrap().name = "my-export".into();
        click(&mut app, "Close PKG");
        assert!(file.upgrade().is_none());
        assert!(app.job.is_none());
        assert_eq!(app.export.as_ref().unwrap().name, "my-export");

        fs::write(
            base.join("sce_sys/param.sfo"),
            common::sfo("CUSA00000", "gd", "01.01"),
        )
        .unwrap();
        click(&mut app, "Back");
        finish(&mut app);
        assert!(app.export.is_none());
        let game = opened_game(&app);
        assert_eq!(game.target.path(), base);
        assert_eq!(game.status.as_ref().unwrap().base_version, "01.01");
    }

    #[test]
    fn open_game_and_export_the_installed_separate_update() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::common::base_game(temp.path());
        let mut app = OrbisApp::default();
        app.open(base.clone());
        finish(&mut app);
        let view = frame(&mut app, Default::default());
        assert!(
            view.nodes
                .iter()
                .any(|(_, node)| node.value() == Some("Base game only"))
        );
        assert!(!temp.path().join(".CUSA00000.orbis-install").exists());

        let path = temp.path().join("update.pkg");
        fs::write(&path, crate::common::update("01.12", "base.txt", b"PATCH")).unwrap();
        app.open(path);
        finish(&mut app);
        assert!(app.folder.is_none());
        app.base = UpdateBase::picked(base.clone());
        click(&mut app, "Check update");
        finish(&mut app);
        click(&mut app, "Install update");
        finish(&mut app);
        assert_eq!(app.notice.as_ref().unwrap().title, "Update installed");
        click(&mut app, "Done");
        assert!(app.package.is_some() && app.folder.is_none() && app.job.is_none());

        frame(
            &mut app,
            egui::RawInput {
                dropped_files: vec![Arc::new(DroppedPath(base.clone()))],
                ..Default::default()
            },
        );
        finish(&mut app);
        let view = frame(&mut app, Default::default());
        for label in [
            "Separate update",
            "01.00",
            "Active version",
            "01.12",
            "Rollback target: Base 01.00",
        ] {
            assert!(
                view.nodes
                    .iter()
                    .any(|(_, node)| node.value() == Some(label)),
                "missing {label}"
            );
        }
        click(&mut app, "Export this game…");
        let export = app.export.as_mut().unwrap();
        assert_eq!(export.base.as_ref().unwrap().path(), base);
        assert!(export.parent.is_none() && export.preview.is_none());
        export.parent = Some(temp.path().to_owned());
        click(&mut app, "Check export");
        finish(&mut app);
        click(&mut app, "Export and verify");
        finish(&mut app);
        assert_eq!(
            app.notice.as_ref().unwrap().title,
            "Export complete and verified"
        );
        assert_eq!(
            fs::read(temp.path().join("merged-game/base.txt")).unwrap(),
            b"PATCH"
        );
        assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
        click(&mut app, "Done");
        click(&mut app, "Check export");
        finish(&mut app);
        let preview = app.export.as_ref().unwrap().preview.as_ref().unwrap();
        assert_eq!(preview.resume_plan().unwrap().remaining_bytes, 0);
        let total = human_size(preview.plan().bytes);
        click(&mut app, "Export and verify");
        finish(&mut app);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .message
                .contains(&format!("Total export size is {total}."))
        );
        click(&mut app, "Done");
        click(&mut app, "Back");
        assert!(app.export.is_none());
        assert_eq!(opened_game(&app).target.path(), base);
    }

    #[test]
    fn reexport_keeps_the_selected_copy_through_preview_and_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::common::base_game(temp.path());
        let selected = temp.path().join("export");
        let replacement = temp.path().join("replacement");
        let original = temp.path().join("original");
        for dir in [&selected, &replacement] {
            orbis_cli::install::export_merged(&base, dir, SilentProgress).unwrap();
        }
        let swap = || {
            fs::rename(&selected, &original).unwrap();
            fs::rename(&replacement, &selected).unwrap();
        };
        let mut app = OrbisApp::default();
        app.open(selected.clone());
        finish(&mut app);
        click(&mut app, "Installation status…");
        finish(&mut app);
        click(&mut app, "Export this game…");
        app.export.as_mut().unwrap().parent = Some(temp.path().into());

        swap();
        click(&mut app, "Check export");
        finish(&mut app);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .details
                .contains("folder changed")
        );
        click(&mut app, "Done");
        fs::rename(&selected, &replacement).unwrap();
        fs::rename(&original, &selected).unwrap();
        click(&mut app, "Check export");
        finish(&mut app);
        swap();
        click(&mut app, "Export and verify");
        finish(&mut app);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .details
                .contains("folder changed")
        );
        assert!(!temp.path().join("merged-game").exists());
        assert!(!temp.path().join(".export.orbis-install").exists());
    }

    #[test]
    fn choosing_another_drive_rechecks_the_new_parent_with_the_same_settings() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::common::base_game(temp.path());
        let next = temp.path().join("other-drive");
        fs::create_dir(&next).unwrap();
        for resume in [true, false] {
            let name = "my-export";
            let preview =
                ExportPreview::new(&base, &temp.path().join(name), resume, SilentProgress).unwrap();
            let mut state = ExportState {
                base: Some(GameTarget::open(base.clone())),
                parent: Some(temp.path().to_owned()),
                name: name.into(),
                resume,
                preview: Some(Box::new(preview)),
                ..ExportState::default()
            };
            let Some(Operation::PreviewExport {
                base: selected,
                output,
                resume: selected_resume,
            }) = state.change_destination(next.clone())
            else {
                panic!("choosing a destination must start a new check");
            };
            assert_eq!(selected.path(), base);
            assert_eq!(output, next.join(name));
            assert_eq!(selected_resume, resume);
            assert!(state.preview.is_none());
        }
    }

    #[test]
    fn check_again_starts_a_new_preview_with_one_click() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::common::base_game(temp.path());
        let preview = ExportPreview::new(
            &base,
            &temp.path().join("merged-game"),
            true,
            SilentProgress,
        )
        .unwrap();
        let mut app = OrbisApp {
            export: Some(ExportState {
                base: Some(GameTarget::open(base)),
                parent: Some(temp.path().to_owned()),
                preview: Some(Box::new(preview)),
                ..ExportState::default()
            }),
            ..OrbisApp::default()
        };
        click(&mut app, "Check again");
        let job = app
            .job
            .take()
            .expect("Check again should dispatch the preview");
        assert!(matches!(job.finish().unwrap(), Outcome::ExportPreview(_)));
    }
}
