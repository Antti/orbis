use super::view::{metric, path_label, warning};
use super::*;
use crate::theme::{self, heading, muted};
use orbis_cli::install::{InstallationStatus, SeparateRollback};

pub(super) enum FolderView {
    Uninspected(PathBuf),
    Game(Box<GameFolder>),
    Export(ExportTarget),
}

impl FolderView {
    fn path(&self) -> &std::path::Path {
        match self {
            Self::Uninspected(path) => path,
            Self::Game(game) => game.target.path(),
            Self::Export(export) => export.opened().path(),
        }
    }
}

pub(super) struct GameFolder {
    pub target: GameTarget,
    // A mutation invalidates the last scan even if it stops partway through.
    pub status: Option<Box<InstallationStatus>>,
    rollback: Option<SeparateRollback>,
    confirming_rollback: bool,
}

impl GameFolder {
    pub fn show(&self, ui: &mut egui::Ui) {
        let Some(status) = &self.status else { return };
        let needs_attention = !status.issues.is_empty() || !status.unmanaged_directories.is_empty();
        let (mode, active) = match (status.mode, status.active_version.as_deref()) {
            _ if status.pending_recovery => ("Interrupted installation", "Unknown"),
            (InstallMode::Merge, version) => {
                ("Merged into game folder", version.unwrap_or("Unknown"))
            }
            (InstallMode::Separate, Some(version)) => ("Separate update", version),
            (InstallMode::Separate, None) if needs_attention => {
                ("Installation needs attention", "Unknown")
            }
            (InstallMode::Separate, None) => ("Base game only", status.base_version.as_str()),
        };
        ui.add_space(12.0);
        ui.label(heading(&status.title_id, 17.0));
        ui.label(mode);
        ui.add_space(10.0);
        ui.columns(2, |columns| {
            metric(&mut columns[0], "Base version", &status.base_version);
            metric(&mut columns[1], "Active version", active);
        });
        if let Some(version) = &status.rollback_version {
            ui.add_space(6.0);
            let target = if status.rollback == "base" {
                "Base"
            } else {
                "Update"
            };
            ui.label(format!("Rollback target: {target} {version}"));
        }
        if status.mode == InstallMode::Merge {
            ui.add_space(8.0);
            ui.label(if status.pending_recovery {
                "Close the emulator and recover the original game files before using this folder."
            } else {
                "Restore base puts the original files back and removes update-only files. Close the emulator before restoring."
            });
            ui.label(
                muted(
                    ui,
                    "Keep the adjacent .<game>.orbis-install backup folder with your game.",
                )
                .size(12.0),
            );
        }
        for issue in &status.issues {
            warning(ui, issue);
        }
        if !status.unmanaged_directories.is_empty() {
            ui.label(heading("Unmanaged update folders", 14.0));
            for path in &status.unmanaged_directories {
                path_label(ui, path, "");
            }
        }
        if !status.modified_files.is_empty() {
            egui::CollapsingHeader::new(format!(
                "Modified files ({})",
                status.modified_files.len()
            ))
            .show(ui, |ui| {
                for path in status.modified_files.iter().take(100) {
                    ui.label(path);
                }
                if status.modified_files.len() > 100 {
                    ui.label("Showing the first 100 files.");
                }
            });
        }
    }
}

impl OrbisApp {
    pub(super) fn game_view(&mut self, ui: &mut egui::Ui) {
        let folder = self.folder.as_ref().unwrap();
        let title = match folder {
            FolderView::Uninspected(_) => "Selected folder",
            FolderView::Game(_) => "Game folder",
            FolderView::Export(_) => "Exported game",
        };
        let mut back = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            ui.label(heading(title, 21.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(self.job.is_none() && self.notice.is_none(), |ui| {
                    back = ui.button("Back").clicked();
                    refresh = ui.button("Refresh").clicked();
                });
            });
        });
        if back {
            self.folder = match self.folder.take() {
                Some(FolderView::Game(game)) => game.target.export_target().map(FolderView::Export),
                _ => None,
            };
            self.update_target = UpdateTargetState::Unchecked;
            return;
        }
        if refresh {
            match folder {
                FolderView::Game(game) => self.refresh_game(game.target.clone()),
                FolderView::Uninspected(path) => {
                    self.start(Operation::OpenFolder(GameTarget::open(path.clone())))
                }
                FolderView::Export(export) => {
                    self.start(Operation::OpenFolder(export.game_target()))
                }
            }
            return;
        }
        path_label(ui, folder.path(), "");
        match folder {
            FolderView::Uninspected(_) => {}
            FolderView::Game(game) => game.show(ui),
            FolderView::Export(info) => {
                ui.add_space(12.0);
                match info.opened().summary() {
                    Ok(summary) => {
                        ui.label(heading(&summary.title_id, 17.0));
                        metric(ui, "Export version", summary.version());
                        if !summary.complete {
                            warning(
                                ui,
                                "Incomplete export. The export manifest records an unfinished copy.",
                            );
                        }
                        if self.job.is_none() && self.notice.is_none() {
                            ui.label(muted(
                                ui,
                                "Verify files to check this copy against its export manifest.",
                            ));
                        }
                    }
                    Err(error) => {
                        warning(
                            ui,
                            &format!(
                                "Cannot read .orbis-export.json. {}",
                                operations::Failure::from_error(error).details
                            ),
                        );
                        ui.label(muted(ui, "Repair the manifest and choose Refresh to verify files. You can still check the installation and restore a managed update."));
                    }
                }
            }
        }
    }

    pub(super) fn open_game(&mut self, base: PathBuf) {
        self.contents = None;
        if matches!(self.base, UpdateBase::Game(_)) {
            self.reset_package(UpdateBase::default());
        }
        self.export = None;
        self.update_target = UpdateTargetState::Unchecked;
        self.folder = Some(FolderView::Uninspected(base.clone()));
        self.start(Operation::OpenFolder(GameTarget::open(base)));
    }

    pub(super) fn refresh_game(&mut self, target: GameTarget) {
        self.update_target = UpdateTargetState::Unchecked;
        self.set_game(target.clone(), None, None);
        self.start(if target.opened_export().is_none() {
            Operation::OpenFolder(target)
        } else {
            Operation::CheckGame { target }
        });
    }

    pub(super) fn set_game(
        &mut self,
        target: GameTarget,
        status: Option<Box<InstallationStatus>>,
        rollback: Option<SeparateRollback>,
    ) {
        self.folder = Some(FolderView::Game(Box::new(GameFolder {
            target,
            status,
            rollback,
            confirming_rollback: false,
        })));
    }

    pub(super) fn game_footer(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let game = match self.folder.as_mut().unwrap() {
            FolderView::Uninspected(_) => return,
            FolderView::Game(game) => game,
            FolderView::Export(info) => {
                let operation = ui
                    .horizontal_wrapped(|ui| {
                        let summary = info.opened().summary();
                        if summary.is_ok() && ui.add(theme::primary("Verify files")).clicked() {
                            Some(Operation::VerifyExport(info.clone()))
                        } else if summary.map_or(true, |s| s.is_base_only())
                            && ui.button("Installation status…").clicked()
                        {
                            Some(Operation::CheckGame {
                                target: info.game_target(),
                            })
                        } else {
                            None
                        }
                    })
                    .inner;
                if let Some(operation) = operation {
                    self.start(operation);
                }
                return;
            }
        };
        let usable_base = game
            .target
            .opened_export()
            .is_none_or(|e| e.summary().is_ok_and(|s| s.complete));
        let target = game.target.clone();
        let state = game.status.as_ref().map(|s| (s.mode, s.pending_recovery));
        let healthy = game.status.as_ref().is_some_and(|s| {
            s.issues.is_empty() && s.unmanaged_directories.is_empty() && s.modified_files.is_empty()
        });
        if let Some(plan) = &game.rollback
            && game.confirming_rollback
        {
            let rollback_target = if plan.restores_base() {
                "base game"
            } else {
                "previous update"
            };
            ui.label(heading(
                format!(
                    "Switch from {} to {rollback_target} {}?",
                    plan.active_version(),
                    plan.target_version()
                ),
                15.0,
            ));
            ui.label("Close the emulator first. Restoring removes the active update and uses the only rollback point.");
            let confirm = ui
                .horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        game.confirming_rollback = false;
                    }
                    ui.add(theme::primary("Confirm restore")).clicked()
                })
                .inner;
            if confirm {
                let plan = game.rollback.take().unwrap();
                game.status = None;
                game.confirming_rollback = false;
                self.start(Operation::RollbackSeparate { target, plan });
            }
            return;
        }
        let mut update_base = None;
        let mut operation = None;
        ui.horizontal_wrapped(|ui| match state {
            Some((InstallMode::Separate, false)) => {
                if usable_base && healthy && ui.add(theme::primary("Install update…")).clicked() {
                    update_base = Some(UpdateBase::Game(game.target.clone()));
                    return;
                }
                if usable_base && ui.button("Export this game…").clicked() {
                    self.export = Some(tools::ExportState::from_base(game.target.clone()));
                }
                if let Some(plan) = &game.rollback {
                    let target = if plan.restores_base() {
                        "base"
                    } else {
                        "previous update"
                    };
                    if ui
                        .button(format!("Restore {target} {}…", plan.target_version()))
                        .clicked()
                    {
                        game.confirming_rollback = true;
                    }
                }
            }
            Some((InstallMode::Merge, pending)) => {
                let label = if pending {
                    "Recover base"
                } else {
                    "Restore base"
                };
                if ui.add(theme::primary(label)).clicked() {
                    game.status = None;
                    operation = Some(if pending {
                        Operation::RecoverBase { target }
                    } else {
                        Operation::RestoreBase { target }
                    });
                }
            }
            _ => {}
        });
        if let Some(base) = update_base {
            self.choose_package(frame, base);
        } else if let Some(operation) = operation {
            self.start(operation);
        }
    }
}
