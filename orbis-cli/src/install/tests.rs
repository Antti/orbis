use super::*;
use crate::test_support::*;
use std::{
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

fn package(version: &str, name: &str) -> Pkg<Vec<u8>> {
    Pkg::new(update(version, name, version.as_bytes())).unwrap()
}
fn rollback_offer(base: &Path) -> Option<SeparateRollback> {
    status_with_rollback(base, SilentProgress).unwrap().1
}
fn active(base: &Path) -> PathBuf {
    base.with_file_name("CUSA00000-UPDATE")
}
fn manager(base: &Path) -> PathBuf {
    base.with_file_name(".CUSA00000.orbis-install")
}

#[test]
fn activation_rechecks_the_target_and_cancellation_before_journaling() {
    struct Cancelled;
    impl ExtractProgress for Cancelled {
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = base_game(temp.path());
    let target = GameTarget::open(base.clone())
        .bind_export(&SilentProgress)
        .unwrap();
    let layout = Layout::open_for_write(&base).unwrap();
    let journal = manager(&base).join("journal.json");
    fs::create_dir(layout.stage_path()).unwrap();
    fs::write(layout.stage_path().join("new.txt"), b"STAGED").unwrap();

    let error = layout.activate(&target, &Cancelled).unwrap_err();
    assert!(error.is_cancelled());
    assert!(!journal.exists());
    assert!(!active(&base).exists());

    let manifest = base.join(directory::MANIFEST);
    fs::write(&manifest, b"{}").unwrap();
    let error = layout.activate(&target, &SilentProgress).unwrap_err();
    assert!(
        error.to_string().contains("export manifest appeared"),
        "{error}"
    );
    assert!(!journal.exists());
    assert!(!active(&base).exists());

    fs::remove_file(manifest).unwrap();
    layout.activate(&target, &SilentProgress).unwrap();
    assert_eq!(fs::read(active(&base).join("new.txt")).unwrap(), b"STAGED");
}

#[test]
fn both_install_modes_discard_staging_when_a_manifest_appears_before_publication() {
    struct AddManifest(PathBuf);
    impl ExtractProgress for AddManifest {
        fn phase(&self, name: &str) {
            if name == "Activating update" {
                fs::write(&self.0, b"{}").unwrap();
            }
        }
    }

    for mode in [InstallMode::Separate, InstallMode::Merge] {
        let temp = tempfile::tempdir().unwrap();
        let base = base_game(temp.path());
        let target = GameTarget::open(base.clone())
            .bind_export(&SilentProgress)
            .unwrap();
        let pkg = package("01.12", "new.txt");
        let plan = plan_with_mode(&pkg, &base, mode, SilentProgress).unwrap();
        let sfo = base.join("sce_sys/param.sfo");
        let original = fs::read(&sfo).unwrap();

        let error = target
            .apply_update(&pkg, &plan, AddManifest(base.join(directory::MANIFEST)))
            .unwrap_err();
        assert!(
            error.to_string().contains("export manifest appeared"),
            "{mode:?}: {error}"
        );
        assert_eq!(fs::read(sfo).unwrap(), original);
        assert!(!base.join("new.txt").exists());
        assert!(!active(&base).exists());
        for name in ["journal.json", "staging", "merge", "merge-preparing"] {
            assert!(!manager(&base).join(name).exists(), "{mode:?} left {name}");
        }
    }
}

#[test]
fn confirming_a_preview_rejects_a_different_target_before_creating_state() {
    for mode in [InstallMode::Separate, InstallMode::Merge] {
        let tmp = tempfile::tempdir().unwrap();
        let selected = base_game(&tmp.path().join("selected"));
        let other = base_game(&tmp.path().join("other"));
        let pkg = package("01.12", "next.txt");
        let preview = plan_with_mode(&pkg, &selected, mode, SilentProgress).unwrap();

        // Same edition, different destination.
        assert!(preview.apply(&pkg, &other, SilentProgress).is_err());
        assert!(!manager(&other).exists());

        // Same destination, different game.
        fs::write(
            selected.join("sce_sys/param.sfo"),
            sfo("CUSA12345", "gd", "01.00"),
        )
        .unwrap();
        assert!(preview.apply(&pkg, &selected, SilentProgress).is_err());
        assert!(!manager(&selected).exists());
    }
}
fn version(base: &Path) -> String {
    let dir = Dir::open_ambient_dir(active(base), cap_std::ambient_authority()).unwrap();
    storage::app_metadata(&dir).unwrap().version.to_string()
}

#[test]
fn dry_run_is_read_only_and_reports_overlay_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let p = plan(&package("01.01", "base.txt"), &base).unwrap();
    assert_eq!(p.current_version, "01.00");
    assert_eq!(p.update_version, "01.01");
    assert!(
        p.files
            .iter()
            .any(|f| f.path == "base.txt" && f.change == ChangeKind::Replace)
    );
    assert!(!manager(&base).exists());
    assert!(!active(&base).exists());
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
}

#[test]
fn upgrades_replace_entire_overlay_and_rollback_restores_previous() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "old.txt"), &base, SilentProgress).unwrap();
    let next = package("01.02", "new.txt");
    let p = plan(&next, &base).unwrap();
    assert!(
        p.files
            .iter()
            .any(|f| f.path == "old.txt" && f.change == ChangeKind::RemoveFromUpdate)
    );
    install(&next, &base, SilentProgress).unwrap();
    assert_eq!(version(&base), "01.02");
    assert!(!active(&base).join("old.txt").exists());
    assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
    rollback(&base).unwrap();
    assert_eq!(version(&base), "01.01");
    assert!(active(&base).join("old.txt").exists());
    assert!(!active(&base).join("new.txt").exists());
    assert!(
        rollback(&base).is_err(),
        "rollback is not an indefinite toggle"
    );
}

#[test]
fn first_install_rolls_back_to_base_and_repeat_install_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let p = package("01.01", "new.txt");
    install(&p, &base, SilentProgress).unwrap();
    assert!(
        install(&p, &base, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("not newer")
    );
    assert!(plan(&package("01.00", "older"), &base).is_err());
    rollback(&base).unwrap();
    assert!(!active(&base).exists());
    install(&p, &base, SilentProgress).unwrap();
    assert_eq!(version(&base), "01.01");
}

#[test]
fn confirmed_rollback_rejects_a_changed_target_even_at_the_same_active_version() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let latest = package("01.12", "latest.txt");
    install(&latest, &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    rollback(&base).unwrap();
    install(&package("01.10", "prior.txt"), &base, SilentProgress).unwrap();
    install(&latest, &base, SilentProgress).unwrap();

    assert!(
        confirmed
            .apply(&base, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("installation changed")
    );
    let fresh = rollback_offer(&base).unwrap();
    assert_eq!(fresh.active_version(), "01.12");
    assert_eq!(fresh.target_version(), "01.10");
    assert!(!fresh.restores_base());
}

#[test]
fn confirmed_rollback_preserves_a_reinstalled_update_of_the_same_version() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.12", "update.txt"), &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    rollback(&base).unwrap();
    let replacement = Pkg::new(update("01.12", "update.txt", b"OTHER")).unwrap();
    install(&replacement, &base, SilentProgress).unwrap();

    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert_eq!(
        fs::read(active(&base).join("update.txt")).unwrap(),
        b"OTHER"
    );
    rollback_offer(&base)
        .unwrap()
        .apply(&base, SilentProgress)
        .unwrap();
    assert!(!active(&base).exists());
}

#[test]
fn confirmed_rollback_preserves_a_replaced_backup_of_the_same_version() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(&tmp.path().join("game"));
    let other = base_game(&tmp.path().join("backup"));
    install(&package("01.10", "prior.txt"), &base, SilentProgress).unwrap();
    install(&package("01.12", "new.txt"), &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();

    let replacement = Pkg::new(update("01.10", "prior.txt", b"OTHER")).unwrap();
    install(&replacement, &other, SilentProgress).unwrap();
    let previous = manager(&base).join("previous");
    fs::rename(&previous, tmp.path().join("original-backup")).unwrap();
    fs::rename(active(&other), &previous).unwrap();

    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert_eq!(version(&base), "01.12");
    assert_eq!(fs::read(previous.join("prior.txt")).unwrap(), b"OTHER");
    rollback_offer(&base)
        .unwrap()
        .apply(&base, SilentProgress)
        .unwrap();
    assert_eq!(fs::read(active(&base).join("prior.txt")).unwrap(), b"OTHER");
}

#[cfg(unix)]
#[test]
fn confirmed_rollback_rejects_a_redirected_game_folder_symlink() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let first = base_game(&tmp.path().join("first"));
    let second = base_game(&tmp.path().join("second"));
    let update = package("01.12", "update.txt");
    for base in [&first, &second] {
        install(&update, base, SilentProgress).unwrap();
    }
    let link = tmp.path().join("game");
    symlink(&first, &link).unwrap();
    let confirmed = rollback_offer(&link).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&second, &link).unwrap();

    assert!(confirmed.apply(&link, SilentProgress).is_err());
    assert_eq!(version(&first), "01.12");
    assert_eq!(version(&second), "01.12");
}

#[test]
fn rollback_preserves_the_update_and_restore_point_when_a_manifest_appears() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let previous = package("01.09", "update.txt");
    let current = package("01.12", "update.txt");
    install(&previous, &base, SilentProgress).unwrap();
    install(&current, &base, SilentProgress).unwrap();
    let target = GameTarget::open(base.clone())
        .rediscover_export(&SilentProgress)
        .unwrap();
    let (_, selected_offer) = target.status_with_rollback(&SilentProgress).unwrap();
    let (_, path_offer) = status_with_rollback(&base, SilentProgress).unwrap();
    fs::write(base.join(directory::MANIFEST), b"{").unwrap();

    for offer in [selected_offer, path_offer] {
        let error = offer.unwrap().apply(&base, SilentProgress).unwrap_err();
        assert!(
            error.to_string().contains("export manifest appeared"),
            "{error}"
        );
    }
    assert_eq!(version(&base), "01.12");
    let refreshed = target.rediscover_export(&SilentProgress).unwrap();
    let (status, offer) = refreshed.status_with_rollback(&SilentProgress).unwrap();
    assert_eq!(status.rollback_version.as_deref(), Some("01.09"));
    assert!(!status.pending_recovery);
    offer.unwrap().apply(&base, SilentProgress).unwrap();
    assert_eq!(version(&base), "01.09");
}

#[test]
fn confirmed_rollback_rejects_a_replacement_game_directory_at_the_same_path() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.12", "update.txt"), &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    fs::rename(&base, tmp.path().join("original-game")).unwrap();
    base_game(tmp.path());

    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert_eq!(version(&base), "01.12");
    rollback_offer(&base)
        .unwrap()
        .apply(&base, SilentProgress)
        .unwrap();
}

#[test]
fn confirmed_rollback_does_not_create_or_recreate_installation_state() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.12", "update.txt"), &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    let untouched = base_game(&tmp.path().join("untouched"));
    assert!(confirmed.apply(&untouched, SilentProgress).is_err());
    assert!(!manager(&untouched).exists());

    let lock = manager(&base).join("lock");
    fs::remove_file(&lock).unwrap();
    let (report, offer) = status_with_rollback(&base, SilentProgress).unwrap();
    assert_eq!(report.active_version.as_deref(), Some("01.12"));
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("lock is missing"))
    );
    assert!(offer.is_none());
    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert!(!lock.exists());
}

#[test]
fn confirmed_separate_rollback_never_restores_a_newly_merged_game() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let update = package("01.12", "merged.txt");
    install(&update, &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    rollback(&base).unwrap();
    install_with_mode(&update, &base, InstallMode::Merge, SilentProgress).unwrap();

    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert_eq!(fs::read(base.join("merged.txt")).unwrap(), b"01.12");
    let (report, offer) = status_with_rollback(&base, SilentProgress).unwrap();
    assert_eq!(report.mode, InstallMode::Merge);
    assert!(offer.is_none());
}

#[test]
fn confirmed_rollback_preserves_a_separate_installation_that_now_needs_attention() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.12", "new.txt"), &base, SilentProgress).unwrap();
    let confirmed = rollback_offer(&base).unwrap();
    for path in [
        manager(&base).join("staging"),
        base.with_file_name("CUSA00000-PATCH"),
    ] {
        fs::create_dir(&path).unwrap();
        assert!(rollback_offer(&base).is_none());
        assert!(confirmed.apply(&base, SilentProgress).is_err());
        assert_eq!(version(&base), "01.12");
        fs::remove_dir(path).unwrap();
    }
    fs::write(manager(&base).join("journal.json"), b"{}").unwrap();
    assert!(rollback_offer(&base).is_none());
    assert!(confirmed.apply(&base, SilentProgress).is_err());
    assert_eq!(version(&base), "01.12");
}

#[test]
fn preview_reports_an_unsupported_key_slot_before_a_recoverable_one() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let mut bytes = update("01.01", "file", b"new");
    // The first two entries are locked, while the update SFO remains readable.
    for (entry, slot) in [(0x1000, 2), (0x1020, 7)] {
        be32(&mut bytes, entry + 8, 0x8000_0000);
        be32(&mut bytes, entry + 12, slot << 12);
    }
    let pkg = Pkg::parse(bytes).unwrap();
    assert!(matches!(
        plan(&pkg, &base),
        Err(InstallError::UnsupportedUpdateKey { slot: 7 })
    ));
    assert!(!manager(&base).exists());
}

#[test]
fn rejects_wrong_titles_categories_and_delta_packages() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    for (at, n) in [
        (0x74, 0x1e),
        (0x78, 0x41000000),
        (0x74, 0x1b),
        (0x78, 0x40000000),
    ] {
        let mut bytes = update("01.01", "file", b"new");
        be32(&mut bytes, at, n);
        assert!(plan(&Pkg::new(bytes).unwrap(), &base).is_err());
    }
    for (title, category) in [
        ("CUSA00001", "gp"),
        ("CUSA00000", "gd"),
        ("CUSA00000", "ac"),
    ] {
        let mut bytes = update("01.01", "file", b"new");
        let sfo = sfo(title, category, "01.01");
        bytes[0x1a00..0x1a00 + sfo.len()].copy_from_slice(&sfo);
        assert!(plan(&Pkg::new(bytes).unwrap(), &base).is_err());
    }
    assert!(!active(&base).exists());
    assert!(!manager(&base).exists());
}

#[test]
fn refuses_unmanaged_modified_and_conflicting_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let pkg = package("01.01", "new.txt");
    fs::create_dir(active(&base)).unwrap();
    fs::write(active(&base).join("important"), b"KEEP").unwrap();
    assert!(install(&pkg, &base, SilentProgress).is_err());
    assert_eq!(fs::read(active(&base).join("important")).unwrap(), b"KEEP");
    fs::remove_dir_all(active(&base)).unwrap();
    install(&pkg, &base, SilentProgress).unwrap();
    fs::write(active(&base).join("new.txt"), b"MODIFIED").unwrap();
    assert!(rollback(&base).is_err());
    assert!(install(&package("01.02", "next"), &base, SilentProgress).is_err());
    assert_eq!(
        fs::read(active(&base).join("new.txt")).unwrap(),
        b"MODIFIED"
    );
    fs::create_dir(base.with_file_name("CUSA00000-patch")).unwrap();
    assert!(plan(&package("01.02", "next"), &base).is_err());
}

struct CancelOnPhase(&'static str, AtomicBool);
impl ExtractProgress for CancelOnPhase {
    fn phase(&self, phase: &str) {
        if phase == self.0 {
            self.1.store(true, Ordering::Relaxed);
        }
    }
    fn is_cancelled(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
}
#[test]
fn cancellation_and_corruption_preserve_active_update() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "old"), &base, SilentProgress).unwrap();
    for phase in ["Extracting filesystem", "Activating update"] {
        let error = install(
            &package("01.02", "next"),
            &base,
            CancelOnPhase(phase, AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(error.is_cancelled());
        assert_eq!(version(&base), "01.01");
        assert!(!manager(&base).join("staging").exists());
    }

    // A malformed PFSC data block is readable during planning but fails extraction.
    let compressed = pfsc(4096, 4096, 4, &[80, 90]).0;
    let mut bad = update("01.02", "next", b"next");
    let outer = pfs("pfs_image.dat", &pfs("next", &compressed, true), false);
    bad.truncate(0x2000);
    bad.extend(&outer);
    be64(&mut bad, 0x418, outer.len() as u64);
    let bad = Pkg::new(bad).unwrap();
    assert!(install(&bad, &base, SilentProgress).is_err());
    assert_eq!(version(&base), "01.01");
    assert!(!manager(&base).join("staging").exists());
}

fn interrupted(at: &'static str, action: impl FnOnce()) {
    transaction::FAIL_AT.with(|f| f.set(Some(at)));
    let result = catch_unwind(AssertUnwindSafe(action));
    transaction::FAIL_AT.with(|f| f.set(None));
    assert!(result.is_err(), "checkpoint {at} was not reached");
}

#[test]
fn recovery_restores_prior_installation_at_every_activation_boundary() {
    for existing in [0, 1, 2] {
        for point in [
            "journal",
            "retired",
            "previous",
            "activated",
            "state",
            "final_sync",
            "committed",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let base = base_game(tmp.path());
            if existing >= 1 {
                install(&package("01.01", "one"), &base, SilentProgress).unwrap();
            }
            if existing >= 2 {
                install(&package("01.02", "two"), &base, SilentProgress).unwrap();
            }
            interrupted(point, || {
                let _ = install(&package("01.03", "three"), &base, SilentProgress);
            });
            recover(&base).unwrap();
            recover(&base).unwrap();
            if matches!(point, "final_sync" | "committed") {
                assert_eq!(version(&base), "01.03");
                rollback(&base).unwrap();
            } else if existing == 0 {
                assert!(!active(&base).exists());
            } else {
                assert_eq!(
                    version(&base),
                    if existing == 1 { "01.01" } else { "01.02" }
                );
                rollback(&base).unwrap();
                if existing == 1 {
                    assert!(!active(&base).exists());
                } else {
                    assert_eq!(version(&base), "01.01");
                }
            }
            assert_eq!(fs::read(base.join("base.txt")).unwrap(), b"BASE");
        }
    }
}

#[test]
fn recovery_restores_prior_installation_at_every_rollback_boundary() {
    for existing in [1, 2] {
        for point in [
            "journal",
            "retired",
            "activated",
            "state",
            "final_sync",
            "committed",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let base = base_game(tmp.path());
            install(&package("01.01", "one"), &base, SilentProgress).unwrap();
            if existing == 2 {
                install(&package("01.02", "two"), &base, SilentProgress).unwrap();
            }
            interrupted(point, || {
                let _ = rollback(&base);
            });
            recover(&base).unwrap();
            recover(&base).unwrap();
            if matches!(point, "final_sync" | "committed") {
                if existing == 1 {
                    assert!(!active(&base).exists());
                } else {
                    assert_eq!(version(&base), "01.01");
                }
            } else {
                assert_eq!(
                    version(&base),
                    if existing == 1 { "01.01" } else { "01.02" }
                );
                rollback(&base).unwrap();
            }
        }
    }
}

#[test]
fn lock_prevents_simultaneous_installation_and_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let guard = Layout::open_for_write(&base).unwrap();
    assert!(
        install(&package("01.01", "one"), &base, SilentProgress)
            .unwrap_err()
            .to_string()
            .contains("lock")
    );
    assert!(recover(&base).unwrap_err().to_string().contains("lock"));
    drop(guard);
    recover(&base).unwrap();
}

#[test]
fn separate_preview_shares_the_installation_lock_during_the_scan() {
    struct ObserveScan<'a> {
        base: &'a Path,
        scanned: AtomicBool,
    }
    impl ExtractProgress for ObserveScan<'_> {
        fn phase(&self, name: &str) {
            if name == "Checking installed update" {
                assert!(merge_status(self.base).unwrap().is_none());
                assert!(Layout::open_locked_existing(self.base).is_err());
                self.scanned.store(true, Ordering::Relaxed);
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "old"), &base, SilentProgress).unwrap();
    let next = package("01.02", "new");
    let writer = Layout::open_locked_existing(&base).unwrap();
    assert!(plan(&next, &base).unwrap_err().to_string().contains("lock"));
    drop(writer);

    let progress = ObserveScan {
        base: &base,
        scanned: AtomicBool::new(false),
    };
    plan_with_mode(&next, &base, InstallMode::Separate, &progress).unwrap();
    assert!(progress.scanned.load(Ordering::Relaxed));
    Layout::open_locked_existing(&base).unwrap();
}

#[test]
fn separate_status_preserves_structured_diagnostics_while_a_writer_holds_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let writer = Layout::open_for_write(&base).unwrap();

    // Status previously returned a report here, allowing --json callers to
    // receive an actionable issue with exit 3 while an update is in progress.
    let report = status(&base, SilentProgress)
        .expect("a busy separate installation must still produce a status report");
    assert_eq!(report.title_id, "CUSA00000");
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("in progress"))
    );

    drop(writer);
    assert!(status(&base, SilentProgress).unwrap().issues.is_empty());
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_update_metadata_and_state() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("important"), b"KEEP").unwrap();
    symlink(&outside, active(&base)).unwrap();
    assert!(install(&package("01.01", "one"), &base, SilentProgress).is_err());
    fs::remove_file(active(&base)).unwrap();
    // The root may have been created during refusal, but no outside files changed.
    fs::remove_dir_all(manager(&base)).unwrap();
    symlink(&outside, manager(&base)).unwrap();
    assert!(recover(&base).is_err());
    assert_eq!(fs::read(outside.join("important")).unwrap(), b"KEEP");
}

#[test]
fn io_failure_during_activation_recovers_automatically() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "one"), &base, SilentProgress).unwrap();
    for point in ["journal", "retired", "previous", "activated", "state"] {
        transaction::ERROR_AT.with(|f| f.set(Some(point)));
        let error = install(&package("01.02", "two"), &base, SilentProgress).unwrap_err();
        transaction::ERROR_AT.with(|f| f.set(None));
        assert!(matches!(error, InstallError::Io { .. }));
        assert_eq!(version(&base), "01.01");
        assert!(!manager(&base).join("journal.json").exists());
        assert!(!manager(&base).join("staging").exists());
    }
    rollback(&base).unwrap();
    assert!(!active(&base).exists());
}

#[derive(Default)]
struct Warnings(Mutex<Vec<String>>);
impl ExtractProgress for Warnings {
    fn warning(&self, message: &str) {
        self.0.lock().unwrap().push(message.into());
    }
}
impl Warnings {
    fn assert_committed_warning(&self) {
        let warnings = self.0.lock().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("committed"));
        assert!(warnings[0].contains("simulated write failure"));
    }
}

#[test]
fn final_sync_failure_reports_success_for_committed_installs() {
    for existing in [0, 1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        let base = base_game(tmp.path());
        if existing >= 1 {
            install(&package("01.01", "one"), &base, SilentProgress).unwrap();
        }
        if existing >= 2 {
            install(&package("01.02", "two"), &base, SilentProgress).unwrap();
        }
        let warnings = Warnings::default();
        transaction::ERROR_AT.with(|f| f.set(Some("final_sync")));
        let result = install(&package("01.03", "three"), &base, &warnings);
        transaction::ERROR_AT.with(|f| f.set(None));
        assert_eq!(result.unwrap().update_version, "01.03");
        warnings.assert_committed_warning();
        assert_eq!(version(&base), "01.03");
        assert!(!manager(&base).join("journal.json").exists());
        recover(&base).unwrap();
        assert_eq!(version(&base), "01.03");
        rollback(&base).unwrap();
        if existing == 0 {
            assert!(!active(&base).exists());
        } else {
            assert_eq!(
                version(&base),
                if existing == 1 { "01.01" } else { "01.02" }
            );
        }
    }
}

#[test]
fn final_sync_failure_reports_success_for_committed_rollbacks() {
    for existing in [1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        let base = base_game(tmp.path());
        install(&package("01.01", "one"), &base, SilentProgress).unwrap();
        if existing == 2 {
            install(&package("01.02", "two"), &base, SilentProgress).unwrap();
        }
        let warnings = Warnings::default();
        transaction::ERROR_AT.with(|f| f.set(Some("final_sync")));
        let result = rollback_with_progress::<&Warnings>(&base, &warnings);
        transaction::ERROR_AT.with(|f| f.set(None));
        result.unwrap();
        warnings.assert_committed_warning();
        assert!(!manager(&base).join("journal.json").exists());
        recover(&base).unwrap();
        if existing == 1 {
            assert!(!active(&base).exists());
        } else {
            assert_eq!(version(&base), "01.01");
        }
        assert!(rollback(&base).is_err(), "the rollback slot was consumed");
    }
}

#[test]
fn final_sync_failure_reports_success_for_completed_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "one"), &base, SilentProgress).unwrap();
    interrupted("activated", || {
        let _ = install(&package("01.02", "two"), &base, SilentProgress);
    });

    let warnings = Warnings::default();
    transaction::ERROR_AT.with(|f| f.set(Some("final_sync")));
    let result = recover_with_progress(&base, &warnings);
    transaction::ERROR_AT.with(|f| f.set(None));
    result.unwrap();
    warnings.assert_committed_warning();
    assert_eq!(version(&base), "01.01");
    assert!(!manager(&base).join("journal.json").exists());
    assert!(!manager(&base).join("staging").exists());
    recover(&base).unwrap();
    assert_eq!(version(&base), "01.01");
    rollback(&base).unwrap();
    assert!(!active(&base).exists());
}

#[test]
fn protects_modified_backups_and_rejects_base_path_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    fs::create_dir(base.join("directory")).unwrap();
    assert!(plan(&package("01.01", "directory"), &base).is_err());
    install(&package("01.01", "one"), &base, SilentProgress).unwrap();
    install(&package("01.02", "two"), &base, SilentProgress).unwrap();
    fs::write(manager(&base).join("previous/one"), b"MODIFIED").unwrap();
    assert!(rollback(&base).is_err());
    assert!(install(&package("01.03", "three"), &base, SilentProgress).is_err());
    assert_eq!(
        fs::read(manager(&base).join("previous/one")).unwrap(),
        b"MODIFIED"
    );
    assert_eq!(version(&base), "01.02");
}

#[test]
fn retains_unknown_metadata_and_rejects_reserved_paths_and_insufficient_space() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    let mut bytes = update("01.01", "file", b"NEW");
    be32(&mut bytes, 0x1000, 0xfeedcafe);
    let mut planned = plan(&Pkg::parse(bytes).unwrap(), &base).unwrap();
    assert!(
        planned
            .files
            .iter()
            .any(|f| f.path == "sce_sys/entry_FEEDCAFE.bin")
    );
    for name in [".orbis-install.json", "NUL", "bad.", "bad:stream"] {
        assert!(plan(&package("01.01", name), &base).is_err());
    }
    planned.available_bytes = planned.required_free_bytes - 1;
    assert!(
        planned
            .check_space()
            .unwrap_err()
            .to_string()
            .contains("insufficient free space")
    );
    planned.available_bytes = planned.required_free_bytes;
    assert!(planned.check_space().is_ok());
    assert!(!active(&base).exists());
}

#[test]
fn diagnostics_and_installation_agree_on_invalid_managed_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    let base = base_game(tmp.path());
    install(&package("01.01", "base.txt"), &base, SilentProgress).unwrap();
    let path = active(&base).join(storage::MANIFEST);
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let next = package("01.02", "base.txt");
    for defect in ["duplicate", "reordered", "identity"] {
        let mut manifest = original.clone();
        match defect {
            "duplicate" => {
                let files = manifest["files"].as_array_mut().unwrap();
                files.push(files[0].clone());
            }
            "reordered" => manifest["files"].as_array_mut().unwrap().reverse(),
            "identity" => manifest["title_id"] = "CUSA99999".into(),
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let (report, offer) = status_with_rollback(&base, SilentProgress).unwrap();
        assert!(!report.issues.is_empty(), "{defect}");
        assert!(offer.is_none(), "{defect}");
        assert!(
            report.modified_files.is_empty(),
            "file contents did not change"
        );
        assert!(plan(&next, &base).is_err(), "{defect}");
    }
    fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
    fs::write(active(&base).join("base.txt"), b"EDITED").unwrap();
    let (report, offer) = status_with_rollback(&base, SilentProgress).unwrap();
    assert_eq!(report.modified_files, ["base.txt"]);
    assert!(offer.is_none());
    assert!(plan(&next, &base).is_err());
}

#[test]
fn inventory_rejects_a_file_truncated_during_hashing() {
    struct Truncate(PathBuf);
    impl ExtractProgress for Truncate {
        fn bytes_processed(&self, _: u64) {
            fs::OpenOptions::new()
                .write(true)
                .open(&self.0)
                .unwrap()
                .set_len(0)
                .unwrap();
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("file");
    fs::write(&path, vec![0; 2 * 1024 * 1024]).unwrap();
    let dir = Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap();
    let error = storage::inventory(&dir, &Truncate(path)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("file changed during verification")
    );
}
