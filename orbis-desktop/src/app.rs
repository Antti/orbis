use crate::{
    operations::{self, Operation, Outcome, OutputFolder, PackageInfo, human_size},
    worker::{Details, Job},
};
use eframe::egui;

mod contents;
mod folders;
mod game;
#[cfg(test)]
mod tests;
mod tools;
mod update;
mod view;
use folders::{FolderCheck, FolderPicker, FolderTarget};
use game::FolderView;
use orbis_cli::install::{DirectoryReport, ExportTarget, GameTarget, InstallMode};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use update::{PasscodePrompt, UpdateCommand, UpdateTargetState};

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Action {
    #[default]
    Extract,
    Update,
    Verify,
}

struct Notice {
    title: String,
    message: String,
    details: String,
    output: Option<OutputFolder>,
    kind: NoticeKind,
}

enum NoticeKind {
    Success,
    Attention,
    RefreshGame(GameTarget),
    ExportCheck(DirectoryReport),
}

impl Notice {
    fn needs_attention(&self) -> bool {
        match &self.kind {
            NoticeKind::Attention => true,
            NoticeKind::ExportCheck(report) => !report.complete || !report.issues.is_empty(),
            _ => false,
        }
    }
}

enum UpdateBase {
    Pick(Option<GameTarget>),
    Game(GameTarget),
}

impl Default for UpdateBase {
    fn default() -> Self {
        Self::Pick(None)
    }
}

impl UpdateBase {
    fn picked(path: PathBuf) -> Self {
        Self::Pick(Some(GameTarget::open(path)))
    }

    fn path(&self) -> Option<&Path> {
        self.target().map(GameTarget::path)
    }

    fn target(&self) -> Option<&GameTarget> {
        match self {
            Self::Pick(target) => target.as_ref(),
            Self::Game(target) => Some(target),
        }
    }
}

// Persist only folders chosen in extraction dialogs. OsString preserves non-UTF-8 paths.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ExtractionDestinations {
    package: Option<OsString>,
    contents: Option<OsString>,
}

impl ExtractionDestinations {
    const KEY: &str = "extraction_destinations";

    fn remembered(folder: Option<&OsStr>) -> Option<&Path> {
        folder.map(Path::new).filter(|p| p.is_absolute())
    }
}

#[derive(Default)]
pub struct OrbisApp {
    ctx: egui::Context,
    package: Option<PackageInfo>,
    artwork: Option<egui::TextureHandle>,
    contents: Option<contents::ContentsBrowser>,
    destinations: ExtractionDestinations,
    action: Action,
    parent: Option<PathBuf>,
    saved_parent: Option<FolderCheck>,
    picker: Option<FolderPicker>,
    folder_name: String,
    resume: bool,
    base: UpdateBase,
    update_target: UpdateTargetState,
    mode: InstallMode,
    folder: Option<FolderView>,
    job: Option<Job>,
    notice: Option<Notice>,
    warnings: Details,
    metadata_only: bool,
    verification: Option<Box<operations::VerificationReport>>,
    passcode_input: zeroize::Zeroizing<String>,
    passcode: Option<Arc<operations::Passcode>>,
    pending_passcode: Option<Arc<operations::Passcode>>,
    refreshing_package: bool,
    export: Option<tools::ExportState>,
    close_prompt: bool,
    close_after_job: bool,
    native_drag_position: Option<egui::Pos2>,
}

impl OrbisApp {
    pub fn restore_destinations(&mut self, storage: &dyn eframe::Storage) {
        self.destinations =
            eframe::get_value(storage, ExtractionDestinations::KEY).unwrap_or_default();
    }

    pub fn new(ctx: &egui::Context, path: Option<PathBuf>) -> Self {
        crate::theme::configure(ctx);
        let mut app = Self {
            ctx: ctx.clone(),
            ..Self::default()
        };
        if let Some(path) = path {
            app.open(path);
        }
        app
    }

    fn open(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.open_game(path);
        } else {
            self.open_package(path, UpdateBase::default());
        }
    }

    fn contents_destination(&self) -> FolderCheck {
        let saved = ExtractionDestinations::remembered(self.destinations.contents.as_deref());
        FolderCheck::new([saved, self.parent.as_deref()])
    }

    fn extract_contents_to(&mut self, selection: contents::Selection, output: PathBuf) {
        if let Some(browser) = &self.contents
            && let Some(operation) = browser.extract_to(selection, output.clone())
        {
            self.destinations.contents = Some(output.into_os_string());
            self.start(operation);
        }
    }

    fn reset_package(&mut self, base: UpdateBase) {
        self.passcode = None;
        self.pending_passcode = None;
        self.reset_passcode_input();
        self.verification = None;
        self.refreshing_package = false;
        self.package = None;
        self.contents = None;
        self.artwork = None;
        self.parent = None;
        self.saved_parent = None;
        if !matches!((&self.base, &base), (UpdateBase::Game(old), UpdateBase::Game(new)) if old.path() == new.path())
        {
            self.mode = InstallMode::Separate;
        }
        self.base = base;
        self.update_target = UpdateTargetState::Unchecked;
        self.folder_name.clear();
        self.resume = false;
    }

    fn open_package(&mut self, path: PathBuf, base: UpdateBase) {
        self.export = None;
        self.folder = None;
        self.reset_package(base);
        self.start(Operation::OpenPackage(path));
    }

    fn close_package(&mut self) {
        let base = std::mem::take(&mut self.base);
        self.reset_package(UpdateBase::default());
        if self.folder.is_some() {
            return;
        }
        match (&mut self.export, base) {
            (Some(export), UpdateBase::Game(target)) => export.return_to_game = Some(target),
            (None, UpdateBase::Game(target)) => self.refresh_game(target),
            (None, UpdateBase::Pick(_)) => {
                self.notice = None;
                self.warnings = Details::default();
            }
            (Some(_), UpdateBase::Pick(_)) => {}
        }
    }

    fn start(&mut self, operation: Operation) {
        if self.job.is_some() {
            return;
        }
        if matches!(operation, Operation::Verify { .. }) {
            self.verification = None;
        }
        self.notice = None;
        self.warnings = Details::default();
        match Job::start(operation, self.ctx.clone()) {
            Ok(job) => self.job = Some(job),
            Err(e) => {
                self.pending_passcode = None;
                self.refreshing_package = false;
                self.local_error("Could not start the operation", e.to_string());
            }
        }
        self.ctx.request_repaint();
    }

    fn local_error(&mut self, title: &str, details: String) {
        self.notice = Some(Notice {
            title: title.into(),
            message: String::new(),
            details,
            output: None,
            kind: NoticeKind::Attention,
        });
    }

    fn dismiss_notice(&mut self) {
        self.warnings = Details::default();
        if let Some(Notice {
            kind: NoticeKind::RefreshGame(target),
            ..
        }) = self.notice.take()
        {
            self.refresh_game(target);
        }
    }

    fn finish_game_action(
        &mut self,
        title: &str,
        message: String,
        output: PathBuf,
        refresh: Option<GameTarget>,
    ) {
        self.update_target = UpdateTargetState::Unchecked;
        let kind = match refresh {
            Some(target) => {
                self.set_game(target.clone(), None, None);
                NoticeKind::RefreshGame(target)
            }
            None => NoticeKind::Success,
        };
        self.notice = Some(Notice {
            title: title.into(),
            message,
            details: String::new(),
            output: Some(OutputFolder::Directory(output)),
            kind,
        });
    }

    fn poll(&mut self) {
        if let Some(check) = &self.saved_parent
            && let std::task::Poll::Ready(path) = check.poll()
        {
            self.saved_parent = None;
            self.parent =
                path.or_else(|| self.package.as_ref()?.path().parent().map(PathBuf::from));
        }
        if !self.job.as_ref().is_some_and(Job::is_finished) {
            return;
        }
        let job = self.job.take().unwrap();
        let cancelled = job.progress.cancelled.load(Ordering::Relaxed);
        self.close_prompt = false;
        let label = job.label;
        let help = job.help;
        self.warnings = job.progress.snapshot();
        match job.finish() {
            Ok(Outcome::Inspected(mut info)) => {
                self.artwork = info.artwork.take().map(|image| {
                    self.ctx
                        .load_texture("package-artwork", image, egui::TextureOptions::LINEAR)
                });
                if let Some(passcode) = self.pending_passcode.take() {
                    self.passcode = Some(passcode);
                }
                let from_game = matches!(self.base, UpdateBase::Game(_));
                if from_game {
                    self.action = Action::Update;
                } else if !self.refreshing_package {
                    self.action = if info.update.readiness.has_update_metadata() {
                        Action::Update
                    } else {
                        Action::Extract
                    };
                    self.folder_name = operations::suggested_folder(&info);
                    if let Some(path) =
                        ExtractionDestinations::remembered(self.destinations.package.as_deref())
                    {
                        self.saved_parent = Some(FolderCheck::new([Some(path)]));
                    } else {
                        self.parent = info.path().parent().map(PathBuf::from);
                    }
                } else if self.action == Action::Update
                    && !info.update.readiness.has_update_metadata()
                {
                    self.action = Action::Extract;
                }
                self.refreshing_package = false;
                self.package = Some(*info);
                if !cancelled && !self.close_after_job {
                    self.update_target_changed();
                } else {
                    self.update_target = UpdateTargetState::Unchecked;
                }
            }
            #[cfg(target_os = "macos")]
            Ok(Outcome::DragDismissed) => {}
            Ok(Outcome::Contents(listing)) => {
                self.contents = Some(contents::ContentsBrowser::new(listing));
            }
            Ok(Outcome::UpdateTarget(Ok(target))) => {
                self.base = match self.base {
                    UpdateBase::Pick(_) => UpdateBase::Pick(Some(target)),
                    UpdateBase::Game(_) => UpdateBase::Game(target),
                };
                self.update_target = UpdateTargetState::AwaitingPasscode;
            }
            Ok(Outcome::UpdateTarget(Err(error))) => {
                self.update_target = UpdateTargetState::Rejected(error);
            }
            Ok(Outcome::Verified(report)) => {
                self.notice = Some(Notice {
                    title: report.title().into(),
                    message: String::new(),
                    details: report.error.clone().unwrap_or_default(),
                    output: None,
                    kind: if report.status == "complete" {
                        NoticeKind::Success
                    } else {
                        NoticeKind::Attention
                    },
                });
                self.verification = Some(report);
            }
            Ok(Outcome::ExportPreview(plan)) => {
                if let Some(export) = &mut self.export {
                    export.preview = Some(plan);
                }
            }
            Ok(Outcome::Preview(preview)) => {
                self.update_target = UpdateTargetState::Preview(preview)
            }
            Ok(Outcome::GameStatus {
                target,
                status,
                rollback,
            }) => {
                self.update_target = UpdateTargetState::Unchecked;
                self.set_game(target, Some(status), rollback);
            }
            Ok(Outcome::GameChanged {
                target,
                title,
                message,
            }) => {
                self.finish_game_action(title, message, target.path().to_owned(), Some(target));
            }
            Ok(Outcome::UpdateInstalled { target, plan }) => {
                let from_game = matches!(self.base, UpdateBase::Game(_));
                if from_game {
                    self.reset_package(UpdateBase::default());
                }
                let (title, detail) = match plan.mode {
                    InstallMode::Separate => (
                        "Update installed",
                        "You can restore the previous version from the game folder.",
                    ),
                    InstallMode::Merge => (
                        "Update merged",
                        "Keep the adjacent backup folder to restore the base.",
                    ),
                };
                let message = format!(
                    "{} is now at version {}. {detail}",
                    plan.title_id, plan.update_version
                );
                let refresh = (from_game || plan.mode == InstallMode::Merge).then_some(target);
                self.finish_game_action(title, message, plan.destination, refresh);
            }
            Ok(Outcome::ExportOpened(info)) => {
                self.folder = Some(FolderView::Export(info));
            }
            Ok(Outcome::ExportVerified { export, report }) => {
                self.show_export_check(export, report);
            }
            Ok(Outcome::Finished {
                title,
                message,
                output,
                incomplete,
            }) => {
                self.update_target.discard_preview();
                self.notice = Some(Notice {
                    title,
                    message,
                    output: Some(output),
                    details: String::new(),
                    kind: if incomplete {
                        NoticeKind::Attention
                    } else {
                        NoticeKind::Success
                    },
                });
            }
            Err(failure) => {
                self.pending_passcode = None;
                self.refreshing_package = false;
                if let Some(export) = &mut self.export {
                    export.preview = None;
                }
                self.update_target.discard_preview();
                self.notice = Some(Notice {
                    title: if failure.cancelled {
                        "Operation cancelled".into()
                    } else {
                        format!("{label} failed")
                    },
                    message: help.into(),
                    details: failure.details,
                    output: None,
                    kind: NoticeKind::Attention,
                });
            }
        }
    }

    fn show_export_check(&mut self, export: operations::CheckedExport, report: DirectoryReport) {
        let version = report
            .update_version
            .as_ref()
            .unwrap_or(&report.base_version);
        let title = if !report.complete {
            "Export incomplete"
        } else if !report.issues.is_empty() {
            "Export verification failed"
        } else {
            "Export complete and verified"
        };
        let count = report.checked_files;
        let files = if count == 1 { "file" } else { "files" };
        let checked = format!("Checked {count} {files} against the export manifest.");
        let (message, output) = match export {
            operations::CheckedExport::Created(export) => {
                self.update_target.discard_preview();
                (
                    format!(
                        "{} · Version {version}\n{checked} Total export size is {}.",
                        report.title_id,
                        human_size(export.bytes)
                    ),
                    Some(OutputFolder::Directory(export.destination)),
                )
            }
            operations::CheckedExport::Opened(info) => {
                self.folder = Some(FolderView::Export(info));
                (checked, None)
            }
        };
        self.notice = Some(Notice {
            title: title.into(),
            message,
            details: String::new(),
            output,
            kind: NoticeKind::ExportCheck(report),
        });
    }

    fn choose_game(&mut self, frame: &eframe::Frame) {
        if let Some(base) = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title("Open a game or export folder")
            .pick_folder()
        {
            self.open_game(base);
        }
    }

    fn choose_package(&mut self, frame: &eframe::Frame, base: UpdateBase) {
        if let Some(path) = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title(match base {
                UpdateBase::Game(_) => "Choose an update PKG for this game",
                UpdateBase::Pick(_) => "Open a PlayStation 4 package",
            })
            .add_filter("PlayStation 4 package", &["pkg"])
            .pick_file()
        {
            self.open_package(path, base);
        }
    }
}

impl eframe::App for OrbisApp {
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, ExtractionDestinations::KEY, &self.destinations);
    }

    fn raw_input_hook(&mut self, _: &egui::Context, input: &mut egui::RawInput) {
        if let Some(pos) = self.native_drag_position.take() {
            // The native session owns the rest of the gesture. Its mouse-up can
            // go to the file manager, so end egui's drag before the next input.
            input.events.insert(
                0,
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pos,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            );
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll();
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_prompt = !self.close_after_job;
            }
        } else if self.close_after_job {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.picker.is_some() {
            // The selection belongs to this dialog until it returns or is cancelled.
            ui.disable();
            self.poll_picker(frame);
        } else if self.job.is_none() && !self.close_after_job {
            // Consume drops during painting, not logic: logic can also run with
            // the previous frame's input while the window is hidden.
            let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
            if dropped.len() > 1 {
                self.local_error(
                    "Open one item at a time",
                    "Drop a PKG file or an extracted game folder onto the window.".into(),
                );
            } else if let Some(file) = dropped.first() {
                let path = file.path().to_owned();
                if let UpdateBase::Game(base) = &self.base
                    && self.folder.is_none()
                    && self.export.is_none()
                    && !path.is_dir()
                {
                    self.open_package(path, UpdateBase::Game(base.clone()));
                } else {
                    self.open(path);
                }
            }
        }
        if self.close_prompt {
            egui::Modal::new(egui::Id::unique("close-operation")).show(&ctx, |ui| {
                ui.heading("An operation is still running");
                ui.label(
                    "Orbis can cancel and close after the current operation has stopped safely.",
                );
                ui.horizontal(|ui| {
                    if ui.button("Keep working").clicked() {
                        self.close_prompt = false;
                    }
                    if ui.button("Cancel and close").clicked() {
                        if let Some(job) = &self.job {
                            job.cancel();
                        }
                        self.close_after_job = true;
                        self.close_prompt = false;
                    }
                });
            });
        }
        self.render(ui, frame);
        if self.saved_parent.is_some() || self.picker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}
