use super::*;
use crate::worker::Progress;
use orbis_cli::{ExtractProgress, SilentProgress};
use std::{fs, sync::atomic::Ordering};

use crate::{common, features};

impl PackageInfo {
    pub(crate) fn file_weak_ref(&self) -> std::sync::Weak<SelectedPackageFile> {
        Arc::downgrade(&self.file)
    }
}

fn package(root: &Path) -> PathBuf {
    let path = root.join("game.pkg");
    fs::write(&path, common::update("01.01", "new.txt", b"NEW DATA")).unwrap();
    path
}

fn source(path: &Path) -> PackageSource {
    PackageSource::select(path).unwrap()
}

fn browse(path: &Path) -> PackageContents {
    let info = inspect(&source(path)).unwrap();
    let Outcome::Contents(contents) =
        run(Operation::Browse(info.source(None)), &SilentProgress).unwrap()
    else {
        panic!("expected package contents");
    };
    contents
}

fn readable_update(path: &Path) -> UpdatePackage {
    let pkg = orbis_pkg::Pkg::parse(fs::read(path).unwrap()).unwrap();
    UpdatePackage::Readable {
        source: source(path),
        id: *pkg.header().content_id(),
    }
}

fn update_preview(path: &Path, base: &Path, mode: install::InstallMode) -> Box<UpdatePreview> {
    let Outcome::Preview(preview) = run(
        Operation::PreviewUpdate {
            package: readable_update(path),
            base: install::GameTarget::open(base.to_owned()),
            mode,
        },
        &SilentProgress,
    )
    .unwrap() else {
        panic!("expected an update preview");
    };
    preview
}

fn verify_report(
    source: PackageSource,
    metadata_only: bool,
    progress: &impl ExtractProgress,
) -> Box<VerificationReport> {
    let Outcome::Verified(report) = run(
        Operation::Verify {
            source,
            metadata_only,
        },
        progress,
    )
    .unwrap() else {
        panic!()
    };
    report
}

#[test]
fn skipped_readability_makes_a_report_incomplete_even_when_all_hashes_pass() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locked.pkg");
    fs::write(&path, features::signed_pkg_with_metadata(true)).unwrap();
    for metadata_only in [true, false] {
        let report = verify_report(source(&path), metadata_only, &SilentProgress);
        assert_eq!(report.status, "incomplete");
        assert_eq!(report.summary.unavailable, 0);
        assert_eq!(report.summary.failed, 0);
        assert!(report.summary.digests > 0);
        assert!(report.error.is_none());
        let json = serde_json::to_value(&report).unwrap();
        let skipped = json["readability"]["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["path"], "sce_sys/param.sfo");
        assert!(skipped[0]["reason"].as_str().unwrap().contains("slot 2"));
    }
}

#[test]
fn desktop_verification_distinguishes_complete_incomplete_failed_and_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.pkg");
    let bytes = features::signed_pkg();
    fs::write(&path, &bytes).unwrap();
    for metadata_only in [true, false] {
        let report = verify_report(source(&path), metadata_only, &SilentProgress);
        assert_eq!(report.status, "complete");
        assert!(report.summary.digests > 0);
        assert_eq!(report.summary.unavailable, 0);
        assert!(report.readability.as_ref().unwrap().skipped.is_empty());
        assert_eq!(report.metadata_only, metadata_only);
        assert!(!report.authenticity_checked);
    }
    let mut missing = bytes.clone();
    missing[0x100..0x180].fill(0);
    missing[0xfe0..0x1000].fill(0);
    fs::write(&path, missing).unwrap();
    let report = verify_report(source(&path), false, &SilentProgress);
    assert_eq!(report.status, "incomplete");
    assert!(report.summary.unavailable > 0);
    assert!(!report.unavailable_reasons.is_empty());

    let mut corrupt = bytes;
    corrupt[0x1a50] ^= 1;
    fs::write(&path, corrupt).unwrap();
    let report = verify_report(source(&path), false, &SilentProgress);
    assert_eq!(report.status, "failed");
    assert_eq!(report.summary.failed, 1);
    assert!(report.error.as_ref().unwrap().contains("SHA-256 mismatch"));
    let progress = Progress::default();
    progress.cancelled.store(true, Ordering::Relaxed);
    assert_eq!(
        verify_report(source(&path), false, &progress).status,
        "interrupted"
    );
    let selected = source(&path);
    fs::rename(&path, dir.path().join("moved.pkg")).unwrap();
    assert_eq!(
        verify_report(selected, false, &SilentProgress).status,
        "failed"
    );
}

#[test]
fn metadata_verification_excludes_game_data_and_reports_save_without_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("game.pkg");
    let mut bytes = features::signed_pkg();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    let report = verify_report(source(&path), true, &SilentProgress);
    assert_eq!(report.status, "complete");
    assert_eq!(
        verify_report(source(&path), false, &SilentProgress).status,
        "failed"
    );
    assert!(report.save(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let destination = dir.path().join("report.json");
    report.save(&destination).unwrap();
    assert!(report.save(&destination).is_err());
    let json: serde_json::Value = serde_json::from_slice(&fs::read(destination).unwrap()).unwrap();
    assert_eq!(json["status"], "complete");
    assert_eq!(json["metadata_only"], true);
    assert!(json.get("checks").is_none());
}

#[test]
fn passcode_unlocks_inspection_and_extraction_and_wrong_values_never_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locked.pkg");
    fs::write(&path, features::passcoded_pkg(2)).unwrap();
    let Outcome::Inspected(locked) =
        run(Operation::Inspect(source(&path)), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(locked.update.missing_keys, 1);
    let passcode = Passcode::new(
        String::from_utf8(features::PASSCODE.to_vec())
            .unwrap()
            .into(),
    )
    .unwrap();
    assert!(!format!("{passcode:?}").contains("0123456789abcdef"));
    let unlocked_source = locked.source(Some(Arc::new(passcode)));
    let Outcome::Inspected(unlocked) =
        run(Operation::Inspect(unlocked_source.clone()), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(unlocked.update.missing_keys, 0);
    assert_eq!(unlocked.version.as_deref(), Some("01.12"));
    let output = dir.path().join("output");
    let result = run(
        Operation::Extract {
            source: unlocked_source.clone(),
            output: output.clone(),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(matches!(
        result,
        Outcome::Finished {
            incomplete: false,
            ..
        }
    ));
    assert!(output.join("sce_sys/param.sfo").is_file());
    let bad = Passcode::new("x".repeat(32).into()).unwrap();
    let untouched = dir.path().join("bad-output");
    let error = run(
        Operation::Extract {
            source: locked.source(Some(Arc::new(bad))),
            output: untouched.clone(),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap_err();
    assert!(error.details.contains("passcode"));
    assert!(!error.details.contains(&"x".repeat(32)));
    assert!(!untouched.exists());
    let Outcome::Verified(report) = run(
        Operation::Verify {
            source: unlocked_source,
            metadata_only: true,
        },
        &SilentProgress,
    )
    .unwrap() else {
        panic!()
    };
    assert!(report.readability.as_ref().unwrap().skipped.is_empty());
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("0123456789abcdef")
    );
    for bad in ["short".to_owned(), "é".repeat(16), "\n".repeat(32)] {
        assert!(Passcode::new(bad.into()).is_err());
    }
}

fn export_preview(base: &Path, output: &Path, resume: bool) -> Box<install::ExportPreview> {
    let Outcome::ExportPreview(plan) = run(
        Operation::PreviewExport {
            base: install::GameTarget::open(base.into()),
            output: output.into(),
            resume,
        },
        &SilentProgress,
    )
    .unwrap() else {
        panic!()
    };
    plan
}

#[test]
fn resume_confirmation_hashes_sources_and_destination_once() {
    struct DuringConfirmation {
        base: PathBuf,
        scans: std::sync::atomic::AtomicUsize,
        passes: std::sync::atomic::AtomicUsize,
    }
    impl ExtractProgress for DuringConfirmation {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                self.scans.fetch_add(1, Ordering::SeqCst);
            }
            if name == "Hashing export sources" {
                self.passes.fetch_add(1, Ordering::SeqCst);
                let pkg =
                    orbis_pkg::Pkg::parse(common::update("01.12", "base.txt", b"PATCH")).unwrap();
                let error = install::install(&pkg, &self.base, SilentProgress).unwrap_err();
                assert!(error.to_string().contains("holds the lock"));
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let output = dir.path().join("merged");
    let preview = export_preview(&base, &output, true);
    let progress = DuringConfirmation {
        base,
        scans: Default::default(),
        passes: Default::default(),
    };
    let result = run(Operation::Export(preview), &progress).unwrap();
    assert!(matches!(
        result,
        Outcome::ExportVerified { report, .. } if report.complete && report.issues.is_empty()
    ));
    assert_eq!(progress.scans.load(Ordering::SeqCst), 1);
    assert_eq!(progress.passes.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"BASE");
}

#[test]
fn export_previews_resumes_and_verifies_without_a_package_or_source_changes() {
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let pkg = orbis_pkg::Pkg::parse(common::update("01.12", "base.txt", b"UPDATED")).unwrap();
    install::install(&pkg, &base, SilentProgress).unwrap();
    let output = dir.path().join("merged");
    let preview = export_preview(&base, &output, true);
    assert!(!output.exists());
    assert_eq!(preview.plan().update_version.as_deref(), Some("01.12"));
    let required = preview.plan().filesystem.required_free_bytes;
    let result = run(Operation::Export(preview), &SilentProgress).unwrap();
    assert!(matches!(
        result,
        Outcome::ExportVerified { report, .. } if report.complete && report.issues.is_empty()
    ));
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"UPDATED");
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    let original_manifest = fs::read(output.join(".orbis-export.json")).unwrap();
    let preview = export_preview(&base, &output, true);
    assert!(preview.plan().filesystem.required_free_bytes < required);
    assert_eq!(
        fs::read(output.join(".orbis-export.json")).unwrap(),
        original_manifest
    );
    fs::remove_file(output.join("base.txt")).unwrap();
    run(Operation::Export(preview), &SilentProgress).unwrap();
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"UPDATED");
    fs::write(output.join("base.txt"), b"USER CONTENT").unwrap();
    assert!(
        run(
            Operation::PreviewExport {
                base: install::GameTarget::open(base),
                output: output.clone(),
                resume: true
            },
            &SilentProgress
        )
        .is_err()
    );
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"USER CONTENT");
}

#[test]
fn export_rejects_changed_previews_and_cancellation_never_creates_output() {
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let output = dir.path().join("merged");
    let preview = export_preview(&base, &output, false);
    fs::write(base.join("added.txt"), b"new file").unwrap();
    let error = run(Operation::Export(preview), &SilentProgress).unwrap_err();
    assert!(error.details.contains("changed after the preview"));
    assert!(!output.exists());
    let preview = export_preview(&base, &output, false);
    let progress = Progress::default();
    progress.cancelled.store(true, Ordering::Relaxed);
    assert!(
        run(Operation::Export(preview), &progress)
            .unwrap_err()
            .cancelled
    );
    assert!(!output.exists());
}

#[test]
fn cancellation_during_export_verification_preserves_the_copy_and_reports_cancellation() {
    struct CancelVerification(std::sync::atomic::AtomicBool);
    impl ExtractProgress for CancelVerification {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let output = dir.path().join("merged");
    let preview = export_preview(&base, &output, false);
    let error = run(
        Operation::Export(preview),
        &CancelVerification(Default::default()),
    )
    .unwrap_err();
    assert!(error.cancelled);
    assert!(error.details.contains("Export created"));
    assert!(output.join("base.txt").is_file());
    let error = run(
        Operation::VerifyExport(
            install::GameTarget::open(output.clone())
                .bind_export(&SilentProgress)
                .unwrap()
                .export_target()
                .unwrap(),
        ),
        &CancelVerification(Default::default()),
    )
    .unwrap_err();
    assert!(error.cancelled);
    assert!(
        install::verify_directory(&output, SilentProgress)
            .unwrap()
            .issues
            .is_empty()
    );
}

#[test]
fn automatic_export_verification_reports_corrupt_output_without_changing_sources() {
    struct Corrupt(PathBuf);
    impl ExtractProgress for Corrupt {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                fs::write(self.0.join("base.txt"), b"FAIL").unwrap();
            }
        }
    }
    for resume in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = common::base_game(dir.path());
        let output = dir.path().join("merged");
        let preview = export_preview(&base, &output, resume);
        let result = run(Operation::Export(preview), &Corrupt(output.clone()));
        if resume {
            assert!(
                result
                    .unwrap_err()
                    .details
                    .contains("failed verification before completion")
            );
            assert!(
                !install::verify_directory(&output, SilentProgress)
                    .unwrap()
                    .complete
            );
            assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
            continue;
        }
        let Outcome::ExportVerified { report, .. } = result.unwrap() else {
            panic!()
        };
        assert!(report.complete);
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.issues[0].path, "base.txt");
        assert_eq!(report.issues[0].kind, install::DirectoryIssueKind::Changed);
        assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"FAIL");
        assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    }
}

#[test]
fn update_and_export_previews_require_refresh_when_a_plain_game_gains_a_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let base = common::base_game(temp.path());
    let export = temp.path().join("export");
    install::export_merged(&base, &export, SilentProgress).unwrap();
    let manifest = export.join(".orbis-export.json");
    let saved = temp.path().join("saved.json");
    fs::rename(&manifest, &saved).unwrap();
    let Outcome::GameStatus { target, .. } = run(
        Operation::OpenFolder(install::GameTarget::open(export)),
        &SilentProgress,
    )
    .unwrap() else {
        panic!("expected a plain game");
    };
    fs::rename(saved, manifest).unwrap();
    let pkg = package(temp.path());
    let output = temp.path().join("copy");
    let previews = |base: install::GameTarget| {
        [
            Operation::PreviewUpdate {
                package: readable_update(&pkg),
                base: base.clone(),
                mode: install::InstallMode::Separate,
            },
            Operation::PreviewExport {
                base,
                output: output.clone(),
                resume: false,
            },
        ]
    };
    for operation in previews(target.clone()) {
        let error = run(operation, &SilentProgress).unwrap_err();
        assert!(
            error.details.contains("manifest appeared") && error.details.contains("Refresh"),
            "{}",
            error.details
        );
    }
    assert!(!temp.path().join(".export.orbis-install").exists());
    assert!(!output.exists());

    let Outcome::ExportOpened(fresh) = run(Operation::OpenFolder(target), &SilentProgress).unwrap()
    else {
        panic!("refresh should discover the manifest");
    };
    for operation in previews(fresh.game_target()) {
        run(operation, &SilentProgress).unwrap();
    }
}

#[test]
fn preview_errors_for_a_damaged_export_explain_how_to_retry() {
    let temp = tempfile::tempdir().unwrap();
    let base = common::base_game(temp.path());
    let folder = temp.path().join("export");
    install::export_merged(&base, &folder, SilentProgress).unwrap();
    let manifest = folder.join(".orbis-export.json");
    let original = fs::read(&manifest).unwrap();
    let pkg = package(temp.path());
    let previews = || {
        [
            Operation::PreviewUpdate {
                package: readable_update(&pkg),
                base: install::GameTarget::open(folder.clone()),
                mode: install::InstallMode::Separate,
            },
            Operation::PreviewExport {
                base: install::GameTarget::open(folder.clone()),
                output: temp.path().join("copy"),
                resume: true,
            },
        ]
    };
    fs::write(&manifest, b"{").unwrap();
    for preview in previews() {
        let error = run(preview, &SilentProgress).unwrap_err();
        for detail in [".orbis-export.json", "check again", "EOF"] {
            assert!(error.details.contains(detail), "{}", error.details);
        }
    }
    fs::write(manifest, original).unwrap();
    for preview in previews() {
        run(preview, &SilentProgress).unwrap();
    }
}

#[test]
fn cancelling_while_reading_an_export_manifest_stops_folder_discovery() {
    use std::sync::atomic::AtomicU64;
    #[derive(Default)]
    struct CancelAfterRead(AtomicU64);
    impl ExtractProgress for CancelAfterRead {
        fn bytes_processed(&self, bytes: u64) {
            self.0.fetch_add(bytes, Ordering::Relaxed);
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed) > 0
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = common::base_game(temp.path());
    let folder = temp.path().join("export");
    install::export_merged(&base, &folder, SilentProgress).unwrap();
    let manifest = folder.join(".orbis-export.json");
    let mut data = fs::read(&manifest).unwrap();
    data.resize(1024 * 1024, b' ');
    fs::write(manifest, &data).unwrap();
    let progress = CancelAfterRead::default();
    let error = run(
        Operation::OpenFolder(install::GameTarget::open(folder)),
        &progress,
    )
    .unwrap_err();
    assert!(error.cancelled, "{error:?}");
    assert!(progress.0.load(Ordering::Relaxed) < data.len() as u64);
}

#[test]
fn opening_an_export_reads_only_the_manifest_and_verification_detects_its_replacement() {
    struct ChangeManifest(PathBuf);
    impl ExtractProgress for ChangeManifest {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                let mut data: serde_json::Value =
                    serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap();
                data["complete"] = false.into();
                fs::write(&self.0, serde_json::to_vec(&data).unwrap()).unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = common::base_game(temp.path());
    let output = temp.path().join("export");
    install::export_merged(&base, &output, SilentProgress).unwrap();
    let progress = ChangeManifest(output.join(".orbis-export.json"));
    let opened = run(
        Operation::OpenFolder(install::GameTarget::open(output.clone())),
        &progress,
    )
    .unwrap();
    let Outcome::ExportOpened(info) = opened else {
        panic!("expected an export")
    };
    assert!(info.opened().summary().unwrap().complete);
    let error = run(Operation::VerifyExport(info), &progress).unwrap_err();
    assert!(error.details.contains("export manifest changed"));
}

#[cfg(unix)]
#[test]
fn automatic_export_verification_rejects_a_directory_replaced_while_copying() {
    struct Replace {
        trigger: &'static str,
        output: PathBuf,
        moved: PathBuf,
        replacement: PathBuf,
    }
    impl ExtractProgress for Replace {
        fn phase(&self, name: &str) {
            if name == self.trigger {
                fs::rename(&self.output, &self.moved).unwrap();
                fs::rename(&self.replacement, &self.output).unwrap();
            }
        }
    }
    // Replacing during resume copy stops before marking the moved export complete.
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let progress = Replace {
        trigger: "Resuming merged export",
        output: dir.path().join("merged"),
        moved: dir.path().join("moved"),
        replacement: dir.path().join("replacement"),
    };
    fs::write(base.join("base.txt"), b"EVIL").unwrap();
    install::export_merged(&base, &progress.replacement, SilentProgress).unwrap();
    fs::write(base.join("base.txt"), b"BASE").unwrap();
    let preview = export_preview(&base, &progress.output, true);
    let error = run(Operation::Export(preview), &progress).unwrap_err();
    assert!(error.details.contains("export destination changed"));
    assert!(
        !install::verify_directory(&progress.moved, SilentProgress)
            .unwrap()
            .complete
    );
    assert_eq!(fs::read(progress.moved.join("base.txt")).unwrap(), b"BASE");
    assert_eq!(fs::read(progress.output.join("base.txt")).unwrap(), b"EVIL");
    assert!(
        install::verify_directory(&progress.output, SilentProgress)
            .unwrap()
            .issues
            .is_empty()
    );
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");

    // Replacing during the final scan must also leave the moved export incomplete.
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let progress = Replace {
        trigger: "Verifying exported files",
        output: dir.path().join("merged"),
        moved: dir.path().join("moved"),
        replacement: dir.path().join("replacement"),
    };
    fs::write(base.join("base.txt"), b"EVIL").unwrap();
    install::export_merged(&base, &progress.replacement, SilentProgress).unwrap();
    fs::write(base.join("base.txt"), b"BASE").unwrap();
    let preview = export_preview(&base, &progress.output, true);
    let error = run(Operation::Export(preview), &progress).unwrap_err();
    assert!(
        !install::verify_directory(&progress.moved, SilentProgress)
            .unwrap()
            .complete
    );
    assert!(error.details.contains("export destination changed"));
    assert_eq!(fs::read(progress.moved.join("base.txt")).unwrap(), b"BASE");
    assert_eq!(fs::read(progress.output.join("base.txt")).unwrap(), b"EVIL");
}

#[test]
fn extraction_preserves_another_games_sfo_without_offering_to_open_it() {
    let temp = tempfile::tempdir().unwrap();
    let output = common::base_game(temp.path());
    let mut bytes = common::pkg(common::pfs("extra.txt", b"extra", false));
    common::be32(&mut bytes, 0x10, 2); // No PARAM.SFO in this PKG.
    bytes[0x63] = b'1'; // Same title ID, different content ID from the existing game.
    let path = temp.path().join("extra.pkg");
    fs::write(&path, bytes).unwrap();
    let result = run(
        Operation::Extract {
            source: source(&path),
            output: output.clone(),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(
        matches!(result, Outcome::Finished { output: OutputFolder::Directory(path), incomplete: false, .. } if path == output)
    );
    assert_eq!(fs::read(output.join("extra.txt")).unwrap(), b"extra");
    assert_eq!(
        fs::read(output.join("sce_sys/param.sfo")).unwrap(),
        common::sfo("CUSA00000", "gd", "01.00")
    );
}

#[test]
fn selecting_a_shared_folder_extracts_its_metadata_and_game_files() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("game.pkg");
    fs::write(
        &path,
        common::pkg_with_sce_sys_file("payload.txt", b"payload"),
    )
    .unwrap();
    let contents = browse(&path);
    assert_eq!(
        contents
            .items
            .iter()
            .filter(|i| i.path == "sce_sys")
            .count(),
        1
    );
    let output = temp.path().join("files");
    let selection = ["sce_sys".to_owned()].into();
    run(
        contents
            .extract_selected(ExtractionScope::All, &selection, output.clone())
            .unwrap(),
        &SilentProgress,
    )
    .unwrap();
    assert_eq!(fs::read(output.join("sce_sys/param.sfo")).unwrap(), b"NEW");
    assert_eq!(
        fs::read(output.join("sce_sys/payload.txt")).unwrap(),
        b"payload"
    );
}

#[test]
fn selected_extraction_rejects_a_replacement_with_the_same_name_size_and_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("game.pkg");
    fs::write(&path, common::pkg(common::pfs("asset", b"old", false))).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let selection = ["asset".to_owned()].into();
    let output = dir.path().join("out");
    let extract = |contents: &PackageContents| {
        run(
            contents
                .extract_selected(ExtractionScope::All, &selection, output.clone())
                .unwrap(),
            &SilentProgress,
        )
    };

    let listing = browse(&path);
    fs::rename(&path, dir.path().join("old.pkg")).unwrap();
    fs::write(&path, common::pkg(common::pfs("asset", b"new", false))).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let error = extract(&listing).unwrap_err();
    assert!(error.details.contains("selected PKG changed"), "{error:?}");
    assert!(!output.exists());
    extract(&browse(&path)).unwrap();
    assert_eq!(fs::read(output.join("asset")).unwrap(), b"new");
}

#[test]
fn complete_extraction_recognizes_a_base_sfo_from_the_inner_filesystem() {
    let temp = tempfile::tempdir().unwrap();
    let metadata = common::sfo("CUSA00000", "gd", "01.00");
    let mut bytes = common::pkg_with_sce_sys_file("param.sfo", &metadata);
    common::be32(&mut bytes, 0x10, 2); // Keep the two key entries, omit the outer PARAM.SFO.
    let path = temp.path().join("base.pkg");
    fs::write(&path, bytes).unwrap();
    let output = temp.path().join("game");
    let result = run(
        Operation::Extract {
            source: source(&path),
            output: output.clone(),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(
        matches!(result, Outcome::Finished { output: OutputFolder::ExtractedGame(path), incomplete: false, .. } if path == output)
    );
    assert_eq!(
        fs::read(output.join("sce_sys/param.sfo")).unwrap(),
        metadata
    );
}

#[test]
fn inspects_then_extracts_real_package_without_a_cli() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path());
    let Outcome::Inspected(info) = run(Operation::Inspect(source(&path)), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(info.title_id, "CUSA00000");
    assert_eq!(info.version.as_deref(), Some("01.01"));
    assert_eq!(info.region, Some("North America"));
    assert_eq!(
        info.content_id.as_str(),
        "UP0000-CUSA00000_00-0000000000000000"
    );
    assert_eq!(info.metadata_entries, 3);
    assert_eq!(info.update.missing_keys, 0);
    assert!(info.required_system.is_none());
    assert!(info.artwork.is_none());
    assert!(info.update.readiness.has_update_metadata());
    let output = dir.path().join("output");
    let result = run(
        Operation::Extract {
            source: source(&path),
            output: output.clone(),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(matches!(
        result,
        Outcome::Finished {
            output: OutputFolder::Directory(_),
            incomplete: false,
            ..
        }
    ));
    assert_eq!(fs::read(output.join("new.txt")).unwrap(), b"NEW DATA");
    assert!(output.join("sce_sys/param.sfo").is_file());
}

#[test]
fn resume_reuses_matching_files_and_preserves_conflicting_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path());
    let output = dir.path().join("output");
    let extract = |resume| {
        run(
            Operation::Extract {
                source: source(&path),
                output: output.clone(),
                resume,
            },
            &SilentProgress,
        )
    };
    extract(false).unwrap();
    extract(true).unwrap();
    fs::write(output.join("new.txt"), b"keep this").unwrap();
    assert!(extract(false).is_err());
    assert!(extract(true).is_err());
    assert_eq!(fs::read(output.join("new.txt")).unwrap(), b"keep this");
}

#[test]
fn previews_and_installs_updates_without_changing_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let path = package(dir.path());
    let preview = update_preview(&path, &base, install::InstallMode::Separate);
    assert_eq!(preview.plan.current_version, "01.00");
    assert!(!preview.plan.destination.exists());
    let result = run(Operation::InstallUpdate(preview), &SilentProgress).unwrap();
    let Outcome::UpdateInstalled { target, plan } = result else {
        panic!()
    };
    assert_eq!(
        fs::read(plan.destination.join("new.txt")).unwrap(),
        b"NEW DATA"
    );
    assert_eq!(target.path(), base.canonicalize().unwrap());
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    assert!(!base.join("new.txt").exists());
}

#[test]
fn an_export_manifest_appearing_after_update_preview_blocks_state_creation() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::base_game(&dir.path().join("source"));
    let base = dir.path().join("game");
    install::export_merged(&source, &base, SilentProgress).unwrap();
    let manifest = base.join(".orbis-export.json");
    let mut inventory: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["complete"] = false.into();
    let saved = dir.path().join("incomplete.json");
    fs::write(&saved, serde_json::to_vec(&inventory).unwrap()).unwrap();
    fs::remove_file(&manifest).unwrap();
    let path = package(dir.path());

    let preview = update_preview(&path, &base, install::InstallMode::Separate);
    fs::copy(&saved, &manifest).unwrap();
    let error = run(Operation::InstallUpdate(preview), &SilentProgress).unwrap_err();
    assert!(
        error.details.contains("export manifest"),
        "{}",
        error.details
    );
    assert!(!dir.path().join(".game.orbis-install").exists());
}

#[cfg(unix)]
#[test]
fn reexport_after_update_uses_the_installed_game_when_its_symlink_moves() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let source = common::base_game(dir.path());
    let selected = dir.path().join("selected");
    let other = dir.path().join("other");
    install::export_merged(&source, &selected, SilentProgress).unwrap();
    fs::write(source.join("base.txt"), b"OTHER").unwrap();
    install::export_merged(&source, &other, SilentProgress).unwrap();
    let link = dir.path().join("current-game");
    symlink(&selected, &link).unwrap();
    let preview = update_preview(&package(dir.path()), &link, install::InstallMode::Separate);
    let Outcome::UpdateInstalled { target, .. } =
        run(Operation::InstallUpdate(preview), &SilentProgress).unwrap()
    else {
        panic!("expected an installed update");
    };
    fs::remove_file(&link).unwrap();
    symlink(&other, &link).unwrap();

    let copy = dir.path().join("copy");
    let preview =
        install::ExportPreview::from_target(target, &copy, false, SilentProgress).unwrap();
    let report = preview
        .export(SilentProgress)
        .unwrap()
        .verify(SilentProgress)
        .unwrap();
    assert!(report.complete && report.issues.is_empty());
    assert_eq!(fs::read(copy.join("base.txt")).unwrap(), b"BASE");
    assert_eq!(fs::read(copy.join("new.txt")).unwrap(), b"NEW DATA");
}

#[test]
fn refuses_a_changed_update_after_preview() {
    for mode in [install::InstallMode::Separate, install::InstallMode::Merge] {
        let dir = tempfile::tempdir().unwrap();
        let base = common::base_game(dir.path());
        let path = package(dir.path());
        let preview = update_preview(&path, &base, mode);

        // Preserve the file identity and timestamp to exercise the installer's
        // own final check even when the source handle still matches.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, common::update("01.02", "new.txt", b"NEW DATA")).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let failure = run(Operation::InstallUpdate(preview), &SilentProgress).unwrap_err();
        assert!(failure.details.contains("changed after the preview"));
        assert!(!base.join("new.txt").exists());
        assert!(!dir.path().join("CUSA00000-UPDATE").exists());
        assert!(install::merge_status(&base).unwrap().is_none());
    }
}

#[test]
fn confirmed_install_scans_once_while_holding_the_write_lock() {
    use std::sync::atomic::AtomicUsize;

    struct ObserveScan {
        phase: &'static str,
        base: PathBuf,
        scans: AtomicUsize,
        manifest_reads: AtomicUsize,
    }
    impl ExtractProgress for ObserveScan {
        fn phase(&self, name: &str) {
            if name == "Reading export manifest" {
                self.manifest_reads.fetch_add(1, Ordering::Relaxed);
            }
            if name == self.phase {
                // A status reader can share a preview lock, but cannot read during installation.
                let error = install::merge_status(&self.base).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("another installation operation holds the lock")
                );
                self.scans.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // The selected export is read at preflight and journal publication. The plain base has no manifest.
    for (mode, phase, expected_manifest_reads) in [
        (
            install::InstallMode::Separate,
            "Checking installed update",
            2,
        ),
        (install::InstallMode::Merge, "Checking game paths", 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = common::base_game(dir.path());
        let base = if mode == install::InstallMode::Separate {
            let base = dir.path().join("export");
            install::export_merged(&source, &base, SilentProgress).unwrap();
            let previous = orbis_pkg::Pkg::new(common::update("01.01", "old.txt", b"OLD")).unwrap();
            install::install(&previous, &base, SilentProgress).unwrap();
            base
        } else {
            source
        };
        let path = dir.path().join("next.pkg");
        fs::write(&path, common::update("01.02", "new.txt", b"NEW")).unwrap();
        let mut preview = update_preview(&path, &base, mode);
        preview.plan.available_bytes = 0; // Space can be freed between preview and confirmation.
        let progress = ObserveScan {
            phase,
            base: base.clone(),
            scans: AtomicUsize::new(0),
            manifest_reads: AtomicUsize::new(0),
        };
        run(Operation::InstallUpdate(preview), &progress).unwrap();
        assert_eq!(progress.scans.load(Ordering::Relaxed), 1);
        assert_eq!(
            progress.manifest_reads.load(Ordering::Relaxed),
            expected_manifest_reads
        );
    }
}

#[test]
fn incomplete_extraction_is_not_reported_as_success() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    // Encrypt the metadata entry with an unavailable key slot. The inner PFS
    // remains readable, so this must produce a partial result, not full success.
    common::be32(&mut bytes, 0x1048, 0x8000_0000);
    fs::write(&path, bytes).unwrap();
    let Outcome::Inspected(info) = run(Operation::Inspect(source(&path)), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(info.update.missing_keys, 1);
    assert!(!info.warnings.is_empty());
    let result = run(
        Operation::Extract {
            source: source(&path),
            output: dir.path().join("output"),
            resume: false,
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(matches!(
        result,
        Outcome::Finished {
            output: OutputFolder::Directory(_),
            incomplete: true,
            ..
        }
    ));
}

#[test]
fn cancellation_creates_no_output_and_is_distinct_from_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path());
    let output = dir.path().join("output");
    let progress = Progress::default();
    progress.cancelled.store(true, Ordering::Relaxed);
    let error = run(
        Operation::Extract {
            source: source(&path),
            output: output.clone(),
            resume: false,
        },
        &progress,
    )
    .unwrap_err();
    assert!(error.cancelled);
    assert!(!output.exists());
}

#[test]
fn invalid_inputs_and_unsafe_folder_names_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.pkg");
    fs::write(&path, b"not a PS4 package").unwrap();
    assert!(run(Operation::Inspect(source(&path)), &SilentProgress).is_err());
    assert!(
        run(
            Operation::OpenPackage(dir.path().to_owned()),
            &SilentProgress
        )
        .is_err()
    );
    for name in [
        "",
        "../base",
        "/tmp",
        "..",
        "C:\\games",
        "CON",
        "LPT1",
        "a/b",
        "a\\b",
    ] {
        assert!(!folder_name_valid(name));
    }
    assert!(folder_name_valid("CUSA00000-update_01"));
}

#[test]
fn progress_is_bounded_and_tracks_the_library_callback_order() {
    let progress = Progress::default();
    progress.bytes_total(100);
    progress.bytes_processed(80);
    progress.phase("Checking");
    assert_eq!(progress.processed.load(Ordering::Relaxed), 80);
    assert_eq!(progress.total.load(Ordering::Relaxed), 100);
    progress.bytes_total(200);
    assert_eq!(progress.processed.load(Ordering::Relaxed), 0);
    assert_eq!(progress.total.load(Ordering::Relaxed), 200);
    for _ in 0..1_000 {
        progress.warning("Skipped entry");
    }
    let snapshot = progress.snapshot();
    assert_eq!(snapshot.warning_count, 1_000);
    assert_eq!(snapshot.warnings.len(), 100);
}

#[test]
fn inspection_reads_display_metadata_and_optional_artwork() {
    // Independent SFO encoding with strings and a packed firmware integer.
    let fields: [(&str, u16, &[u8]); 5] = [
        ("TITLE", 0x204, b"A friendly application\0"),
        ("CATEGORY", 0x204, b"gde\0"),
        ("APP_VER", 0x204, b"01.23\0"),
        ("VERSION", 0x204, b"01.00\0"),
        ("SYSTEM_VER", 0x404, &0x0950_0000_u32.to_le_bytes()),
    ];
    let mut sfo = vec![0_u8; 20 + 16 * fields.len()];
    sfo[..4].copy_from_slice(b"\0PSF");
    common::le32(&mut sfo, 4, 0x101);
    common::le32(&mut sfo, 8, (20 + 16 * fields.len()) as u32);
    common::le32(&mut sfo, 16, fields.len() as u32);
    let mut values = Vec::new();
    let mut key_offset = 0_u16;
    for (index, (key, kind, value)) in fields.into_iter().enumerate() {
        let entry = 20 + index * 16;
        sfo[entry..entry + 2].copy_from_slice(&key_offset.to_le_bytes());
        sfo[entry + 2..entry + 4].copy_from_slice(&kind.to_le_bytes());
        common::le32(&mut sfo, entry + 4, value.len() as u32);
        common::le32(&mut sfo, entry + 8, value.len().div_ceil(4) as u32 * 4);
        common::le32(&mut sfo, entry + 12, values.len() as u32);
        values.extend_from_slice(value);
        values.resize(values.len().div_ceil(4) * 4, 0);
        sfo.extend(key.bytes().chain([0]));
        key_offset += key.len() as u16 + 1;
    }
    sfo.resize(sfo.len().div_ceil(4) * 4, 0);
    let data_offset = sfo.len() as u32;
    common::le32(&mut sfo, 12, data_offset);
    sfo.extend(values);
    let icon = png(320, 160);
    let mut bytes = common::pkg(common::pfs("hello.txt", b"hello", false));
    assert!(sfo.len() < 0x600);
    bytes[0x1a00..0x1a00 + sfo.len()].copy_from_slice(&sfo);
    common::be32(&mut bytes, 0x1054, sfo.len() as u32);
    common::be32(&mut bytes, 0x10, 4);
    common::be32(&mut bytes, 0x1060, 0x1200); // ICON0.PNG
    let icon_offset = bytes.len() as u32;
    common::be32(&mut bytes, 0x1070, icon_offset);
    common::be32(&mut bytes, 0x1074, icon.len() as u32);
    bytes.extend(icon);
    let size = bytes.len() as u64;
    common::be64(&mut bytes, 0x430, size);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.pkg");
    fs::write(&path, bytes).unwrap();
    let Outcome::Inspected(info) = run(Operation::Inspect(source(&path)), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(info.title, "A friendly application");
    assert_eq!(info.kind, "Application");
    assert_eq!(info.version.as_deref(), Some("01.23"));
    assert_eq!(info.package_version.as_deref(), Some("01.00"));
    assert_eq!(info.required_system.as_deref(), Some("9.50"));
    assert_eq!(info.artwork.unwrap().size, [160, 80]);
    assert_eq!(content_region("XX"), None);
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut output = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(width, height, image::Rgba([42, 100, 180, 255]))
        .write_to(&mut output, image::ImageFormat::Png)
        .unwrap();
    output.into_inner()
}

#[test]
fn optional_artwork_rejects_corrupt_or_excessive_images() {
    assert!(decode_artwork(b"not a PNG").is_none());
    assert!(decode_artwork(&png(1025, 1)).is_none());
    assert!(decode_artwork(&png(1, 1025)).is_none());
    assert!(decode_artwork(&vec![0; 4 * 1024 * 1024 + 1]).is_none());
}

#[test]
fn merge_preview_install_and_restore_work_without_the_original_package() {
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let original_sfo = fs::read(base.join("sce_sys/param.sfo")).unwrap();
    let path = package(dir.path());
    let preview = update_preview(&path, &base, install::InstallMode::Merge);
    assert_eq!(preview.plan.mode, install::InstallMode::Merge);
    assert_eq!(preview.plan.destination, fs::canonicalize(&base).unwrap());
    let Outcome::UpdateInstalled { target, .. } =
        run(Operation::InstallUpdate(preview), &SilentProgress).unwrap()
    else {
        panic!()
    };
    assert_eq!(
        fs::read(target.path().join("new.txt")).unwrap(),
        b"NEW DATA"
    );
    fs::remove_file(&path).unwrap();
    let Outcome::GameStatus { status, .. } = run(
        Operation::CheckGame {
            target: install::GameTarget::open(base.clone()),
        },
        &SilentProgress,
    )
    .unwrap() else {
        panic!("expected a game folder report")
    };
    assert_eq!(status.mode, install::InstallMode::Merge);
    assert_eq!(status.base_version, "01.00");
    assert_eq!(status.active_version.as_deref(), Some("01.01"));
    assert!(matches!(
        run(
            Operation::RestoreBase {
                target: install::GameTarget::open(base.clone())
            },
            &SilentProgress
        )
        .unwrap(),
        Outcome::GameChanged { .. }
    ));
    assert_eq!(
        fs::read(base.join("sce_sys/param.sfo")).unwrap(),
        original_sfo
    );
    assert!(!base.join("new.txt").exists());
    assert!(
        run(
            Operation::RestoreBase {
                target: install::GameTarget::open(base)
            },
            &SilentProgress
        )
        .is_err()
    );
}

#[test]
fn checking_an_existing_merge_needs_no_package_and_offers_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let base = common::base_game(dir.path());
    let pkg = orbis_pkg::Pkg::new(common::update("01.01", "new.txt", b"DATA")).unwrap();
    install::install_with_mode(&pkg, &base, install::InstallMode::Merge, SilentProgress).unwrap();
    // A restore marker persisted just before the process stopped.
    fs::write(
        dir.path()
            .join(".CUSA00000.orbis-install/merge/pending.json"),
        b"\"restore\"",
    )
    .unwrap();
    let path = package(dir.path());
    let selected = source(&path);
    fs::rename(&path, dir.path().join("moved.pkg")).unwrap();
    let Outcome::GameStatus { status, .. } = run(
        Operation::PreviewUpdate {
            package: UpdatePackage::Readable {
                source: selected,
                id: *pkg.header().content_id(),
            },
            base: install::GameTarget::open(base.clone()),
            mode: install::InstallMode::Separate,
        },
        &SilentProgress,
    )
    .unwrap() else {
        panic!()
    };
    assert!(status.pending_recovery);
    run(
        Operation::RecoverBase {
            target: install::GameTarget::open(base.clone()),
        },
        &SilentProgress,
    )
    .unwrap();
    assert!(!base.join("new.txt").exists());
}
