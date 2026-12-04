use super::{Operation, egui, human_size};
use crate::{
    operations::{PackageContents, UnavailableLayer},
    theme,
};
use orbis_cli::ExtractionScope;
use std::collections::BTreeSet;

pub(super) enum BrowserAction {
    Stay,
    Back,
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    Drag(crate::drag::Item),
}

pub(super) struct ContentsBrowser {
    contents: PackageContents,
    query: String,
    scope: ExtractionScope,
    matches: Vec<usize>,
    // Only explicit selections. A selected folder covers all its descendants, even when filtered.
    selected: BTreeSet<String>,
}

impl ContentsBrowser {
    pub(super) fn new(contents: PackageContents) -> Self {
        Self {
            scope: ExtractionScope::All,
            matches: (0..contents.listing.items.len()).collect(),
            contents,
            query: String::new(),
            selected: BTreeSet::new(),
        }
    }

    fn filter(&mut self) {
        let query = self.query.trim().to_lowercase();
        self.matches.clear();
        self.matches
            .extend(
                self.contents
                    .listing
                    .items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| {
                        let visible = self.scope == ExtractionScope::All
                            || item.scope == ExtractionScope::All
                            || self.scope == item.scope;
                        (visible && (query.is_empty() || item.path.to_lowercase().contains(&query)))
                            .then_some(i)
                    }),
            );
    }

    fn set_selected(&mut self, index: usize, checked: bool) {
        let item = &self.contents.listing.items[index];
        if checked {
            if item.bytes.is_none() {
                let prefix = format!("{}/", item.path);
                self.selected.retain(|path| !path.starts_with(&prefix));
            }
            self.selected.insert(item.path.clone());
        } else {
            self.selected.remove(&item.path);
        }
    }

    pub(super) fn footer(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) -> Option<Operation> {
        let mut output = None;
        ui.horizontal(|ui| {
            ui.label(format!("{} selected", self.selected.len()));
            if !self.selected.is_empty() && ui.link("Clear selection").clicked() {
                self.selected.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.selected.is_empty(),
                        theme::primary("Extract selected…"),
                    )
                    .clicked()
                {
                    output = rfd::FileDialog::new()
                        .set_parent(frame)
                        .set_title("Extract selected paths into this folder")
                        .pick_folder();
                }
            });
        });
        self.contents
            .extract_selected(self.scope, &self.selected, output?)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) -> BrowserAction {
        let back = ui
            .horizontal(|ui| {
                ui.label(theme::heading("Package contents", 21.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.button("Back to package").clicked()
                })
                .inner
            })
            .inner;
        if back {
            return BrowserAction::Back;
        }
        super::view::path_label(ui, self.contents.package.path(), "");
        if let Some(unavailable) = &self.contents.unavailable {
            let (warning, title, error) = match unavailable {
                UnavailableLayer::Metadata(error) => (
                    "Package metadata unavailable. Showing game files only.",
                    "Metadata error",
                    error,
                ),
                UnavailableLayer::Filesystem(error) => (
                    "Game filesystem unavailable. Showing package metadata only.",
                    "Filesystem error",
                    error,
                ),
            };
            super::view::warning(ui, warning);
            egui::CollapsingHeader::new(title).show(ui, |ui| {
                ui.label(error);
            });
        }
        let mut changed = false;
        if self.contents.has_overlaps() {
            ui.label("Some paths occur in both sources. Choose a source to extract those paths.");
            let previous = self.scope;
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.scope, ExtractionScope::All, "All contents");
                ui.selectable_value(
                    &mut self.scope,
                    ExtractionScope::Metadata,
                    "Package metadata",
                );
                ui.selectable_value(
                    &mut self.scope,
                    ExtractionScope::Filesystem,
                    "Game filesystem",
                );
            });
            if previous != self.scope {
                self.selected.clear();
                changed = true;
            }
        }
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search paths")
                    .desired_width(f32::INFINITY),
            )
            .changed();
        if changed {
            self.filter();
        }
        if self.matches.is_empty() {
            ui.label(if self.contents.listing.items.is_empty() {
                "This package has no listed paths."
            } else {
                "No matching paths."
            });
            return BrowserAction::Stay;
        }
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if changed {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let height = ui.spacing().interact_size.y;
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        let mut dragged = None;
        scroll.show_rows(ui, height, self.matches.len(), |ui, range| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            for row in range {
                let index = self.matches[row];
                let item = &self.contents.listing.items[index];
                let inherited = item
                    .path
                    .match_indices('/')
                    .any(|(end, _)| self.selected.contains(&item.path[..end]));
                let needs_layer = !self.contents.selectable(self.scope, &item.path);
                let mut checked = inherited || self.selected.contains(&item.path);
                let mut label = match item.bytes {
                    Some(_) => item.path.clone(),
                    None => format!("{}/", item.path),
                };
                if needs_layer {
                    match item.scope {
                        ExtractionScope::Metadata => label.push_str(" (package metadata)"),
                        ExtractionScope::Filesystem => label.push_str(" (game filesystem)"),
                        ExtractionScope::All => {}
                    }
                }
                let toggled = ui
                    .horizontal(|ui| {
                        let width = (ui.available_width() - 90.0).max(0.0);
                        let changed = ui
                            .allocate_ui_with_layout(
                                egui::vec2(width, height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let response = ui
                                        .add_enabled(
                                            !inherited && !needs_layer,
                                            egui::Checkbox::new(&mut checked, label),
                                        )
                                        .on_disabled_hover_text(if needs_layer {
                                            "Choose Package metadata or Game filesystem to extract this path"
                                        } else {
                                            "Included with the selected folder"
                                        });
                                    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
                                    if ui.is_enabled() && !needs_layer {
                                        let drag = if inherited {
                                            // A checked parent disables this checkbox, but its child can still be dragged.
                                            ui.interact(response.rect, response.id.with("drag"), egui::Sense::click_and_drag())
                                        } else {
                                            response.interact(egui::Sense::drag())
                                        };
                                        let drag = drag.on_hover_text(format!("{}\n{}", item.path, crate::drag::HINT))
                                            .on_hover_cursor(egui::CursorIcon::Grab);
                                        if drag.drag_started_by(egui::PointerButton::Primary) {
                                            dragged = Some(index);
                                        }
                                    }
                                    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
                                    let response = response.on_hover_text(&item.path);
                                    response.changed()
                                },
                            )
                            .inner;
                        if let Some(bytes) = item.bytes {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(theme::muted(ui, human_size(bytes)));
                                },
                            );
                        }
                        changed
                    })
                    .inner;
                if toggled {
                    self.set_selected(index, checked);
                }
            }
        });
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        if let Some(index) = dragged {
            return BrowserAction::Drag(crate::drag::Item::from_row(
                &self.contents,
                index,
                self.scope,
            ));
        }
        BrowserAction::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{
            OrbisApp,
            tests::{click, finish, frame, opened_game},
        },
        common, features,
        operations::{self, Outcome, OutputFolder},
    };
    use orbis_cli::SilentProgress;
    use std::{fs, path::Path};

    fn extraction(app: &OrbisApp, output: &Path) -> Option<Operation> {
        let browser = app.contents.as_ref().unwrap();
        browser
            .contents
            .extract_selected(browser.scope, &browser.selected, output.to_owned())
    }

    fn open_browser(path: &Path) -> OrbisApp {
        let mut app = OrbisApp::new(&egui::Context::default(), Some(path.to_owned()));
        finish(&mut app);
        assert!(app.contents.is_none());
        click(&mut app, "Browse contents…");
        finish(&mut app);
        assert!(app.contents.is_some());
        app
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    #[test]
    fn dragging_a_row_exports_that_path_without_toggling_the_checkbox() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = open_browser(&path);
        let browser = app.contents.as_mut().unwrap();
        let item = drag_row(browser, "hello.txt");
        assert_eq!(item.path, "hello.txt");
        assert_eq!(item.scope, ExtractionScope::Filesystem);
        assert!(browser.selected.is_empty());
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    #[test]
    fn dragging_a_child_preserves_the_checked_parent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = open_browser(&path);
        click(&mut app, "sce_sys/");
        let browser = app.contents.as_mut().unwrap();
        let item = drag_row(browser, "sce_sys/param.sfo");
        assert_eq!(item.path, "sce_sys/param.sfo");
        assert_eq!(item.scope, ExtractionScope::Metadata);
        assert_eq!(browser.selected, BTreeSet::from(["sce_sys".to_owned()]));
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    fn drag_row(browser: &mut ContentsBrowser, name: &str) -> crate::drag::Item {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut render = |events| {
            let mut action = BrowserAction::Stay;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = browser.show(ui);
                },
            );
            output.textures_delta.clear();
            (action, output.platform_output.accesskit_update.unwrap())
        };
        let (_, tree) = render(vec![]);
        let rect = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(name))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        let pos = egui::pos2((rect.x0 + 8.0) as f32, ((rect.y0 + rect.y1) / 2.0) as f32);
        let (pressed, _) = render(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ]);
        assert!(matches!(pressed, BrowserAction::Stay));
        let (drag, _) = render(vec![egui::Event::PointerMoved(pos + egui::vec2(20.0, 0.0))]);
        let BrowserAction::Drag(item) = drag else {
            panic!("expected an outgoing drag")
        };
        item
    }

    #[test]
    fn close_pkg_releases_the_summary_and_browser_handles() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = OrbisApp::new(&egui::Context::default(), Some(path));
        finish(&mut app);
        let file = app.package.as_ref().unwrap().file_weak_ref();
        click(&mut app, "Browse contents…");
        assert!(
            frame(&mut app, Default::default())
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Close PKG") && node.is_disabled())
        );
        finish(&mut app);
        assert!(app.contents.is_some());
        click(&mut app, "Close PKG");
        assert!(file.upgrade().is_none());
        assert!(app.contents.is_none() && app.package.is_none());
        assert!(app.notice.is_none());
    }

    #[test]
    fn close_pkg_releases_the_source_while_the_game_folder_stays_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = open_browser(&path);
        let file = app.package.as_ref().unwrap().file_weak_ref();
        let base = common::base_game(temp.path());
        app.open_game(base.clone());
        finish(&mut app);
        click(&mut app, "Close PKG");
        assert!(file.upgrade().is_none());
        assert_eq!(opened_game(&app).target.path(), base);
        click(&mut app, "Back");
        assert!(app.folder.is_none() && app.package.is_none());
    }

    #[test]
    fn browsing_a_replaced_package_requires_a_fresh_inspection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = OrbisApp::new(&egui::Context::default(), Some(path.clone()));
        finish(&mut app);
        app.start(Operation::Verify {
            source: app.package.as_ref().unwrap().source(None),
            metadata_only: true,
        });
        finish(&mut app);
        assert!(app.verification.is_some());
        click(&mut app, "Done");

        fs::rename(&path, temp.path().join("original.pkg")).unwrap();
        fs::write(&path, common::update("02.00", "replacement.txt", b"new")).unwrap();
        click(&mut app, "Browse contents…");
        finish(&mut app);
        assert!(app.contents.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .details
                .contains("selected PKG changed")
        );

        app.open(path);
        finish(&mut app);
        assert!(app.verification.is_none());
        assert_eq!(
            app.package.as_ref().unwrap().version.as_deref(),
            Some("02.00")
        );
        click(&mut app, "Browse contents…");
        finish(&mut app);
        click(&mut app, "replacement.txt");
        let output = temp.path().join("files");
        app.start(extraction(&app, &output).unwrap());
        finish(&mut app);
        assert_eq!(fs::read(output.join("replacement.txt")).unwrap(), b"new");
    }

    #[test]
    fn search_keeps_selection_and_folder_extraction_preserves_other_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = open_browser(&path);
        let output = temp.path().join("files");
        assert!(extraction(&app, &output).is_none());
        let tree = frame(&mut app, Default::default());
        assert!(
            tree.nodes
                .iter()
                .any(|(_, n)| n.label() == Some("Extract selected…") && n.is_disabled())
        );
        click(&mut app, "sce_sys/param.sfo");
        click(&mut app, "sce_sys/");
        let browser = app.contents.as_mut().unwrap();
        assert_eq!(browser.selected.len(), 1);
        browser.query = "HELLO".into();
        browser.filter();
        assert_eq!(browser.matches.len(), 1);
        assert_eq!(
            browser.contents.listing.items[browser.matches[0]].bytes,
            Some(5)
        );

        let extract = || operations::run(extraction(&app, &output).unwrap(), &SilentProgress);
        assert!(matches!(
            extract().unwrap(),
            Outcome::Finished {
                output: OutputFolder::Directory(_),
                incomplete: false,
                ..
            }
        ));
        let metadata = output.join("sce_sys/param.sfo");
        assert!(metadata.is_file());
        assert!(!output.join("hello.txt").exists());
        extract().unwrap();
        fs::write(&metadata, b"keep").unwrap();
        assert!(extract().is_err());
        assert_eq!(fs::read(&metadata).unwrap(), b"keep");

        click(&mut app, "Clear selection");
        click(&mut app, "hello.txt");
        let file_output = temp.path().join("game-data");
        let operation = extraction(&app, &file_output).unwrap();
        app.start(operation);
        finish(&mut app);
        assert_eq!(fs::read(file_output.join("hello.txt")).unwrap(), b"hello");
        assert!(!file_output.join("sce_sys").exists());
        click(&mut app, "Done");
        click(&mut app, "Back to package");
        assert!(app.contents.is_none());
        assert_eq!(app.package.as_ref().unwrap().path(), path);
    }

    #[test]
    fn selectable_metadata_survives_an_unreadable_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("partial.pkg");
        let mut bytes = common::update("01.01", "game.txt", b"game");
        let metadata = common::sfo("CUSA00000", "gd", "01.01");
        bytes[0x1a00..0x1a00 + metadata.len()].copy_from_slice(&metadata);
        bytes.pop();
        fs::write(&path, bytes).unwrap();
        let mut app = open_browser(&path);
        let tree = frame(&mut app, Default::default());
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.value()
                .is_some_and(|s| s.contains("Showing package metadata only"))
        }));
        assert!(
            !tree
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("game.txt"))
        );
        click(&mut app, "sce_sys/param.sfo");
        let output = temp.path().join("selected");
        let operation = extraction(&app, &output).unwrap();
        app.start(operation);
        finish(&mut app);
        assert!(matches!(
            app.notice.as_ref().unwrap().output,
            Some(OutputFolder::Directory(_))
        ));
        assert_eq!(
            fs::read(output.join("sce_sys/param.sfo")).unwrap(),
            metadata
        );
        assert_eq!(fs::read_dir(output.join("sce_sys")).unwrap().count(), 1);
        click(&mut app, "Done");
        assert!(app.contents.is_some());
        app.open(path);
        assert!(app.contents.is_none());
        finish(&mut app);
    }

    fn pkg_with_unlistable_metadata() -> Vec<u8> {
        let mut bytes = features::signed_pkg();
        // The unknown entry needs a name from the encrypted entry-name table.
        common::be32(&mut bytes, 0x1000, 0xdeadbeef);
        common::be32(&mut bytes, 0x1000 + 5 * 32 + 8, 1 << 31);
        bytes
    }

    #[test]
    fn game_files_can_be_browsed_and_extracted_when_metadata_cannot_be_listed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, pkg_with_unlistable_metadata()).unwrap();
        let mut app = open_browser(&path);
        let tree = frame(&mut app, Default::default());
        assert!(tree.nodes.iter().any(|(_, node)| {
            node.value()
                .is_some_and(|text| text.contains("Showing game files only"))
        }));
        click(&mut app, "hello.txt");
        let output = temp.path().join("files");
        app.start(extraction(&app, &output).unwrap());
        finish(&mut app);
        assert_eq!(fs::read(output.join("hello.txt")).unwrap(), b"hello");
        assert!(!output.join("sce_sys").exists());
    }

    #[test]
    fn browsing_reports_both_errors_when_neither_layer_can_be_listed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        let mut bytes = pkg_with_unlistable_metadata();
        bytes.pop();
        fs::write(&path, bytes).unwrap();
        let mut app = OrbisApp::new(&egui::Context::default(), Some(path));
        finish(&mut app);
        click(&mut app, "Browse contents…");
        finish(&mut app);
        assert!(app.contents.is_none());
        let details = &app.notice.as_ref().unwrap().details;
        assert!(details.contains("Package metadata:") && details.contains("Game filesystem:"));
    }

    #[test]
    fn overlapping_files_can_be_extracted_from_either_source() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("overlap.pkg");
        fs::write(
            &path,
            common::pkg_with_sce_sys_file("param.sfo", b"game copy"),
        )
        .unwrap();
        let mut app = open_browser(&path);
        let tree = frame(&mut app, Default::default());
        for label in [
            "sce_sys/param.sfo (package metadata)",
            "sce_sys/param.sfo (game filesystem)",
            "sce_sys/",
        ] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, n)| n.label() == Some(label) && n.is_disabled()),
                "{label}"
            );
        }
        for (source, expected) in [
            ("Package metadata", b"NEW".as_slice()),
            ("Game filesystem", b"game copy".as_slice()),
        ] {
            click(&mut app, source);
            let output = temp.path().join(source);
            assert!(
                extraction(&app, &output).is_none(),
                "changing source clears the previous selection"
            );
            click(&mut app, "sce_sys/param.sfo");
            app.start(extraction(&app, &output).unwrap());
            finish(&mut app);
            assert_eq!(
                fs::read(output.join("sce_sys/param.sfo")).unwrap(),
                expected
            );
            click(&mut app, "Done");
        }
    }

    #[test]
    fn cancelling_the_filesystem_listing_does_not_return_metadata_only() {
        use std::sync::atomic::{AtomicBool, Ordering};
        #[derive(Default)]
        struct CancelOnFilesystem(AtomicBool);
        impl orbis_cli::ExtractProgress for CancelOnFilesystem {
            fn phase(&self, phase: &str) {
                if phase == "Reading game filesystem" {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::Relaxed)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("game.pkg");
        fs::write(&path, features::signed_pkg()).unwrap();
        let mut app = OrbisApp::new(&egui::Context::default(), Some(path));
        finish(&mut app);
        let operation = Operation::Browse(app.package.unwrap().source(None));
        let error = operations::run(operation, &CancelOnFilesystem::default()).unwrap_err();
        assert!(error.cancelled);
    }
}
