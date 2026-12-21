use super::*;
use crate::{SilentProgress, install, test_support::*};
use orbis_pkg::Pkg;
use std::{
    fs,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

fn install_update(base: &Path, name: &str, bytes: &[u8]) {
    install::install(
        &Pkg::new(update("01.09", name, bytes)).unwrap(),
        base,
        SilentProgress,
    )
    .unwrap();
}

fn active(base: &Path) -> PathBuf {
    base.with_file_name("CUSA00000-UPDATE")
}

fn no_staging(parent: &Path) {
    assert!(!fs::read_dir(parent).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".orbis-export-")
    }));
}

#[test]
fn malformed_export_json_preserves_the_parse_error_for_verification_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    fs::write(output.join(super::super::directory::MANIFEST), b"{").unwrap();
    for error in [
        install::verify_directory(&output, SilentProgress).unwrap_err(),
        resume_export(&base, &output, SilentProgress).unwrap_err(),
    ] {
        assert!(matches!(error, install::InstallError::State { source } if source.is_eof()));
    }
}

enum ManifestReadAction<'a> {
    Cancel,
    Replace(&'a (dyn Fn() + Send + Sync)),
}

struct DuringManifestRead<'a> {
    after: &'static str,
    action: ManifestReadAction<'a>,
    armed: AtomicBool,
    reading: AtomicBool,
    bytes: std::sync::atomic::AtomicU64,
}

impl<'a> DuringManifestRead<'a> {
    fn new(after: &'static str, action: ManifestReadAction<'a>) -> Self {
        Self {
            after,
            action,
            armed: false.into(),
            reading: false.into(),
            bytes: 0.into(),
        }
    }
}

impl ExtractProgress for DuringManifestRead<'_> {
    fn phase(&self, name: &str) {
        if name == self.after {
            self.armed.store(true, Ordering::Relaxed);
        }
        self.reading.store(
            name == "Reading export manifest" && self.armed.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    fn bytes_processed(&self, bytes: u64) {
        if !self.reading.load(Ordering::Relaxed) || bytes == 0 {
            return;
        }
        let previous = self.bytes.fetch_add(bytes, Ordering::Relaxed);
        if previous == 0
            && let ManifestReadAction::Replace(replace) = self.action
        {
            replace();
        }
    }

    fn is_cancelled(&self) -> bool {
        matches!(self.action, ManifestReadAction::Cancel) && self.bytes.load(Ordering::Relaxed) > 0
    }
}

// Trailing JSON whitespace makes the manifest span multiple read chunks.
fn pad_export_manifest(folder: &Path) -> u64 {
    let manifest = folder.join(install::directory::MANIFEST);
    let mut data = fs::read(&manifest).unwrap();
    data.resize(256 * 1024, b' ');
    fs::write(manifest, &data).unwrap();
    data.len() as u64
}

fn export_test_directory(local: &Path) -> tempfile::TempDir {
    let volume = std::env::var_os("ORBIS_TEST_EXPORT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| local.to_owned());
    tempfile::tempdir_in(volume).unwrap()
}

#[test]
fn recreated_export_requires_a_fresh_selection_on_configured_external_filesystem() {
    let local = tempfile::tempdir().unwrap();
    let work = export_test_directory(local.path());
    let selected = work.path().join("game");
    let base = base_game(local.path());
    let restore_copy = || resume_export(&base, &selected, SilentProgress).unwrap();
    restore_copy();
    let manifest_path = selected.join(install::directory::MANIFEST);
    let original_manifest = fs::read(&manifest_path).unwrap();
    let target = GameTarget::open(selected.clone())
        .bind_export(&SilentProgress)
        .unwrap();
    let pkg = Pkg::new(update("01.09", "base.txt", b"PATCH")).unwrap();
    let plan = install::plan(&pkg, &selected).unwrap();

    // A delete-pending directory on Windows may keep its old name until the
    // last handle closes. Move it aside first so the displayed name is free.
    let removed = work.path().join("removed-original");
    fs::rename(&selected, &removed).unwrap();
    fs::remove_dir_all(removed).unwrap();
    restore_copy();
    assert_eq!(fs::read(manifest_path).unwrap(), original_manifest);

    let error = target
        .apply_update(&pkg, &plan, SilentProgress)
        .unwrap_err();
    assert!(error.to_string().contains("Refresh"), "{error}");
    assert!(!work.path().join(".game.orbis-install").exists());
    assert!(!work.path().join("game-UPDATE").exists());
    let fresh = target.rediscover_export(&SilentProgress).unwrap();
    let report = fresh
        .export_target()
        .unwrap()
        .verify(SilentProgress)
        .unwrap();
    assert!(report.complete && report.issues.is_empty());
}

#[test]
fn cancellation_in_the_activation_manifest_preserves_the_update_and_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    let size = pad_export_manifest(&output);
    install_update(&output, "base.txt", b"FIRST");
    let second = Pkg::new(update("01.10", "base.txt", b"SECOND")).unwrap();
    install::install(&second, &output, SilentProgress).unwrap();
    let target = GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap());
    let third = Pkg::new(update("01.11", "base.txt", b"THIRD")).unwrap();
    let plan = install::plan(&third, &output).unwrap();
    let progress = DuringManifestRead::new("Activating update", ManifestReadAction::Cancel);

    let error = target.apply_update(&third, &plan, &progress).unwrap_err();
    assert!(matches!(
        error,
        install::InstallError::Extract {
            source: ExtractError::Cancelled
        }
    ));
    assert!((1..size).contains(&progress.bytes.load(Ordering::Relaxed)));
    let status = install::status(&output, SilentProgress).unwrap();
    assert!(!status.pending_recovery && status.issues.is_empty());
    assert_eq!(status.active_version.as_deref(), Some("01.10"));
    assert_eq!(status.rollback_version.as_deref(), Some("01.09"));
    let active_file = temp.path().join("export-UPDATE/base.txt");
    assert_eq!(fs::read(&active_file).unwrap(), b"SECOND");
    install::rollback(&output).unwrap();
    assert_eq!(fs::read(active_file).unwrap(), b"FIRST");
}

#[test]
fn cancellation_in_the_final_manifest_stops_every_export_verifier() {
    fn check(
        size: u64,
        verify: impl FnOnce(&DuringManifestRead) -> install::Result<install::DirectoryReport>,
    ) {
        let progress =
            DuringManifestRead::new("Verifying exported files", ManifestReadAction::Cancel);
        let error = verify(&progress).unwrap_err();
        assert!(matches!(
            error,
            install::InstallError::Extract {
                source: ExtractError::Cancelled
            }
        ));
        assert!((1..size).contains(&progress.bytes.load(Ordering::Relaxed)));
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    let receipt = export_for_verification(&base, &output, false, SilentProgress).unwrap();
    let size = pad_export_manifest(&output);
    let mut opened = install::inspect_export(&output).unwrap().unwrap();
    check(size, |progress| {
        install::verify_directory(&output, progress)
    });
    check(size, |progress| opened.verify(progress));
    check(size, |progress| receipt.verify(progress));
}

#[test]
fn manifest_replaced_during_final_read_preserves_the_installed_update() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    pad_export_manifest(&output);
    install_update(&output, "base.txt", b"FIRST");
    let target = GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap());
    let second = Pkg::new(update("01.10", "base.txt", b"SECOND")).unwrap();
    let plan = install::plan(&second, &output).unwrap();

    let path = output.join(install::directory::MANIFEST);
    let mut manifest: install::directory::ExportManifest =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest.complete = false;
    let replacement = temp.path().join("incomplete.json");
    fs::write(&replacement, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let replace = || {
        fs::rename(&path, temp.path().join("old.json")).unwrap();
        fs::rename(&replacement, &path).unwrap();
    };
    let progress =
        DuringManifestRead::new("Activating update", ManifestReadAction::Replace(&replace));
    let error = target.apply_update(&second, &plan, progress).unwrap_err();
    assert!(error.to_string().contains("manifest changed"), "{error}");
    let status = install::status(&output, SilentProgress).unwrap();
    assert!(!status.pending_recovery && status.issues.is_empty());
    assert_eq!(status.active_version.as_deref(), Some("01.09"));
    assert_eq!(status.rollback, "base");
    assert_eq!(
        fs::read(temp.path().join("export-UPDATE/base.txt")).unwrap(),
        b"FIRST"
    );
}

#[cfg(unix)]
#[test]
fn directory_replaced_during_final_read_cannot_receive_a_verification_report() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    let moved = temp.path().join("moved");
    let replacement = temp.path().join("replacement");
    let receipt = export_for_verification(&base, &output, false, SilentProgress).unwrap();
    pad_export_manifest(&output);
    export_merged(&base, &replacement, SilentProgress).unwrap();
    fs::write(replacement.join("base.txt"), b"UNVERIFIED").unwrap();
    let mut opened = install::inspect_export(&output).unwrap().unwrap();
    let swap = || {
        fs::rename(&output, &moved).unwrap();
        fs::rename(&replacement, &output).unwrap();
    };
    let check = |result: install::Result<install::DirectoryReport>| {
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("export destination changed"),
            "{error}"
        );
        fs::rename(&output, &replacement).unwrap();
        fs::rename(&moved, &output).unwrap();
    };
    let progress = || {
        DuringManifestRead::new(
            "Verifying exported files",
            ManifestReadAction::Replace(&swap),
        )
    };
    check(install::verify_directory(&output, progress()));
    check(opened.verify(progress()));
    check(receipt.verify(progress()));
}

#[test]
fn verifier_checks_manifest_contents_after_scanning_even_when_file_metadata_matches() {
    use install::directory::{MANIFEST, VerificationTarget, read_manifest};

    struct RewriteOnScan<'a>(&'a Path);
    impl ExtractProgress for RewriteOnScan<'_> {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                let file = fs::OpenOptions::new().write(true).open(self.0).unwrap();
                let modified = file.metadata().unwrap().modified().unwrap();
                let original = fs::read_to_string(self.0).unwrap();
                let changed = original.replace("01.00", "01.01");
                assert_ne!(original, changed);
                fs::write(self.0, changed).unwrap();
                file.set_modified(modified).unwrap();
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("export");
    export_merged(&base_game(temp.path()), &output, SilentProgress).unwrap();
    let dir = Dir::open_ambient_dir(&output, ambient_authority()).unwrap();
    let expected = read_manifest(&dir, &SilentProgress).unwrap();
    let path = output.join(MANIFEST);
    let original = fs::read(&path).unwrap();
    for target in [
        VerificationTarget::Selected(&output),
        VerificationTarget::Published(&output),
    ] {
        fs::write(&path, &original).unwrap();
        let error = target
            .verify(&dir, &expected, &RewriteOnScan(&path))
            .unwrap_err();
        assert!(
            error.to_string().contains("export manifest changed"),
            "{error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn discovery_rejects_a_replaced_directory_even_when_its_manifest_is_damaged() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    for damaged in [false, true] {
        let output = temp.path().join(format!("selected-{damaged}"));
        let other = temp.path().join(format!("other-{damaged}"));
        export_merged(&base, &output, SilentProgress).unwrap();
        export_merged(&base, &other, SilentProgress).unwrap();
        if damaged {
            fs::write(output.join(install::directory::MANIFEST), b"{").unwrap();
        }
        pad_export_manifest(&output);
        let swap = || {
            fs::rename(&output, temp.path().join(format!("old-{damaged}"))).unwrap();
            fs::rename(&other, &output).unwrap();
        };
        let progress = DuringManifestRead::new(
            "Reading export manifest",
            ManifestReadAction::Replace(&swap),
        );
        let error = install::inspect_export_with_progress(&output, &progress).unwrap_err();
        assert!(error.to_string().contains("folder changed"), "{error}");
        assert!(
            install::inspect_export(&output)
                .unwrap()
                .unwrap()
                .summary()
                .is_ok()
        );
    }
}

#[test]
fn timestamp_preserving_edit_during_the_final_read_blocks_verification_and_install() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("export");
    export_merged(&base_game(temp.path()), &output, SilentProgress).unwrap();
    pad_export_manifest(&output);
    let path = output.join(install::directory::MANIFEST);
    let original = fs::read_to_string(&path).unwrap();
    let changed = original.replace("01.00", "01.01");
    assert_ne!(original, changed);
    let rewrite = || {
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, &changed).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    };
    let progress = |phase| DuringManifestRead::new(phase, ManifestReadAction::Replace(&rewrite));
    let error =
        install::verify_directory(&output, progress("Verifying exported files")).unwrap_err();
    assert!(error.to_string().contains("manifest changed"), "{error}");

    fs::write(&path, original.as_bytes()).unwrap();
    let pkg = Pkg::new(update("01.09", "base.txt", b"PATCH")).unwrap();
    let target = GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap());
    let plan = install::plan(&pkg, &output).unwrap();
    let error = target
        .apply_update(&pkg, &plan, progress("Activating update"))
        .unwrap_err();
    assert!(error.to_string().contains("manifest changed"), "{error}");
    assert!(!temp.path().join("export-UPDATE").exists());
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"BASE");
}

#[test]
fn manifest_edited_during_final_read_cannot_receive_a_verification_report() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    pad_export_manifest(&output);
    let path = output.join(install::directory::MANIFEST);
    let mut manifest: install::directory::ExportManifest =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest.complete = false;
    let incomplete = serde_json::to_vec(&manifest).unwrap();
    let rewrite = || fs::write(&path, &incomplete).unwrap();
    let progress = DuringManifestRead::new(
        "Verifying exported files",
        ManifestReadAction::Replace(&rewrite),
    );
    let error = install::verify_directory(&output, progress).unwrap_err();
    assert!(error.to_string().contains("manifest changed"), "{error}");
}

#[test]
fn a_changed_export_inventory_stops_a_staged_update_before_activation() {
    struct ReplaceInventory(PathBuf);
    impl ExtractProgress for ReplaceInventory {
        fn phase(&self, phase: &str) {
            if phase == "Activating update" {
                let mut manifest: serde_json::Value =
                    serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap();
                manifest["directories"]
                    .as_array_mut()
                    .unwrap()
                    .push("extra".into());
                fs::write(&self.0, serde_json::to_vec(&manifest).unwrap()).unwrap();
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    let pkg = Pkg::new(update("01.09", "base.txt", b"PATCH")).unwrap();
    let target =
        install::GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap())
            .with_update(*pkg.header().content_id(), &SilentProgress)
            .unwrap();
    let plan = install::plan(&pkg, &output).unwrap();

    let error = target
        .apply_update(
            &pkg,
            &plan,
            ReplaceInventory(output.join(super::super::directory::MANIFEST)),
        )
        .unwrap_err();
    assert!(error.to_string().contains("inventory changed"));
    assert!(!temp.path().join("export-UPDATE").exists());
    assert!(!temp.path().join(".export.orbis-install/staging").exists());
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"BASE");
}

#[test]
fn reexport_verifies_the_original_files_even_when_an_update_replaces_them() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let selected = temp.path().join("export");
    export_merged(&base, &selected, SilentProgress).unwrap();
    install_update(&selected, "base.txt", b"PATCH");
    let file = selected.join("base.txt");
    for resume in [true, false] {
        let output = temp.path().join(format!("copy-{resume}"));
        fs::remove_file(&file).unwrap();
        let preview = || ExportPreview::new(&selected, &output, resume, SilentProgress);
        assert!(
            preview()
                .unwrap_err()
                .to_string()
                .contains("base.txt (missing)")
        );

        fs::write(&file, b"BASE").unwrap();
        let checked = preview().unwrap();
        fs::write(&file, b"EDIT").unwrap();
        assert!(
            checked
                .export(SilentProgress)
                .unwrap_err()
                .to_string()
                .contains("base.txt (changed)")
        );
        assert!(!output.exists());

        fs::write(&file, b"BASE").unwrap();
        let result = checked.export(SilentProgress).unwrap();
        assert!(result.verify(SilentProgress).unwrap().issues.is_empty());
        assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"PATCH");
    }
}

#[test]
fn incomplete_export_stops_a_confirmed_copy_or_update() {
    struct MarkIncomplete(PathBuf);
    impl MarkIncomplete {
        fn write(&self) {
            let mut inventory: serde_json::Value =
                serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap();
            inventory["complete"] = false.into();
            fs::write(&self.0, serde_json::to_vec(&inventory).unwrap()).unwrap();
        }
    }
    impl ExtractProgress for MarkIncomplete {
        fn phase(&self, phase: &str) {
            if phase == "Activating update" {
                self.write();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let pkg = Pkg::new(update("01.09", "base.txt", b"PATCH")).unwrap();
    let output = temp.path().join("export");
    export_merged(&base, &output, SilentProgress).unwrap();
    let manifest = output.join(super::super::directory::MANIFEST);
    let original = fs::read(&manifest).unwrap();
    let target = GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap());
    let plan = install::plan(&pkg, &output).unwrap();
    let copy = temp.path().join("copy");
    let reexport = ExportPreview::from_target(target.clone(), &copy, true, SilentProgress).unwrap();
    let change = MarkIncomplete(manifest.clone());
    change.write();
    assert!(
        reexport
            .export(SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("incomplete")
    );
    assert!(!copy.exists());
    let error = target
        .apply_update(&pkg, &plan, SilentProgress)
        .unwrap_err();
    assert!(error.to_string().contains("incomplete"));
    assert!(!temp.path().join(".export.orbis-install").exists());

    fs::write(manifest, original).unwrap();
    let error = target.apply_update(&pkg, &plan, change).unwrap_err();
    assert!(error.to_string().contains("incomplete"), "{error}");
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"BASE");
    assert!(!temp.path().join("export-UPDATE").exists());
    let status = install::status(&output, SilentProgress).unwrap();
    assert!(
        status.active_version.is_none() && !status.pending_recovery && status.issues.is_empty()
    );
}

#[test]
#[cfg(windows)]
fn a_manifest_that_opens_but_cannot_be_read_still_allows_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("export");
    export_merged(&base_game(temp.path()), &output, SilentProgress).unwrap();
    install_update(&output, "base.txt", b"PATCH");
    let path = output.join(install::directory::MANIFEST);
    let locked = fs::File::open(&path).unwrap();
    // Windows byte-range locks allow opening the file but reject reads on other handles.
    fs2::FileExt::try_lock_exclusive(&locked).unwrap();
    let opened = install::inspect_export(&output).unwrap().unwrap();
    assert!(matches!(
        opened.summary(),
        Err(install::InstallError::Io { .. })
    ));
    let target = GameTarget::from_export(opened);
    let (_, plan) = target.status_with_rollback(&SilentProgress).unwrap();
    plan.unwrap().apply(&output, SilentProgress).unwrap();
    assert!(!temp.path().join("export-UPDATE").exists());

    drop(locked);
    assert!(target.status_with_rollback(&SilentProgress).is_err());
    assert!(
        install::inspect_export(&output)
            .unwrap()
            .unwrap()
            .summary()
            .is_ok()
    );
}

#[test]
fn repairing_a_damaged_manifest_during_rollback_keeps_the_active_update() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("export");
    export_merged(&base_game(temp.path()), &output, SilentProgress).unwrap();
    install_update(&output, "base.txt", b"PATCH");
    let path = output.join(install::directory::MANIFEST);
    let repaired = temp.path().join("repaired.json");
    fs::rename(&path, &repaired).unwrap();
    fs::write(&path, b"{").unwrap();
    pad_export_manifest(&output);
    let target = GameTarget::from_export(install::inspect_export(&output).unwrap().unwrap());
    let (_, rollback) = target.status_with_rollback(&SilentProgress).unwrap();
    let repair = || {
        fs::rename(&path, temp.path().join("damaged.json")).unwrap();
        fs::rename(&repaired, &path).unwrap();
    };
    let progress = DuringManifestRead::new(
        "Reading export manifest",
        ManifestReadAction::Replace(&repair),
    );
    let error = rollback.unwrap().apply(&output, progress).unwrap_err();
    assert!(error.to_string().contains("manifest changed"), "{error}");
    let status = install::status(&output, SilentProgress).unwrap();
    assert_eq!(status.active_version.as_deref(), Some("01.09"));
    assert_eq!(status.rollback, "base");
    assert!(!status.pending_recovery);
}

#[test]
fn rollback_rechecks_the_selected_inventory_after_hashing_the_update() {
    struct SyncInventory {
        original: PathBuf,
        replacement: PathBuf,
        synced: AtomicBool,
    }
    impl ExtractProgress for SyncInventory {
        fn bytes_processed(&self, _: u64) {
            if !self.synced.swap(true, Ordering::Relaxed) {
                fs::copy(&self.replacement, &self.original).unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let selected = temp.path().join("export");
    let replacement = temp.path().join("other");
    export_merged(&base, &selected, SilentProgress).unwrap();
    fs::write(base.join("extra"), b"NEW").unwrap();
    export_merged(&base, &replacement, SilentProgress).unwrap();
    install_update(&selected, "base.txt", b"PATCH");
    let manifest = selected.join(super::super::directory::MANIFEST);
    let open = || GameTarget::from_export(install::inspect_export(&selected).unwrap().unwrap());
    for damaged in [false, true] {
        if damaged {
            fs::write(&manifest, b"{").unwrap();
        }
        let (_, plan) = open().status_with_rollback(&SilentProgress).unwrap();
        let progress = SyncInventory {
            original: manifest.clone(),
            replacement: replacement.join(super::super::directory::MANIFEST),
            synced: AtomicBool::new(false),
        };
        let error = plan.unwrap().apply(&selected, &progress).unwrap_err();
        assert!(progress.synced.load(Ordering::Relaxed));
        assert!(error.to_string().contains("Refresh"), "{error}");
        let status = install::status(&selected, SilentProgress).unwrap();
        assert_eq!(status.active_version.as_deref(), Some("01.09"));
        assert_eq!(status.rollback, "base");
        assert_eq!(
            fs::read(temp.path().join("export-UPDATE/base.txt")).unwrap(),
            b"PATCH"
        );
    }
    let (_, fresh_plan) = open().status_with_rollback(&SilentProgress).unwrap();
    fresh_plan
        .unwrap()
        .apply(&selected, SilentProgress)
        .unwrap();
}

#[test]
fn recovery_reduces_the_shortfall_without_inflating_free_space() {
    const GIB: u64 = 1 << 30;
    let temp = tempfile::tempdir().unwrap();
    let mut plan = install::FilesystemPlan::inspect(temp.path(), std::iter::empty(), 0).unwrap();
    plan.available_bytes = GIB;
    plan.required_free_bytes = 6 * GIB;
    let plan = plan.with_reclaimable(4 * GIB);
    assert_eq!(plan.available_bytes, GIB);
    assert_eq!(plan.reclaimable_bytes, 4 * GIB);
    assert_eq!(plan.shortfall_bytes(), GIB);
    assert!(plan.require_space().is_err());

    let plan = plan.with_reclaimable(5 * GIB);
    assert_eq!(plan.shortfall_bytes(), 0);
    plan.require_space().unwrap();
    assert_eq!(plan.with_reclaimable(u64::MAX).shortfall_bytes(), 0);
}

#[test]
fn new_destination_shortfall_skips_update_and_source_hashing() {
    struct NoHashing;
    impl ExtractProgress for NoHashing {
        fn bytes_processed(&self, bytes: u64) {
            panic!("space check hashed {bytes} bytes");
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    install_update(&base, "base.txt", b"PATCH");
    let output = temp.path().join("merged");
    let location = storage::Layout::open(&base).unwrap();
    let prepared = PreparedExport::new(&location, None, output.clone(), &NoHashing).unwrap();
    for resume in [false, true] {
        let mut filesystem = prepared.filesystem_plan(temp.path()).unwrap();
        filesystem.available_bytes = filesystem.required_free_bytes - 123;
        let (estimate, manifest) = prepared
            .preview_new_destination(filesystem, resume, true, &NoHashing)
            .unwrap();
        assert_eq!(estimate.plan.filesystem.shortfall_bytes(), 123);
        assert!(manifest.is_none());
        let preview = ExportPreview {
            base: GameTarget::open(base.clone()),
            resume,
            estimate,
            manifest,
        };
        assert!(
            preview
                .export(NoHashing)
                .unwrap_err()
                .to_string()
                .contains("insufficient export space")
        );
        assert!(!output.exists());
    }
}

#[test]
fn confirmation_rejects_source_edits_renames_and_new_updates_before_writing() {
    for resume in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let output = temp.path().join("merged");
        let approved = ExportPreview::new(&base, &output, resume, SilentProgress).unwrap();
        let assert_stale = || {
            assert!(
                approved
                    .export(SilentProgress)
                    .unwrap_err()
                    .to_string()
                    .contains("changed after the preview")
            );
            assert!(!output.exists());
            no_staging(temp.path());
        };
        fs::write(base.join("base.txt"), b"EDIT").unwrap();
        assert_stale();
        fs::write(base.join("base.txt"), b"BASE").unwrap();
        fs::rename(base.join("base.txt"), base.join("renamed.txt")).unwrap();
        assert_stale();
        fs::rename(base.join("renamed.txt"), base.join("base.txt")).unwrap();
        install_update(&base, "base.txt", b"PATCH");
        assert_stale();
    }
}

#[test]
fn export_verification_rejects_a_rewritten_manifest_and_payload() {
    for resume in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let output = temp.path().join("merged");
        let exported = export_for_verification(&base, &output, resume, SilentProgress).unwrap();
        assert!(exported.verify(SilentProgress).unwrap().issues.is_empty());
        fs::write(output.join("base.txt"), b"EVIL").unwrap();
        let manifest_path = output.join(install::directory::MANIFEST);
        let mut manifest: install::directory::ExportManifest =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        let file = manifest
            .files
            .iter_mut()
            .find(|file| file.path == "base.txt")
            .unwrap();
        file.sha256 = format!("{:x}", Sha256::digest(b"EVIL"));
        fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        // A self-consistent replacement inventory passes standalone verify-dir,
        // but cannot redefine the expected contents of this export.
        assert!(
            install::verify_directory(&output, SilentProgress)
                .unwrap()
                .issues
                .is_empty()
        );
        assert!(
            exported
                .verify(SilentProgress)
                .unwrap_err()
                .to_string()
                .contains("export manifest changed")
        );
        assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    }
}

#[cfg(unix)]
#[test]
fn export_verification_rejects_directory_replacement_before_and_during_verification() {
    struct Replace {
        output: PathBuf,
        moved: PathBuf,
        replacement: PathBuf,
    }
    impl Replace {
        fn swap(&self) {
            fs::rename(&self.output, &self.moved).unwrap();
            fs::rename(&self.replacement, &self.output).unwrap();
        }
    }
    impl ExtractProgress for Replace {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                self.swap();
            }
        }
    }
    for resume in [false, true] {
        for during in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let base = base_game(temp.path());
            let progress = Replace {
                output: temp.path().join("merged"),
                moved: temp.path().join("moved"),
                replacement: temp.path().join("replacement"),
            };
            // Even identical contents must not let another directory impersonate
            // the one whose identity was retained by the export.
            export_merged(&base, &progress.replacement, SilentProgress).unwrap();
            let exported =
                export_for_verification(&base, &progress.output, resume, SilentProgress).unwrap();
            let error = if during {
                exported.verify(&progress).unwrap_err()
            } else {
                progress.swap();
                exported.verify(SilentProgress).unwrap_err()
            };
            assert!(error.to_string().contains("export destination changed"));
            assert_eq!(fs::read(progress.moved.join("base.txt")).unwrap(), b"BASE");
            assert_eq!(fs::read(progress.output.join("base.txt")).unwrap(), b"BASE");
        }
    }
}

fn publication_fixture() -> (tempfile::TempDir, Stage, BTreeMap<String, Entry>) {
    let temp = tempfile::tempdir().unwrap();
    let parent = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
    let stage = Stage::new(parent, "merged".into()).unwrap();
    stage
        .dir
        .as_ref()
        .unwrap()
        .write("file", b"CONTENTS")
        .unwrap();
    let entries = BTreeMap::from([(
        "file".into(),
        Entry {
            path: "file".into(),
            layer: Layer::Base,
            directory: false,
            bytes: 8,
        },
    )]);
    (temp, stage, entries)
}

#[cfg(unix)]
#[test]
fn staging_cleanup_preserves_replaced_directories_and_symlinks() {
    for symlink in [false, true] {
        let (temp, mut stage, _) = publication_fixture();
        stage.dir.take();
        let staged = temp.path().join(&stage.temporary);
        fs::rename(&staged, temp.path().join("moved")).unwrap();
        if symlink {
            let other = temp.path().join("other");
            fs::create_dir(&other).unwrap();
            fs::write(other.join("keep"), b"KEEP").unwrap();
            std::os::unix::fs::symlink(other, &staged).unwrap();
        } else {
            fs::create_dir(&staged).unwrap();
            fs::write(staged.join("keep"), b"KEEP").unwrap();
        }
        drop(stage);
        assert_eq!(fs::read(staged.join("keep")).unwrap(), b"KEEP");
    }
}

fn unsupported_rename(_: &Dir, _: &str, _: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    return Err(std::io::Error::from_raw_os_error(
        rustix::io::Errno::NOTSUP.raw_os_error(),
    ));
    #[cfg(not(target_os = "macos"))]
    Err(std::io::ErrorKind::Unsupported.into())
}

#[test]
fn unsupported_directory_rename_publishes_the_complete_export() {
    let (temp, stage, entries) = publication_fixture();
    // Filesystem-generated metadata is not part of the planned game tree.
    stage
        .dir
        .as_ref()
        .unwrap()
        .write("unplanned", b"METADATA")
        .unwrap();
    stage
        .publish_with(&entries, 8, &SilentProgress, unsupported_rename)
        .unwrap();
    assert_eq!(
        fs::read(temp.path().join("merged/file")).unwrap(),
        b"CONTENTS"
    );
    assert!(!temp.path().join("merged/unplanned").exists());
    no_staging(temp.path());
}

#[test]
fn publication_preserves_destinations_created_before_fallback() {
    let (temp, stage, entries) = publication_fixture();
    assert!(
        stage
            .publish_with(
                &entries,
                8,
                &SilentProgress,
                |parent, temporary, destination| {
                    parent.create_dir(destination)?;
                    unsupported_rename(parent, temporary, destination)
                }
            )
            .is_err()
    );
    assert!(temp.path().join("merged").is_dir());
    assert_eq!(fs::read_dir(temp.path().join("merged")).unwrap().count(), 0);
    no_staging(temp.path());
}

#[test]
fn publication_does_not_fallback_for_permission_errors() {
    let (temp, stage, entries) = publication_fixture();
    assert!(
        stage
            .publish_with(&entries, 8, &SilentProgress, |_, _, _| {
                Err(std::io::ErrorKind::PermissionDenied.into())
            })
            .is_err()
    );
    assert!(!temp.path().join("merged").exists());
    no_staging(temp.path());
}

#[test]
fn cancellation_during_fallback_cleans_both_output_and_staging() {
    struct Cancel(AtomicBool);
    impl ExtractProgress for Cancel {
        fn bytes_processed(&self, bytes: u64) {
            if bytes > 0 {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }
    let (temp, stage, entries) = publication_fixture();
    let error = stage
        .publish_with(
            &entries,
            8,
            &Cancel(AtomicBool::new(false)),
            unsupported_rename,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        install::InstallError::Extract {
            source: ExtractError::Cancelled
        }
    ));
    assert!(!temp.path().join("merged").exists());
    no_staging(temp.path());
}

#[test]
fn resumes_at_the_root_of_a_configured_external_filesystem() {
    let Some(mount) = std::env::var_os("ORBIS_TEST_RESUME_MOUNT").map(PathBuf::from) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let seed = temp.path().join("seed");
    export_merged(&base, &seed, SilentProgress).unwrap();
    // Seed just the manifest, as if copying were interrupted before the first file.
    let manifest = install::directory::MANIFEST;
    let mut input = fs::File::open(seed.join(manifest)).unwrap();
    let mut output = fs::File::create_new(mount.join(manifest)).unwrap();
    io::copy(&mut input, &mut output).unwrap();
    drop(output);
    let preview = ExportPreview::new(&base, &mount, true, SilentProgress).unwrap();
    let available = preview.plan().filesystem.available_bytes;
    // The harness mounts a 256 MiB image under the much larger runner disk.
    assert!(available > 0 && available <= 256 * 1024 * 1024);
    assert_eq!(
        preview.plan().filesystem.filesystem,
        std::env::var("ORBIS_TEST_FILESYSTEM").unwrap()
    );
    let completed = preview.export(SilentProgress).unwrap();
    assert!(completed.verify(SilentProgress).unwrap().issues.is_empty());
}

#[test]
fn exports_to_a_configured_external_filesystem() {
    let Some(root) = std::env::var_os("ORBIS_TEST_EXPORT_ROOT") else {
        return;
    };
    // Keep source fixtures local and touch only a private subtree on the volume.
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir_in(root).unwrap();
    let base = base_game(source.path());
    fs::create_dir_all(base.join("assets/empty")).unwrap();
    install_update(&base, "new", b"UPDATE");
    let output = target.path().join("merged");
    let plan = plan_export(&base, &output, SilentProgress).unwrap();
    if let Ok(expected) = std::env::var("ORBIS_TEST_FILESYSTEM") {
        assert_eq!(plan.filesystem.filesystem, expected);
    }
    let report = export_merged(&base, &output, SilentProgress).unwrap();
    assert!(
        install::verify_directory(&output, SilentProgress)
            .unwrap()
            .issues
            .is_empty()
    );
    let resumable = target.path().join("resumable");
    resume_export(&base, &resumable, SilentProgress).unwrap();
    fs::remove_file(resumable.join("base.txt")).unwrap();
    resume_export(&base, &resumable, SilentProgress).unwrap();
    assert!(
        install::verify_directory(&resumable, SilentProgress)
            .unwrap()
            .issues
            .is_empty()
    );
    assert_eq!(report.update_files, 4);
    assert_eq!(fs::read(output.join("base.txt")).unwrap(), b"BASE");
    assert_eq!(fs::read(output.join("new")).unwrap(), b"UPDATE");
    assert_eq!(
        fs::read(output.join("sce_sys/param.sfo")).unwrap(),
        sfo("CUSA00000", "gp", "01.09")
    );
    assert!(output.join("assets/empty").is_dir());
    assert!(!output.join(storage::MANIFEST).exists());
    assert!(export_merged(&base, &output, SilentProgress).is_err());
    assert_eq!(fs::read(output.join("new")).unwrap(), b"UPDATE");
    no_staging(target.path());
}

#[test]
fn merges_update_with_base_fallback_and_preserves_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    fs::create_dir_all(base.join("assets/empty")).unwrap();
    fs::write(base.join("assets/unchanged"), b"ASSET").unwrap();
    fs::write(base.join("eboot.bin"), b"OLD BOOT").unwrap();
    install_update(&base, "eboot.bin", b"NEW BOOT");
    let output = temp.path().join("merged");
    let report = export_merged(&base, &output, SilentProgress).unwrap();
    assert_eq!(report.title_id, "CUSA00000");
    assert_eq!(report.app_version, "01.09");
    assert_eq!(report.files, 6); // Three fixture update entries, plus eboot, asset, base.txt.
    assert_eq!(report.update_files, 4);
    assert!(output.join("assets/empty").is_dir());
    for (path, bytes) in [
        ("eboot.bin", b"NEW BOOT".as_slice()),
        ("base.txt", b"BASE"),
        ("assets/unchanged", b"ASSET"),
    ] {
        assert_eq!(fs::read(output.join(path)).unwrap(), bytes);
    }
    assert_eq!(
        fs::read(output.join("sce_sys/param.sfo")).unwrap(),
        sfo("CUSA00000", "gp", "01.09")
    );
    assert!(!output.join(storage::MANIFEST).exists());
    assert_eq!(fs::read(base.join("eboot.bin")).unwrap(), b"OLD BOOT");
    let actual_bytes: u64 = [
        "eboot.bin",
        "base.txt",
        "assets/unchanged",
        "sce_sys/param.sfo",
        "sce_sys/entry_keys",
        "sce_sys/image_key",
    ]
    .iter()
    .map(|path| fs::metadata(output.join(path)).unwrap().len())
    .sum();
    assert_eq!(report.bytes, actual_bytes);
    // Editing the export must not modify either source through hard links.
    fs::write(output.join("eboot.bin"), b"EDITED EXPORT").unwrap();
    fs::write(output.join("base.txt"), b"EDITED EXPORT").unwrap();
    assert_eq!(
        fs::read(active(&base).join("eboot.bin")).unwrap(),
        b"NEW BOOT"
    );
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    install::rollback(&base).unwrap();
    assert!(!active(&base).exists());
    no_staging(temp.path());
}

#[test]
fn exports_base_alone_and_current_update_only() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let report = export_merged(&base, &temp.path().join("base-copy"), SilentProgress).unwrap();
    assert_eq!(
        (
            report.app_version.as_str(),
            report.files,
            report.update_files
        ),
        ("01.00", 2, 0)
    );
    install::install(
        &Pkg::new(update("01.01", "obsolete", b"OLD")).unwrap(),
        &base,
        SilentProgress,
    )
    .unwrap();
    install_update(&base, "new", b"NEW");
    let output = temp.path().join("current");
    export_merged(&base, &output, SilentProgress).unwrap();
    assert!(!output.join("obsolete").exists());
    assert_eq!(fs::read(output.join("new")).unwrap(), b"NEW");
    install::rollback(&base).unwrap();
    assert!(active(&base).join("obsolete").exists());
}

#[test]
fn refuses_existing_or_overlapping_outputs_without_changing_them() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    install_update(&base, "new", b"NEW");
    let existing = temp.path().join("existing");
    fs::create_dir(&existing).unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"KEEP").unwrap();
    for path in [
        existing.clone(),
        file.clone(),
        base.clone(),
        base.join("child"),
        active(&base).join("child"),
        temp.path().join(".CUSA00000.orbis-install/child"),
        temp.path().join("missing-parent/child"),
    ] {
        assert!(
            export_merged(&base, &path, SilentProgress).is_err(),
            "{}",
            path.display()
        );
    }
    assert!(existing.is_dir());
    assert_eq!(fs::read(&file).unwrap(), b"KEEP");
    assert!(!base.join("child").exists());
    no_staging(temp.path());
}

#[test]
fn refuses_unmanaged_modified_pending_and_locked_installations() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("merged");
    fs::create_dir(active(&base)).unwrap();
    assert!(export_merged(&base, &output, SilentProgress).is_err());
    fs::remove_dir(active(&base)).unwrap();
    install_update(&base, "new", b"NEW");
    let lock = storage::Layout::open_for_write(&base).unwrap();
    assert!(
        export_merged(&base, &output, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("lock")
    );
    drop(lock);
    let journal = temp.path().join(".CUSA00000.orbis-install/journal.json");
    fs::write(&journal, b"interrupted").unwrap();
    assert!(
        export_merged(&base, &output, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("recover --base")
    );
    fs::remove_file(journal).unwrap();
    fs::write(active(&base).join("new"), b"MODIFIED").unwrap();
    assert!(
        export_merged(&base, &output, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("changed")
    );
    assert!(!output.exists());
    no_staging(temp.path());
}

#[test]
fn rejects_file_directory_and_cross_layer_case_conflicts() {
    for directory in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        install_update(&base, "asset", b"UPDATE");
        if directory {
            fs::create_dir(base.join("asset")).unwrap();
        } else {
            fs::write(base.join("ASSET"), b"BASE").unwrap();
        }
        let output = temp.path().join("merged");
        let message = export_merged(&base, &output, SilentProgress)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(if directory {
                "file/directory conflict"
            } else {
                "case-colliding"
            }),
            "{message}"
        );
        assert!(!output.exists());
        no_staging(temp.path());
    }
}

struct DuringCopy {
    action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    cancel: bool,
    copying: AtomicBool,
    cancelled: AtomicBool,
}

impl DuringCopy {
    fn new(cancel: bool, action: impl FnOnce() + Send + 'static) -> Self {
        Self {
            action: Mutex::new(Some(Box::new(action))),
            cancel,
            copying: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        }
    }
}

impl ExtractProgress for DuringCopy {
    fn phase(&self, phase: &str) {
        self.copying
            .store(phase == "Exporting merged game", Ordering::Relaxed);
    }
    fn bytes_processed(&self, _: u64) {
        if self.copying.load(Ordering::Relaxed)
            && let Some(action) = self.action.lock().unwrap().take()
        {
            action();
            self.cancelled.store(self.cancel, Ordering::Relaxed);
        }
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

#[test]
fn cancellation_discards_staging_and_releases_install_lock() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("merged");
    let error = export_merged(&base, &output, DuringCopy::new(true, || {})).unwrap_err();
    assert!(matches!(
        error,
        install::InstallError::Extract {
            source: ExtractError::Cancelled
        }
    ));
    assert!(!output.exists());
    no_staging(temp.path());
    export_merged(&base, &output, SilentProgress).unwrap();
}

#[test]
fn destination_created_during_copy_is_never_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("merged");
    let concurrent = output.clone();
    let error = export_merged(
        &base,
        &output,
        DuringCopy::new(false, move || {
            fs::create_dir(concurrent).unwrap(); // Even an empty directory must survive.
        }),
    )
    .unwrap_err();
    assert!(matches!(error, install::InstallError::Io { .. }));
    assert!(output.is_dir());
    assert_eq!(fs::read_dir(output).unwrap().count(), 0);
    no_staging(temp.path());
}

#[test]
fn copy_error_discards_completed_files_and_leaves_sources_intact() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("merged");
    let removed = base.join("z-file");
    fs::write(&removed, b"LATER").unwrap();
    assert!(
        export_merged(
            &base,
            &output,
            DuringCopy::new(false, move || {
                fs::remove_file(removed).unwrap();
            })
        )
        .is_err()
    );
    assert!(!output.exists());
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    no_staging(temp.path());
}

#[test]
fn rejects_case_aliases_of_source_directories_on_case_insensitive_volumes() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    install_update(&base, "new", b"NEW");
    for alias in ["cusa00000", "cusa00000-update", ".cusa00000.ORBIS-INSTALL"] {
        let alias = temp.path().join(alias);
        if !alias.is_dir() {
            continue; // Case-sensitive volumes do not have this alias.
        }
        let output = alias.join("merged");
        assert!(
            export_merged(&base, &output, SilentProgress)
                .unwrap_err()
                .to_string()
                .contains("outside")
        );
        assert!(!output.exists());
        no_staging(&alias);
    }
}

#[test]
fn detects_update_changed_after_inventory_and_before_copying() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    install_update(&base, "z-file", b"UPDATE");
    let output = temp.path().join("merged");
    let changed = active(&base).join("z-file");
    let error = export_merged(
        &base,
        &output,
        DuringCopy::new(false, move || {
            // Same length: the copy must be checked against the recorded hash.
            fs::write(changed, b"EDITED").unwrap();
        }),
    )
    .unwrap_err();
    assert!(error.to_string().contains("changed during export"));
    assert!(!output.exists());
    no_staging(temp.path());
}

#[cfg(unix)]
#[test]
fn rejects_symlink_sources_and_destinations() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let output = temp.path().join("merged");
    symlink("base.txt", base.join("linked")).unwrap();
    assert!(
        export_merged(&base, &output, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("symlinks")
    );
    fs::remove_file(base.join("linked")).unwrap();
    symlink(&base, temp.path().join("alias")).unwrap();
    assert!(export_merged(&base, &temp.path().join("alias/nested"), SilentProgress).is_err());
    symlink("missing", &output).unwrap();
    assert!(export_merged(&base, &output, SilentProgress).is_err());
    assert_eq!(fs::read_link(output).unwrap(), Path::new("missing"));
    no_staging(temp.path());
}

#[test]
fn cancelled_resumable_export_keeps_manifest_and_can_continue() {
    struct CancelCopy {
        copying: AtomicBool,
        cancelled: AtomicBool,
    }
    impl ExtractProgress for CancelCopy {
        fn phase(&self, phase: &str) {
            self.copying
                .store(phase == "Resuming merged export", Ordering::SeqCst);
        }
        fn bytes_processed(&self, _: u64) {
            if self.copying.load(Ordering::SeqCst) {
                self.cancelled.store(true, Ordering::SeqCst);
            }
        }
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("resumable");
    assert!(
        resume_export(
            &base,
            &out,
            CancelCopy {
                copying: AtomicBool::new(false),
                cancelled: AtomicBool::new(false)
            }
        )
        .is_err()
    );
    let report = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(!report.complete);
    assert!(!report.issues.is_empty());
    assert!(!out.join("sce_sys/param.sfo").exists());
    let copy = temp.path().join("copy");
    let preview = || ExportPreview::new(&out, &copy, true, SilentProgress);
    let error = preview().unwrap_err();
    assert!(error.to_string().contains("Resume the export"), "{error}");
    assert!(!copy.exists());
    resume_export(&base, &out, SilentProgress).unwrap();
    let report = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(report.complete && report.issues.is_empty());
    preview().unwrap();
}

#[test]
fn resume_rejects_case_alias_of_an_export_used_as_its_base() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let source = temp.path().join("source-export");
    export_merged(&base, &source, SilentProgress).unwrap();
    let alias = temp.path().join("SOURCE-EXPORT");
    if !alias.is_dir() {
        return;
    } // The alias only exists on case-insensitive filesystems.
    let manifest = source.join(super::super::directory::MANIFEST);
    let before = fs::metadata(&manifest).unwrap().modified().unwrap();
    let error = resume_export(&source, &alias, SilentProgress).unwrap_err();
    assert!(error.to_string().contains("outside"));
    assert_eq!(fs::metadata(&manifest).unwrap().modified().unwrap(), before);
    assert!(!temp.path().join(".source-export.orbis-install").exists());
}

#[test]
fn preview_staged_and_resumable_exports_agree_on_the_overlay() {
    for with_update in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        fs::create_dir(base.join("empty")).unwrap();
        if with_update {
            let pkg = Pkg::new(update("01.09", "base.txt", b"UPDATE")).unwrap();
            install::install(&pkg, &base, SilentProgress).unwrap();
        }
        let staged = temp.path().join("staged");
        let resumed = temp.path().join("resumed");
        let plan = plan_export(&base, &staged, SilentProgress).unwrap();
        let report = export_merged(&base, &staged, SilentProgress).unwrap();
        let resume = resume_export(&base, &resumed, SilentProgress).unwrap();
        for exported in [report, resume] {
            assert_eq!(exported.title_id, plan.title_id);
            assert_eq!(exported.files, plan.files);
            assert_eq!(exported.update_files, plan.update_files);
            assert_eq!(exported.bytes, plan.bytes);
            assert_eq!(
                exported.app_version,
                plan.update_version
                    .as_ref()
                    .unwrap_or(&plan.base_version)
                    .as_str()
            );
        }
        let manifest = super::super::directory::MANIFEST;
        assert_eq!(
            fs::read(staged.join(manifest)).unwrap(),
            fs::read(resumed.join(manifest)).unwrap()
        );
        assert!(staged.join("empty").is_dir());
        assert!(resumed.join("empty").is_dir());
    }
}

#[cfg(unix)]
#[test]
fn resume_keeps_the_validated_parent_when_its_path_is_replaced() {
    struct MoveParent {
        parent: PathBuf,
        moved: PathBuf,
    }
    impl ExtractProgress for MoveParent {
        fn phase(&self, phase: &str) {
            if phase == "Hashing export sources" {
                fs::rename(&self.parent, &self.moved).unwrap();
                fs::create_dir(&self.parent).unwrap();
                fs::write(self.parent.join("keep"), b"KEEP").unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let parent = temp.path().join("output-parent");
    let moved = temp.path().join("moved-parent");
    fs::create_dir(&parent).unwrap();
    resume_export(
        &base,
        &parent.join("merged"),
        MoveParent {
            parent: parent.clone(),
            moved: moved.clone(),
        },
    )
    .unwrap();
    assert!(!parent.join("merged").exists());
    assert_eq!(fs::read(parent.join("keep")).unwrap(), b"KEEP");
    let verified = install::verify_directory(&moved.join("merged"), SilentProgress).unwrap();
    assert!(verified.complete && verified.issues.is_empty());
}

#[cfg(unix)]
#[test]
fn resume_refuses_symlinked_subdirectory_during_copy() {
    use std::os::unix::fs::symlink;

    struct SwapSubdir {
        subdir: PathBuf,
        outside: PathBuf,
        swapped: AtomicBool,
    }
    impl ExtractProgress for SwapSubdir {
        fn phase(&self, phase: &str) {
            if phase == "Resuming merged export" && !self.swapped.swap(true, Ordering::SeqCst) {
                fs::remove_dir_all(&self.subdir).unwrap();
                symlink(&self.outside, &self.subdir).unwrap();
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("resumable");
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();

    let error = resume_export(
        &base,
        &out,
        SwapSubdir {
            subdir: out.join("sce_sys"),
            outside: outside.clone(),
            swapped: AtomicBool::new(false),
        },
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("directory"),
        "unexpected error: {error}"
    );
    assert!(!outside.join("param.sfo").exists());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[derive(Default)]
struct CountResumeScans(std::sync::atomic::AtomicUsize);

impl ExtractProgress for CountResumeScans {
    fn phase(&self, name: &str) {
        if name == "Verifying exported files" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        assert_ne!(name, "Resuming merged export");
    }
}

#[test]
fn completed_resume_checks_once_without_rewriting_the_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    resume_export(&base, &out, SilentProgress).unwrap();
    let path = out.join(install::directory::MANIFEST);
    pad_export_manifest(&out);
    let original = fs::read(&path).unwrap();
    let preview = ExportPreview::new(&base, &out, true, SilentProgress).unwrap();
    assert_eq!(preview.plan().filesystem.required_free_bytes, 0);
    let scans = CountResumeScans::default();
    let (report, verified) = preview.export_and_verify(&scans).unwrap();
    assert!(verified.complete && verified.issues.is_empty());
    assert_eq!(verified.checked_files, report.files);
    assert_eq!(scans.0.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn resume_after_cancellation_during_final_scan_only_commits_the_marker() {
    #[derive(Default)]
    struct CancelScan(AtomicBool);
    impl ExtractProgress for CancelScan {
        fn phase(&self, name: &str) {
            if name == "Verifying exported files" {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let error = resume_export(&base, &out, CancelScan::default()).unwrap_err();
    assert!(error.is_cancelled());
    let before = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(!before.complete && before.issues.is_empty());
    let scans = CountResumeScans::default();
    let preview = ExportPreview::new(&base, &out, true, SilentProgress).unwrap();
    let (_, verified) = preview.export_and_verify(&scans).unwrap();
    assert_eq!(scans.0.load(Ordering::Relaxed), 1);
    assert!(verified.complete && verified.issues.is_empty());
    assert_eq!(verified.checked_files, before.checked_files);
    assert!(
        install::verify_directory(&out, SilentProgress)
            .unwrap()
            .complete
    );
    let location = storage::Layout::open(&base).unwrap();
    let dir = Dir::open_ambient_dir(&out, ambient_authority()).unwrap();
    let journal = recovery::Journal::new(location.manager().unwrap(), &dir).unwrap();
    assert!(journal.read().unwrap().is_none());
}

#[test]
fn completed_resume_repairs_a_missing_empty_directory() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    fs::create_dir(base.join("empty")).unwrap();
    let out = temp.path().join("out");
    resume_export(&base, &out, SilentProgress).unwrap();
    fs::remove_dir(out.join("empty")).unwrap();
    resume_export(&base, &out, SilentProgress).unwrap();
    assert!(out.join("empty").is_dir());
}

#[test]
fn completed_resume_rejects_manifest_changes_during_the_scan() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    resume_export(&base, &out, SilentProgress).unwrap();
    let manifest = out.join(install::directory::MANIFEST);
    let replace = || fs::write(&manifest, b"USER EDIT").unwrap();
    let progress = DuringManifestRead::new(
        "Verifying exported files",
        ManifestReadAction::Replace(&replace),
    );
    assert!(resume_export(&base, &out, progress).is_err());
    assert_eq!(fs::read(manifest).unwrap(), b"USER EDIT");
}

// Recreate the durable state of a forced exit without leaking a live handle.
fn interrupted_copy(base: &Path, out: &Path, fallback: bool) -> PathBuf {
    use recovery::{Checkpoint, Journal};
    let target = "sce_sys/param.sfo";
    resume_export(base, out, SilentProgress).unwrap();
    let manifest_path = out.join(install::directory::MANIFEST);
    let mut manifest: ExportManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest.complete = false;
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let contents = fs::read(base.join(target)).unwrap();
    let prefix = &contents[..contents.len() / 2];
    fs::remove_file(out.join(target)).unwrap();
    let temporary = ".orbis-resume-0123456789abcdef0123456789abcdef.tmp";
    let path = format!("sce_sys/{temporary}");
    let dir = Dir::open_ambient_dir(out, ambient_authority()).unwrap();
    dir.write(&path, if fallback { &contents } else { prefix })
        .unwrap();
    let mut checkpoint = Checkpoint::staged(target, temporary, &dir.open(&path).unwrap()).unwrap();
    if fallback {
        dir.write(target, prefix).unwrap();
        checkpoint.fallback(&dir.open(target).unwrap()).unwrap();
    }
    let location = storage::Layout::open_for_write(base).unwrap();
    Journal::new(location.manager().unwrap(), &dir)
        .unwrap()
        .record(&checkpoint)
        .unwrap();
    out.join(path)
}

fn on_recovery_phase(
    phase: &'static str,
    skip: usize,
    action: impl Fn() + Send + Sync,
) -> impl ExtractProgress {
    struct Hook<F> {
        phase: &'static str,
        skip: usize,
        count: std::sync::atomic::AtomicUsize,
        action: F,
    }
    impl<F: Fn() + Send + Sync> ExtractProgress for Hook<F> {
        fn phase(&self, name: &str) {
            if name == self.phase && self.count.fetch_add(1, Ordering::Relaxed) == self.skip {
                (self.action)();
            }
        }
    }
    Hook {
        phase,
        skip,
        count: Default::default(),
        action,
    }
}

#[test]
fn resume_preview_rejects_a_manifest_edited_during_inspection() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let target = out.join("sce_sys/param.sfo");
    let before = fs::read(&target).unwrap();
    let manifest = out.join(install::directory::MANIFEST);
    let edit = on_recovery_phase("Checking interrupted export file", 0, || {
        fs::write(&manifest, b"USER EDIT").unwrap();
    });
    assert!(ExportEstimate::new(&base, &out, true, edit).is_err());
    assert_eq!(fs::read(manifest).unwrap(), b"USER EDIT");
    assert!(stage.is_file());
    assert_eq!(fs::read(target).unwrap(), before);
}

#[test]
fn resume_preserves_the_partial_if_the_stage_changes_before_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let target = out.join("sce_sys/param.sfo");
    let before = fs::read(&target).unwrap();
    let original = fs::read(&stage).unwrap();
    let edited = vec![0x42; original.len()];
    let edit = on_recovery_phase("Rechecking interrupted export file", 0, || {
        fs::write(&stage, &edited).unwrap();
    });
    assert!(resume_export(&base, &out, edit).is_err());
    assert_eq!(fs::read(&stage).unwrap(), edited);
    assert_eq!(fs::read(&target).unwrap(), before);
    fs::write(&stage, &original).unwrap();
    resume_export(&base, &out, SilentProgress).unwrap();
    assert_eq!(fs::read(target).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn resume_preserves_the_partial_if_the_stage_is_replaced_before_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let target = out.join("sce_sys/param.sfo");
    let before = fs::read(&target).unwrap();
    let saved = temp.path().join("saved");
    let replace = on_recovery_phase("Rechecking interrupted export file", 0, || {
        fs::rename(&stage, &saved).unwrap();
        fs::copy(&saved, &stage).unwrap();
    });
    assert!(resume_export(&base, &out, replace).is_err());
    assert_eq!(fs::read(stage).unwrap(), fs::read(saved).unwrap());
    assert_eq!(fs::read(target).unwrap(), before);
}

#[test]
fn resume_rechecks_the_manifest_before_each_recovery_removal() {
    for (phase, skip) in [
        ("Checking interrupted export file", 0),
        ("Rechecking interrupted export file", 0),
        ("Rechecking interrupted export file", 1),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let out = temp.path().join("out");
        let stage = interrupted_copy(&base, &out, true);
        let target = out.join("sce_sys/param.sfo");
        let manifest = out.join(install::directory::MANIFEST);
        let original = fs::read(&manifest).unwrap();
        let edited = on_recovery_phase(phase, skip, || {
            fs::write(&manifest, b"USER EDIT").unwrap();
        });
        assert!(resume_export(&base, &out, edited).is_err());
        assert_eq!(fs::read(&manifest).unwrap(), b"USER EDIT");
        assert!(stage.is_file());
        assert_eq!(target.exists(), skip == 0);
        fs::write(&manifest, original).unwrap();
        resume_export(&base, &out, SilentProgress).unwrap();
        assert!(!stage.exists() && target.is_file());
    }
}

#[cfg(unix)]
#[test]
fn resume_stops_if_the_destination_moves_during_recovery() {
    for (phase, preview) in [
        ("Checking interrupted export file", true),
        ("Rechecking interrupted export file", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let out = temp.path().join("out");
        let moved = temp.path().join("moved");
        let stage = interrupted_copy(&base, &out, true);
        let swap = on_recovery_phase(phase, 0, || {
            fs::rename(&out, &moved).unwrap();
            fs::create_dir(&out).unwrap();
            fs::write(out.join("keep"), b"USER FILE").unwrap();
        });
        let error = if preview {
            ExportPreview::new(&base, &out, true, swap).unwrap_err()
        } else {
            resume_export(&base, &out, swap).unwrap_err()
        };
        assert!(
            error.to_string().contains("export destination changed"),
            "{error}"
        );
        assert!(moved.join("sce_sys/param.sfo").is_file());
        assert!(moved.join(stage.strip_prefix(&out).unwrap()).is_file());
        assert_eq!(fs::read(out.join("keep")).unwrap(), b"USER FILE");
    }
}

#[test]
fn resume_retries_failed_partial_cleanup_on_a_configured_external_filesystem() {
    check_failed_partial_cleanup(io::Write::write_all, 1024 * 1024);
}

#[test]
fn resume_retries_failed_first_write_on_a_configured_external_filesystem() {
    check_failed_partial_cleanup(|_, _| Err(io::ErrorKind::StorageFull.into()), 0);
    check_failed_partial_cleanup(
        |file, bytes| {
            io::Write::write_all(file, &bytes[..4096])?;
            Err(io::ErrorKind::StorageFull.into())
        },
        4096,
    );
}

fn check_failed_partial_cleanup(
    write_fallback: fn(&mut cap_std::fs::File, &[u8]) -> io::Result<()>,
    partial_len: usize,
) {
    use crate::fs_output::PublicationOps;
    struct CancelAfterFirstWrite(PathBuf);
    impl ExtractProgress for CancelAfterFirstWrite {
        fn is_cancelled(&self) -> bool {
            fs::File::open(&self.0)
                .and_then(|file| file.metadata())
                .is_ok_and(|m| m.len() > 0)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let contents = vec![0x42; 2 * 1024 * 1024];
    fs::write(base.join("base.txt"), &contents).unwrap();
    let destination = export_test_directory(temp.path());
    let out = destination.path().join("out");
    let target = out.join("base.txt");
    fs::create_dir(&out).unwrap();
    let root = Dir::open_ambient_dir(&out, ambient_authority()).unwrap();
    {
        let location = storage::Layout::open_for_write(&base).unwrap();
        let journal = recovery::Journal::new(location.manager().unwrap(), &root).unwrap();
        let prepared = PreparedExport::new(&location, None, out.clone(), &SilentProgress).unwrap();
        let manifest = prepared.source_manifest(&SilentProgress).unwrap();
        storage::write_json(&root, install::directory::MANIFEST, &manifest).unwrap();
        let record = manifest
            .files
            .iter()
            .find(|f| f.path == "base.txt")
            .unwrap();
        let ops = PublicationOps {
            rename: |_, _, _| Err(io::ErrorKind::Unsupported.into()),
            write_fallback,
            remove_partial: |_, _| Err(io::ErrorKind::PermissionDenied.into()),
            ..PublicationOps::SYSTEM
        };
        let error = resume::copy_missing(
            &prepared,
            &root,
            record,
            &journal,
            &CancelAfterFirstWrite(target.clone()),
            ops,
        )
        .unwrap_err();
        assert!(
            matches!(error, install::InstallError::Io { source } if source.to_string().contains("partial destination"))
        );
        assert!(journal.read().unwrap().is_some());
    }
    let stage = fs::read_dir(&out)
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(recovery::PREFIX)
        })
        .unwrap()
        .path();
    assert_eq!(fs::read(&stage).unwrap(), contents);
    assert_eq!(fs::read(&target).unwrap(), &contents[..partial_len]);
    let estimate = ExportEstimate::new(&base, &out, true, SilentProgress).unwrap();
    let reclaimable = |path: &Path| {
        crate::fs_output::reclaimable_bytes(&root.open(path.file_name().unwrap()).unwrap())
    };
    let json = serde_json::to_value(&estimate).unwrap();
    assert_eq!(
        json["filesystem"]["reclaimable_bytes"],
        reclaimable(&stage) + reclaimable(&target)
    );
    resume_export(&base, &out, SilentProgress).unwrap();
    assert_eq!(fs::read(target).unwrap(), contents);
    assert!(!stage.exists());
    let report = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(report.complete && report.issues.is_empty());
}

#[test]
fn resume_recovers_owned_staging_without_writing_during_preview() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("resumable");
    let staged = interrupted_copy(&base, &out, false);
    // Interrupted checkpoint writes are private to the manager.
    let location = storage::Layout::open(&base).unwrap();
    let manager = location.manager().unwrap();
    manager
        .write(".write-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.tmp", b"partial")
        .unwrap();
    let dir = Dir::open_ambient_dir(&out, ambient_authority()).unwrap();
    let journal = recovery::Journal::new(manager, &dir).unwrap();
    let report = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(!report.complete);
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.kind == install::DirectoryIssueKind::Unexpected)
    );
    let preview = ExportPreview::new(&base, &out, true, SilentProgress).unwrap();
    assert_eq!(preview.resume_plan().unwrap().remaining_files, 1);
    assert!(staged.is_file() && journal.read().unwrap().is_some());
    preview.export(SilentProgress).unwrap();
    assert!(!staged.exists() && journal.read().unwrap().is_none());
    let verified = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(verified.complete && verified.issues.is_empty());
}

#[test]
fn resumes_after_process_exit_on_a_configured_external_filesystem() {
    // Exit in a child so neither StagedNewFile::drop nor Rust unwinding runs.
    const CHILD: &str = "ORBIS_TEST_EXIT_DURING_RESUME";
    if let Some(root) = std::env::var_os(CHILD) {
        struct Stop(AtomicBool);
        impl ExtractProgress for Stop {
            fn phase(&self, phase: &str) {
                self.0
                    .store(phase == "Resuming merged export", Ordering::Relaxed);
            }
            fn bytes_processed(&self, _: u64) {
                if self.0.load(Ordering::Relaxed) {
                    std::process::exit(79);
                }
            }
        }
        let root = PathBuf::from(root);
        resume_export(
            &root.join("CUSA00000"),
            &root.join("out"),
            Stop(false.into()),
        )
        .unwrap();
        panic!("expected interruption during copy");
    }
    let local = tempfile::tempdir().unwrap();
    let work = export_test_directory(local.path());
    let base = base_game(work.path());
    fs::write(base.join("base.txt"), vec![42; 2 * 1024 * 1024]).unwrap();
    let out = work.path().join("out");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("resumes_after_process_exit_on_a_configured_external_filesystem")
        .env(CHILD, work.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(79));
    let partial = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(!partial.complete);
    assert!(
        partial
            .issues
            .iter()
            .any(|issue| issue.path.starts_with(recovery::PREFIX))
    );
    resume_export(&base, &out, SilentProgress).unwrap();
    let verified = install::verify_directory(&out, SilentProgress).unwrap();
    assert!(verified.complete && verified.issues.is_empty());
}

#[test]
fn recovers_interrupted_copies_on_a_configured_external_filesystem() {
    let source = tempfile::tempdir().unwrap();
    let destination = export_test_directory(source.path());
    let base = base_game(source.path());
    for fallback in [false, true] {
        let out = destination.path().join(format!("recovery-{fallback}"));
        let stage = interrupted_copy(&base, &out, fallback);
        resume_export(&base, &out, SilentProgress).unwrap();
        assert!(!stage.exists());
        let report = install::verify_directory(&out, SilentProgress).unwrap();
        assert!(report.complete && report.issues.is_empty());
    }
}

#[test]
fn retries_failed_stage_cleanup_on_a_configured_external_filesystem() {
    let source = tempfile::tempdir().unwrap();
    let destination = export_test_directory(source.path());
    let base = base_game(source.path());
    let out = destination.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let target = out.join("sce_sys/param.sfo");
    // The fallback copy finished, but unlinking the original stage failed.
    fs::write(&target, fs::read(&stage).unwrap()).unwrap();
    let preview = ExportPreview::new(&base, &out, true, SilentProgress).unwrap();
    assert_eq!(preview.resume_plan().unwrap().remaining_files, 0);
    assert!(stage.is_file());
    let (_, report) = preview.export_and_verify(SilentProgress).unwrap();
    assert!(report.complete && report.issues.is_empty());
    assert!(!stage.exists());
    assert_eq!(
        fs::read(target).unwrap(),
        fs::read(base.join("sce_sys/param.sfo")).unwrap()
    );
}

#[test]
fn resume_preserves_changed_target_when_its_stage_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let path = out.join("sce_sys/param.sfo");
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(stage).unwrap();
    assert!(resume_export(&base, &out, SilentProgress).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn resume_preserves_a_replaced_stage_even_when_its_bytes_match() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let staged = interrupted_copy(&base, &out, false);
    let saved = temp.path().join("saved");
    fs::rename(&staged, &saved).unwrap();
    fs::copy(&saved, &staged).unwrap();
    assert!(ExportPreview::new(&base, &out, true, SilentProgress).is_err());
    assert!(resume_export(&base, &out, SilentProgress).is_err());
    assert_eq!(fs::read(staged).unwrap(), fs::read(saved).unwrap());
}

#[test]
fn resume_preserves_unowned_empty_and_matching_prefix_destinations() {
    for fallback in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let out = temp.path().join("out");
        let stage = interrupted_copy(&base, &out, fallback);
        let path = out.join("sce_sys/param.sfo");
        let source = fs::read(base.join("sce_sys/param.sfo")).unwrap();
        if fallback {
            fs::rename(&path, temp.path().join("saved")).unwrap();
        } else {
            fs::write(&stage, &source).unwrap();
        }
        for bytes in [&source[..0], &source[..4]] {
            fs::write(&path, bytes).unwrap();
            assert!(resume_export(&base, &out, SilentProgress).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(stage.exists());
        }
    }
}

#[test]
fn resume_cancels_between_cleanup_steps_then_retries() {
    struct StopAfterRemoval(PathBuf);
    impl ExtractProgress for StopAfterRemoval {
        fn is_cancelled(&self) -> bool {
            !self.0.exists()
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, true);
    let target = out.join("sce_sys/param.sfo");
    let error = resume_export(&base, &out, StopAfterRemoval(target.clone())).unwrap_err();
    assert!(error.is_cancelled());
    assert!(stage.exists() && !target.exists());
    resume_export(&base, &out, SilentProgress).unwrap();
    assert!(!stage.exists());
    assert_eq!(
        fs::read(target).unwrap(),
        fs::read(base.join("sce_sys/param.sfo")).unwrap()
    );
}

#[test]
fn resume_preserves_same_size_edits_between_cleanup_steps() {
    struct EditStage {
        stage: PathBuf,
        target: PathBuf,
        edited: AtomicBool,
    }
    impl ExtractProgress for EditStage {
        fn is_cancelled(&self) -> bool {
            if !self.target.exists() && !self.edited.swap(true, Ordering::Relaxed) {
                use std::io::Write;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .open(&self.stage)
                    .unwrap();
                let modified = file.metadata().unwrap().modified().unwrap();
                file.write_all(b"EDIT").unwrap();
                file.set_modified(modified).unwrap();
                drop(file);
                assert_eq!(
                    fs::metadata(&self.stage).unwrap().modified().unwrap(),
                    modified
                );
            }
            false
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let progress = EditStage {
        stage: interrupted_copy(&base, &out, true),
        target: out.join("sce_sys/param.sfo"),
        edited: false.into(),
    };
    let error = resume_export(&base, &out, &progress).unwrap_err();
    assert!(
        error.to_string().contains("changed before recovery"),
        "{error}"
    );
    assert!(fs::read(progress.stage).unwrap().starts_with(b"EDIT"));
    assert!(!progress.target.exists());
}

#[test]
fn resume_recovers_owned_fallback_but_preserves_in_place_edits() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let staged = interrupted_copy(&base, &out, true);
    let path = out.join("sce_sys/param.sfo");
    let partial = fs::read(&path).unwrap();
    fs::write(&path, b"USER EDIT").unwrap();
    let error = resume_export(&base, &out, SilentProgress).unwrap_err();
    assert!(error.to_string().contains("changed"), "{error}");
    assert_eq!(fs::read(&path).unwrap(), b"USER EDIT");
    fs::write(&path, &partial).unwrap();
    let preview = ExportPreview::new(&base, &out, true, SilentProgress).unwrap();
    assert_eq!(preview.resume_plan().unwrap().remaining_files, 1);
    assert!(staged.is_file() && path.is_file());
    preview.export(SilentProgress).unwrap();
    assert!(!staged.exists());
    assert_eq!(
        fs::read(path).unwrap(),
        fs::read(base.join("sce_sys/param.sfo")).unwrap()
    );
}

#[test]
fn resume_preserves_unrelated_files_even_with_temp_like_names() {
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("resumable");
    resume_export(&base, &out, SilentProgress).unwrap();

    // Mark export incomplete without any resume journal.
    let manifest_path = out.join(super::super::directory::MANIFEST);
    let mut manifest: super::super::directory::ExportManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest.complete = false;
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::remove_file(out.join("sce_sys/param.sfo")).unwrap();

    // Unjournaled files must NEVER be deleted solely because of their filename pattern.
    for unrelated in [
        ".orbis-resume-0123456789abcdef0123456789abcdef.tmp",
        "sce_sys/.orbis-resume-fedcba9876543210fedcba9876543210.tmp",
        ".write-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.tmp",
        "unexpected.tmp",
    ] {
        let path = out.join(unrelated);
        fs::write(&path, b"USER DATA").unwrap();
        let error = resume_export(&base, &out, SilentProgress).unwrap_err();
        assert!(
            error.to_string().contains("unexpected"),
            "{unrelated}: {error}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"USER DATA");
        fs::remove_file(&path).unwrap();
    }

    resume_export(&base, &out, SilentProgress).unwrap();
    let path = out.join(".orbis-resume-0123456789abcdef0123456789abcdef.tmp");
    fs::write(&path, b"UNRELATED").unwrap();
    assert!(resume_export(&base, &out, SilentProgress).is_err());
    assert_eq!(fs::read(path).unwrap(), b"UNRELATED");
}

#[cfg(unix)]
#[test]
fn resume_refuses_a_symlink_replacing_an_owned_stage() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("out");
    let stage = interrupted_copy(&base, &out, false);
    let outside = temp.path().join("keep.txt");
    fs::write(&outside, b"KEEP").unwrap();
    fs::remove_file(&stage).unwrap();
    symlink(&outside, &stage).unwrap();
    assert!(resume_export(&base, &out, SilentProgress).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"KEEP");
    assert!(stage.is_symlink());
}

#[test]
fn resume_refuses_to_mark_complete_if_destination_changes_during_copy() {
    struct TamperDuringResume {
        file: PathBuf,
        tampered: AtomicBool,
    }
    impl ExtractProgress for TamperDuringResume {
        fn phase(&self, phase: &str) {
            if phase == "Resuming merged export" && !self.tampered.swap(true, Ordering::SeqCst) {
                fs::write(&self.file, b"CORRUPTED").unwrap();
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let out = temp.path().join("resumable");
    resume_export(&base, &out, SilentProgress).unwrap();

    // Mark incomplete and remove only sce_sys/param.sfo so base.txt is reused.
    let manifest_path = out.join(super::super::directory::MANIFEST);
    let mut manifest: super::super::directory::ExportManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest.complete = false;
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::remove_file(out.join("sce_sys/param.sfo")).unwrap();

    let error = resume_export(
        &base,
        &out,
        TamperDuringResume {
            file: out.join("base.txt"),
            tampered: AtomicBool::new(false),
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("verification failed before completion")
            || error
                .to_string()
                .contains("failed verification before completion"),
        "{error}"
    );
    let persisted: super::super::directory::ExportManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert!(!persisted.complete);
}

#[cfg(unix)]
#[test]
fn export_succeeds_under_execute_only_ancestor_directory() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let restricted = temp.path().join("search-only");
    let writable = restricted.join("writable");
    fs::create_dir_all(&writable).unwrap();
    let _guard = RestorePermissions(restricted.clone());
    fs::set_permissions(&restricted, fs::Permissions::from_mode(0o111)).unwrap();

    let staged = writable.join("staged");
    let resumed = writable.join("resumed");
    export_merged(&base, &staged, SilentProgress).unwrap();
    resume_export(&base, &resumed, SilentProgress).unwrap();

    let verified_staged = install::verify_directory(&staged, SilentProgress).unwrap();
    assert!(verified_staged.complete && verified_staged.issues.is_empty());
    let verified_resumed = install::verify_directory(&resumed, SilentProgress).unwrap();
    assert!(verified_resumed.complete && verified_resumed.issues.is_empty());
}
