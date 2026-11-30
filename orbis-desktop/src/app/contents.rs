use super::{Operation, egui, human_size};
use crate::{operations::PackageContents, theme};
use std::collections::BTreeSet;

pub(super) struct ContentsBrowser {
    contents: PackageContents,
    query: String,
    matches: Vec<usize>,
    // Only explicit selections. A selected folder covers all its descendants, even when filtered.
    selected: BTreeSet<String>,
}

impl ContentsBrowser {
    pub(super) fn new(contents: PackageContents) -> Self {
        Self {
            matches: (0..contents.items.len()).collect(),
            contents,
            query: String::new(),
            selected: BTreeSet::new(),
        }
    }

    fn filter(&mut self) {
        let query = self.query.trim().to_lowercase();
        self.matches.clear();
        self.matches.extend(
            self.contents
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    (query.is_empty() || item.path.to_lowercase().contains(&query)).then_some(i)
                }),
        );
    }

    fn set_selected(&mut self, index: usize, checked: bool) {
        let item = &self.contents.items[index];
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
        self.contents.extract_selected(&self.selected, output?)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) -> bool {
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
            return true;
        }
        super::view::path_label(ui, self.contents.source.path(), "");
        if let Some(error) = &self.contents.filesystem_error {
            super::view::warning(
                ui,
                "Game filesystem unavailable. Showing package metadata only.",
            );
            egui::CollapsingHeader::new("Filesystem error").show(ui, |ui| {
                ui.label(error);
            });
        }
        let changed = ui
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
            ui.label(if self.contents.items.is_empty() {
                "This package has no listed paths."
            } else {
                "No matching paths."
            });
            return false;
        }
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if changed {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let height = ui.spacing().interact_size.y;
        scroll.show_rows(ui, height, self.matches.len(), |ui, range| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            for row in range {
                let index = self.matches[row];
                let item = &self.contents.items[index];
                let inherited = item
                    .path
                    .match_indices('/')
                    .any(|(end, _)| self.selected.contains(&item.path[..end]));
                let mut checked = inherited || self.selected.contains(&item.path);
                let label = match item.bytes {
                    Some(_) => item.path.clone(),
                    None => format!("{}/", item.path),
                };
                let toggled = ui
                    .horizontal(|ui| {
                        let width = (ui.available_width() - 90.0).max(0.0);
                        let changed = ui
                            .allocate_ui_with_layout(
                                egui::vec2(width, height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add_enabled(
                                        !inherited,
                                        egui::Checkbox::new(&mut checked, label),
                                    )
                                    .on_hover_text(&item.path)
                                    .on_disabled_hover_text("Included with the selected folder")
                                    .changed()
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
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{
            OrbisApp,
            tests::{click, finish, frame},
        },
        common, features,
        operations::{self, Outcome, OutputFolder, PackageSource},
    };
    use orbis_cli::SilentProgress;
    use std::{fs, path::Path};

    fn extraction(app: &OrbisApp, output: &Path) -> Option<Operation> {
        let browser = app.contents.as_ref().unwrap();
        browser
            .contents
            .extract_selected(&browser.selected, output.to_owned())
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
        assert_eq!(browser.contents.items[browser.matches[0]].bytes, Some(5));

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
        assert_eq!(app.package.as_ref().unwrap().path, path);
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
        let error = operations::run(
            Operation::Browse(PackageSource::new(path, None)),
            &CancelOnFilesystem::default(),
        )
        .unwrap_err();
        assert!(error.cancelled);
    }
}
