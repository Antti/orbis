use super::update::PackageGuidance;
use super::*;
use crate::theme::{self, heading, muted};
use egui::{Color32, RichText};
use orbis_cli::install::ChangeKind;
use std::path::Path;

impl OutputFolder {
    #[cfg(target_os = "macos")]
    fn finder_reveal(&self) -> Option<std::process::Command> {
        let Self::Containing(item) = self else {
            return None;
        };
        let mut command = std::process::Command::new("/usr/bin/open");
        command.args(["-R", "--"]).arg(item);
        Some(command)
    }

    fn show_in_file_manager(&self) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(mut command) = self.finder_reveal() {
            let status = command.status()?;
            return if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "Finder could not reveal the extracted item ({status})."
                )))
            };
        }
        open::that(self.path())
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn finder_reveals_the_item_even_when_its_parent_is_an_app_bundle() {
    let output = OutputFolder::Containing("/tmp/My Files/Example.app/Contents".into());
    let command = output.finder_reveal().unwrap();
    assert_eq!(command.get_program(), "/usr/bin/open");
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        ["-R", "--", "/tmp/My Files/Example.app/Contents"]
    );
    assert!(
        OutputFolder::Directory("/tmp/My Files".into())
            .finder_reveal()
            .is_none()
    );
}

impl OrbisApp {
    pub(super) fn render(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        egui::Panel::top("toolbar")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .inner_margin(egui::Margin::symmetric(20, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    theme::package_mark(ui, 26.0);
                    ui.label(heading("Orbis", 18.0));
                    {
                        let layout =
                            egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true);
                        ui.with_layout(layout, |ui| {
                            if self.folder.is_none()
                                && self.export.is_none()
                                && ui
                                    .add_enabled(
                                        self.job.is_none(),
                                        egui::Button::new("Export game…"),
                                    )
                                    .clicked()
                            {
                                self.contents = None;
                                self.export = Some(super::tools::ExportState::default());
                                self.notice = None;
                            }
                            if ui
                                .add_enabled(
                                    self.job.is_none(),
                                    egui::Button::new("Open game folder…"),
                                )
                                .clicked()
                            {
                                self.choose_game(frame);
                            }
                            if self.package.is_some()
                                && ui
                                    .add_enabled(
                                        self.job.is_none() && !self.close_after_job,
                                        egui::Button::new("Close PKG"),
                                    )
                                    .clicked()
                            {
                                self.close_package();
                            }
                            if ui
                                .add_enabled(self.job.is_none(), egui::Button::new("Open PKG…"))
                                .clicked()
                            {
                                self.choose_package(frame, UpdateBase::default());
                            }
                        });
                    }
                });
            });
        if self.export.is_some()
            || self.package.is_some()
            || self.job.is_some()
            || self.notice.is_some()
            || self.folder.is_some()
        {
            egui::Panel::bottom("operation-bar")
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .inner_margin(egui::Margin::symmetric(20, 12)),
                )
                .show(ui, |ui| self.footer(ui, frame));
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ui.style())
                    .inner_margin(egui::Margin::symmetric(20, 12)),
            )
            .show(ui, |ui| {
                if let Some(browser) = &mut self.contents {
                    if self.notice.is_some() {
                        egui::ScrollArea::vertical().show(ui, |ui| self.result_details(ui));
                        return;
                    }
                    let action = ui
                        .add_enabled_ui(self.job.is_none() && !self.close_after_job, |ui| {
                            browser.show(ui)
                        })
                        .inner;
                    match action {
                        contents::BrowserAction::Stay => {}
                        contents::BrowserAction::Back => self.contents = None,
                        contents::BrowserAction::Extract(selection) => {
                            self.pick_contents(selection)
                        }
                        #[cfg(target_os = "macos")]
                        contents::BrowserAction::Drag(item) => {
                            match crate::drag::begin(frame, item) {
                                Ok(operation) => {
                                    self.native_drag_position =
                                        ui.input(|i| i.pointer.interact_pos());
                                    self.start(operation);
                                }
                                Err(error) => {
                                    self.local_error("Could not start drag", error.to_string())
                                }
                            }
                        }
                    }
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.export.is_some() {
                            if self.notice.is_none() {
                                ui.add_enabled_ui(
                                    self.job.is_none() && !self.close_after_job,
                                    |ui| self.export_settings(ui),
                                );
                            }
                        } else if self.folder.is_some() {
                            self.game_view(ui);
                        } else {
                            self.package_view(ui, frame);
                        }
                        self.result_details(ui);
                        if self.export.is_none() && self.folder.is_none() && self.package.is_some()
                        {
                            self.verification_details(ui, frame);
                        }
                    });
            });
    }

    fn package_view(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let idle = self.job.is_none() && !self.close_after_job;
        if let UpdateBase::Game(base) = &self.base {
            let base = base.clone();
            ui.label(heading("Install update", 21.0));
            path_label(ui, base.path(), "Game folder: ");
            if let Some(info) = &self.package {
                path_label(ui, info.path(), "Selected PKG: ");
            }
            ui.add_enabled_ui(idle, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Choose another PKG…").clicked() {
                        self.choose_package(frame, UpdateBase::Game(base.clone()));
                    }
                    if ui.button("Back to game").clicked() {
                        self.close_package();
                    }
                });
            });
        } else if self.package.is_some() {
            self.package_summary(ui);
        } else {
            self.empty_view(ui, frame);
            return;
        }
        let Some(info) = &self.package else { return };
        let guidance = self.update_target.controls(info, &self.base).guidance(
            self.action,
            self.metadata_only,
            self.passcode.is_some(),
        );
        let passcode = match guidance {
            PackageGuidance::ChooseAnotherPackage(reason) => {
                warning(ui, &reason);
                return;
            }
            PackageGuidance::Settings {
                warning: message,
                passcode,
            } => {
                if let Some(message) = message {
                    warning(ui, &message);
                }
                passcode
            }
        };
        for message in &info.warnings {
            warning(ui, message);
        }
        ui.separator();
        if self.notice.is_none() {
            ui.add_enabled_ui(idle, |ui| {
                self.passcode_settings(ui, passcode);
                self.settings(ui);
            });
        }
    }

    fn empty_view(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        ui.add_space((ui.available_height() * 0.18).max(12.0));
        ui.vertical_centered(|ui| {
            theme::package_mark(ui, 64.0);
            ui.add_space(12.0);
            ui.label(heading("Open a package or game folder", 21.0));
            ui.add_space(2.0);
            ui.label(muted(
                ui,
                "Drop a PlayStation 4 PKG, extracted game, or Orbis export folder here.",
            ));
            ui.add_space(16.0);
            if ui
                .add_enabled(self.job.is_none(), theme::primary("Open PKG…"))
                .clicked()
            {
                self.choose_package(frame, UpdateBase::default());
            }
            if ui
                .add_enabled(self.job.is_none(), egui::Button::new("Open game folder…"))
                .clicked()
            {
                self.choose_game(frame);
            }
        });
    }

    fn package_summary(&mut self, ui: &mut egui::Ui) {
        let info = self.package.as_ref().unwrap();
        let mut browse = false;
        ui.horizontal(|ui| {
            if let Some(texture) = &self.artwork {
                ui.add(
                    egui::Image::new(texture)
                        .fit_to_exact_size(egui::vec2(64.0, 64.0))
                        .corner_radius(9),
                );
            } else {
                theme::package_mark(ui, 64.0);
            }
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    browse = ui
                        .add_enabled(
                            self.job.is_none() && self.notice.is_none() && !self.close_after_job,
                            egui::Button::new("Browse contents…"),
                        )
                        .clicked();
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(heading(&info.title, 21.0)).truncate())
                            .on_hover_text(&info.title);
                    });
                });
                ui.label(format!("{} · {}", info.kind, info.title_id));
                let metadata = format!(
                    "App version {}  ·  {}  ·  Minimum system {}",
                    info.version.as_deref().unwrap_or("unavailable"),
                    human_size(info.size),
                    info.required_system.as_deref().unwrap_or("unavailable"),
                );
                ui.label(muted(ui, metadata).size(13.0));
            });
        });
        egui::CollapsingHeader::new("Package details").show(ui, |ui| {
            detail(ui, "Content ID", info.content_id.as_str());
            detail(ui, "Package version", info.package_version.as_deref().unwrap_or("Unavailable"));
            detail(ui, "Region from ID", info.region.unwrap_or("Unknown"));
            detail(ui, "Metadata entries", &info.metadata_entries.to_string());
            detail(ui, "Integrity", self.verification.as_ref().map_or("Not checked", |r| r.title()));
            detail(ui, "Package file", &info.path().display().to_string());
            ui.label(muted(ui, "Region is inferred from the content ID. The system version is declared by the package; neither establishes emulator compatibility.").size(12.0));
            if let Some(error) = info.update.readiness.rejection() { ui.label(muted(ui, operations::Failure::from_error(error).details).size(12.0)); }
        });
        if browse {
            self.start(Operation::Browse(info.source(self.passcode.clone())));
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        let info = self.package.as_ref().unwrap();
        if matches!(self.base, UpdateBase::Pick(_)) {
            let old_action = self.action;
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut self.action,
                    Action::Extract,
                    heading("Extract files", 14.0),
                );
                ui.add_enabled_ui(info.update.readiness.rejection().is_none(), |ui| {
                    let tab = ui.selectable_value(
                        &mut self.action,
                        Action::Update,
                        heading("Install update", 14.0),
                    );
                    if let Some(error) = info.update.readiness.rejection() {
                        tab.on_disabled_hover_text(operations::Failure::from_error(error).details);
                    }
                });
                ui.selectable_value(
                    &mut self.action,
                    Action::Verify,
                    heading("Verify package", 14.0),
                );
            });
            if old_action != self.action {
                self.update_target.discard_preview();
            }
        }
        ui.add_space(8.0);
        match self.action {
            Action::Verify => {
                ui.radio_value(
                    &mut self.metadata_only,
                    false,
                    "Full integrity and readability",
                );
                ui.radio_value(&mut self.metadata_only, true, "Metadata only (quicker)");
                ui.label(muted(ui, "Full verification reads the package and checks stored hashes, supported HMACs, and file readability. Metadata only excludes game data. Missing checks produce an incomplete result.").size(13.0));
            }
            Action::Extract => {
                if let Some(picker) =
                    folder_picker(ui, FolderTarget::Package, self.parent.as_deref())
                {
                    self.picker = Some(picker);
                }
                ui.horizontal(|ui| {
                    ui.label(muted(ui, "Folder name"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.folder_name)
                            .desired_width(ui.available_width()),
                    );
                });
                let valid = operations::folder_name_valid(&self.folder_name);
                if !valid {
                    warning(ui, "Use 1–100 letters, numbers, hyphens, or underscores.");
                }
                if let Some(parent) = self.parent.as_ref().filter(|_| valid) {
                    path_label(ui, &parent.join(&self.folder_name), "Output: ");
                }
                ui.checkbox(&mut self.resume, "Resume an unfinished extraction")
                    .on_hover_text(
                        "Existing files are checked before reuse. Conflicting files are preserved.",
                    );
            }
            Action::Update => {
                let old_mode = self.mode;
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(
                        &mut self.mode,
                        InstallMode::Separate,
                        "Keep update separate",
                    );
                    ui.selectable_value(
                        &mut self.mode,
                        InstallMode::Merge,
                        "Merge into game folder",
                    );
                });
                if self.mode != old_mode {
                    self.update_target_changed();
                }
                ui.add_space(5.0);
                if matches!(self.base, UpdateBase::Pick(_))
                    && let Some(picker) =
                        folder_picker(ui, FolderTarget::UpdateBase, self.base.path())
                {
                    self.picker = Some(picker);
                }
                if let Some(plan) = self.update_target.preview() {
                    ui.add_space(4.0);
                    ui.columns(2, |columns| {
                        metric(&mut columns[0], "Installed version", &plan.current_version);
                        metric(&mut columns[1], "Update version", &plan.update_version);
                    });
                    let count = |kind| plan.files.iter().filter(|file| file.change == kind).count();
                    let changes = if plan.mode == InstallMode::Merge {
                        format!(
                            "{} new  ·  {} replaced  ·  {} of originals retained",
                            count(ChangeKind::Add),
                            count(ChangeKind::Replace),
                            human_size(plan.backup_bytes)
                        )
                    } else {
                        format!(
                            "{} new  ·  {} replaced  ·  {} removed from update",
                            count(ChangeKind::Add),
                            count(ChangeKind::Replace),
                            count(ChangeKind::RemoveFromUpdate)
                        )
                    };
                    ui.label(muted(ui, changes).size(13.0));
                    ui.label(
                        muted(
                            ui,
                            format!(
                                "Space: about {} needed · {} available",
                                human_size(plan.required_free_bytes),
                                human_size(plan.available_bytes)
                            ),
                        )
                        .size(13.0),
                    );
                    path_label(ui, &plan.destination, "Destination: ");
                    if !plan.has_sufficient_space() {
                        warning(
                            ui,
                            "Not enough free space. Free space on this drive, then check again.",
                        );
                    }
                    let note = if plan.mode == InstallMode::Merge {
                        "Replaces files in this game folder. Originals are backed up beside it. Restore the base before applying another update."
                    } else {
                        "Base files stay unchanged. One previous installation is kept for rollback."
                    };
                    ui.label(muted(ui, note).size(12.0));
                } else if matches!(self.base, UpdateBase::Pick(_)) {
                    ui.label(muted(ui, if self.mode == InstallMode::Merge {
                        "Choose an original base game. Update files will replace game files, with backups for Restore base. Close the emulator first."
                    } else {
                        "Choose the game folder containing sce_sys. Orbis will check its identity, version, and available space."
                    }).size(13.0));
                }
            }
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        if let Some(job) = &self.job {
            let details = job.progress.snapshot();
            let cancelling = job.progress.cancelled.load(Ordering::Relaxed);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(heading(
                    if cancelling {
                        "Cancelling safely…"
                    } else {
                        &details.phase
                    },
                    14.0,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!cancelling, egui::Button::new("Cancel"))
                        .clicked()
                    {
                        job.cancel();
                    }
                });
            });
            let total = job.progress.total.load(Ordering::Relaxed);
            let done = job.progress.processed.load(Ordering::Relaxed);
            if total > 0 {
                ui.horizontal(|ui| {
                    let count = ui.label(format!("{} / {}", human_size(done), human_size(total)));
                    ui.add(
                        egui::ProgressBar::new((done as f64 / total as f64).clamp(0.0, 1.0) as f32)
                            .desired_height(10.0)
                            .fill(theme::ACCENT),
                    )
                    .labelled_by(count.id);
                });
            }
            if !details.file.is_empty() {
                ui.add(egui::Label::new(muted(ui, &details.file).size(12.0)).truncate())
                    .on_hover_text(&details.file);
            }
            return;
        }
        if let Some(notice) = &self.notice {
            let mut done = false;
            let mut reveal_error = None;
            let mut open_game = None;
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    heading(&notice.title, 14.0).color(if notice.needs_attention() {
                        theme::attention(ui)
                    } else {
                        ui.visuals().text_color()
                    }),
                );
                if let Some(OutputFolder::ExtractedGame(path)) = &notice.output
                    && ui
                        .add(theme::primary("Open game folder in Orbis"))
                        .clicked()
                {
                    open_game = Some(path.clone());
                }
                if let Some(output) = &notice.output {
                    let reveal = match output {
                        OutputFolder::ExtractedGame(_) => egui::Button::new("Show in file manager"),
                        OutputFolder::Directory(_) | OutputFolder::Containing(_) => {
                            theme::primary("Show in file manager")
                        }
                    };
                    if ui.add(reveal).clicked()
                        && let Err(error) = output.show_in_file_manager()
                    {
                        reveal_error = Some(error.to_string());
                    }
                }
                done = ui.button("Done").clicked();
            });
            if let Some(base) = open_game {
                self.open_game(base);
            } else if done {
                self.dismiss_notice();
            }
            if let Some(error) = reveal_error {
                self.local_error("Could not open the folder", error);
            }
            return;
        }
        if let Some(browser) = &mut self.contents {
            if let Some(selection) = browser.footer(ui) {
                self.pick_contents(selection);
            }
            return;
        }
        if self.export.is_some() {
            self.export_footer(ui, frame);
            return;
        }
        if self.folder.is_some() {
            self.game_footer(ui, frame);
            return;
        }
        let Some(package) = &self.package else {
            return;
        };
        let source = package.source(self.passcode.clone());
        ui.horizontal(|ui| {
            let caption = match self.action {
                Action::Verify => "Verification does not write package data.",
                Action::Extract => "Existing files are preserved.",
                Action::Update if self.update_target.preview().is_some() => {
                    "Close the emulator before installing."
                }
                Action::Update => "Check compatibility before installing.",
            };
            ui.label(muted(ui, caption).size(12.0));
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match self.action {
                    Action::Verify => {
                        if ui.add(theme::primary("Verify package")).clicked() {
                            self.start(Operation::Verify {
                                source,
                                metadata_only: self.metadata_only,
                            });
                        }
                    }
                    Action::Extract => {
                        let output = self
                            .parent
                            .as_ref()
                            .filter(|_| operations::folder_name_valid(&self.folder_name))
                            .map(|parent| parent.join(&self.folder_name));
                        if ui
                            .add_enabled(output.is_some(), theme::primary("Extract files"))
                            .clicked()
                        {
                            self.start(Operation::Extract {
                                source,
                                output: output.unwrap(),
                                resume: self.resume,
                            });
                        }
                    }
                    Action::Update => self.update_button(ui),
                },
            );
        });
    }

    fn update_button(&mut self, ui: &mut egui::Ui) {
        let Some(info) = &self.package else { return };
        let command = self.update_target.controls(info, &self.base).command();
        if ui
            .add_enabled(
                command != UpdateCommand::Unavailable,
                theme::primary(command.label()),
            )
            .clicked()
        {
            self.submit_update(command);
        }
    }

    fn result_details(&self, ui: &mut egui::Ui) {
        if let Some(notice) = &self.notice {
            ui.add_space(8.0);
            ui.label(&notice.message);
            if let Some(path) = &notice.output {
                path_label(ui, path.path(), "Output: ");
            }
            if let NoticeKind::ExportCheck(report) = &notice.kind
                && !report.issues.is_empty()
            {
                ui.label(heading(
                    format!("File issues ({})", report.issues.len()),
                    14.0,
                ));
                let row_height = ui.text_style_height(&egui::TextStyle::Body);
                egui::ScrollArea::vertical()
                    .id_salt("export-issues")
                    .max_height(220.0)
                    .show_rows(ui, row_height, report.issues.len(), |ui, rows| {
                        for issue in &report.issues[rows] {
                            use orbis_cli::install::DirectoryIssueKind::*;
                            let kind = match issue.kind {
                                Changed => "Changed",
                                Missing => "Missing",
                                Unexpected => "Unexpected",
                                WrongType => "Wrong type",
                            };
                            let label = format!("{kind} · {}", issue.path);
                            ui.add(egui::Label::new(&label).truncate())
                                .on_hover_text(&label);
                        }
                    });
            }
            if !notice.details.is_empty() {
                egui::CollapsingHeader::new("Error details")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(&notice.details);
                    });
            }
        }
        let warnings = self
            .job
            .as_ref()
            .map_or_else(|| self.warnings.clone(), |job| job.progress.snapshot());
        if warnings.warning_count > 0 {
            egui::CollapsingHeader::new(format!("Warnings ({})", warnings.warning_count))
                .default_open(true)
                .show(ui, |ui| {
                    for warning in &warnings.warnings {
                        ui.label(warning);
                    }
                    if warnings.warning_count > warnings.warnings.len() {
                        ui.label(muted(ui, "Showing the first 100 warnings."));
                    }
                });
        }
    }
}

pub(super) fn metric(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(muted(ui, label).size(12.0));
    ui.label(heading(value, 15.0));
}

fn detail(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(120.0, 18.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_width(120.0);
                ui.label(muted(ui, label).size(13.0));
            },
        );
        ui.add(egui::Label::new(RichText::new(value).size(13.0)).wrap())
            .context_menu(|ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(value.into());
                    ui.close();
                }
            });
    });
}

pub(super) fn path_label(ui: &mut egui::Ui, path: &Path, prefix: &str) {
    let full = format!("{prefix}{}", path.display());
    ui.add(egui::Label::new(muted(ui, &full).size(12.0)).truncate())
        .on_hover_text(&full);
}

pub(super) fn folder_picker(
    ui: &mut egui::Ui,
    target: FolderTarget,
    path: Option<&Path>,
) -> Option<FolderPicker> {
    let clicked = ui
        .horizontal(|ui| {
            ui.label(heading(target.title(), 13.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let browse = ui.button("Browse…");
                let text = path
                    .as_ref()
                    .map_or_else(|| "Choose a folder".into(), |p| p.display().to_string());
                let field = ui
                    .add_sized(
                        [ui.available_width(), 32.0],
                        egui::Button::new(RichText::new(&text).size(13.0)).truncate(),
                    )
                    .on_hover_text(text);
                browse.clicked() || field.clicked()
            })
            .inner
        })
        .inner;
    clicked.then(|| FolderPicker::new(target, FolderCheck::new([path])))
}

pub(super) fn warning(ui: &mut egui::Ui, message: &str) {
    let fill = if ui.visuals().dark_mode {
        Color32::from_rgb(58, 44, 28)
    } else {
        Color32::from_rgb(255, 245, 227)
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(6)
        .inner_margin(9)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(message)
                    .size(13.0)
                    .color(theme::attention(ui)),
            );
        });
}
