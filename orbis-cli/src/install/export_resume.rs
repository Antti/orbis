//! Preview and execution share a read-only plan. Only execution under the
//! installation lock may reclaim interrupted copies or publish new files.
use super::super::{
    FilesystemPlan,
    directory::{self, DirectoryIssueKind, DirectoryReport, VerificationTarget},
};
use super::recovery::{self, Checkpoint, Journal, Recovery, RecoveryGuard};
use super::*;
use crate::fs_output::{PublicationOps, StagedNewFile};
use std::collections::BTreeSet;

pub(super) fn run(
    prepared: &PreparedExport,
    destination: &ExportDestination,
    manager: &Dir,
    mut manifest: ExportManifest,
    progress: &impl ExtractProgress,
) -> Result<(Dir, ExportManifest, DirectoryReport)> {
    let remaining = inspect_remaining(prepared, &manifest, destination, Some(manager), progress)?;
    remaining.filesystem.require_space()?;
    let ExportDestination { parent, name, .. } = destination;
    let target = VerificationTarget::Resuming { parent, name };
    let (dir, final_scan) = match remaining.destination {
        Destination::Verified(dir, report) => {
            if report.complete {
                manifest.complete = true;
                return Ok((dir, manifest, report));
            }
            // Only the completion marker is pending. No payload will change
            // after the scan performed under the installation lock.
            (dir, Some(report))
        }
        Destination::New => {
            parent.create_dir(name)?;
            let dir = storage::open_dir_nofollow(parent, name)?;
            storage::write_json(&dir, directory::MANIFEST, &manifest)?;
            (dir, None)
        }
        Destination::Repair(dir) => {
            // A formerly complete export is missing files or directories.
            // Mark it incomplete before exposing any repairs.
            manifest.complete = true;
            target.check_destination(&dir, &manifest, progress)?;
            manifest.complete = false;
            storage::write_json(&dir, directory::MANIFEST, &manifest)?;
            (dir, None)
        }
        Destination::Incomplete(dir, recovery) => {
            if let Some(recovery) = recovery {
                let guard = RecoveryGuard {
                    target: &target,
                    dir: &dir,
                    manifest: &manifest,
                };
                recovery.remove(&guard, progress)?;
                // Quotas, snapshots or extra links can keep deleted blocks allocated.
                space(&destination.path(), &manifest, &remaining.missing, 0)?.require_space()?;
            }
            // Keep the existing intent record intact throughout recovery.
            target.check_destination(&dir, &manifest, progress)?;
            (dir, None)
        }
    };
    let journal = Journal::new(manager, &dir)?;
    if final_scan.is_none() {
        for path in &manifest.directories {
            dir.create_dir_all(path)?;
        }
        progress.phase("Resuming merged export");
        progress.bytes_total(remaining.work.remaining_bytes);
        for record in &manifest.files {
            check_cancelled(progress)?;
            if remaining.missing.contains(&record.path) {
                copy_missing(
                    prepared,
                    &dir,
                    record,
                    &journal,
                    progress,
                    PublicationOps::SYSTEM,
                )?;
            }
        }
    }
    // A crash may have preceded the directory flush, even for a clean tree.
    for path in manifest.directories.iter().rev() {
        check_cancelled(progress)?;
        storage::sync_dir(&storage::open_checked_dir(&dir, Path::new(path))?)?;
    }
    let mut verified = match final_scan {
        Some(report) => report,
        None => target.verify(&dir, &manifest, progress)?,
    };
    if let Some(issue) = verified.issues.first() {
        return Err(invalid(format!(
            "export destination failed verification before completion: {} {}",
            issue.kind, issue.path
        )));
    }
    journal.clear()?;
    target.check_destination(&dir, &manifest, progress)?;
    manifest.complete = true;
    storage::write_json(&dir, directory::MANIFEST, &manifest)?;
    storage::sync_dir(parent)?;
    verified.complete = true;
    Ok((dir, manifest, verified))
}

pub(super) fn copy_missing(
    prepared: &PreparedExport,
    root: &Dir,
    record: &FileRecord,
    journal: &Journal<'_>,
    progress: &impl ExtractProgress,
    ops: PublicationOps,
) -> Result<()> {
    let entry = &prepared.entries[&record.path.to_ascii_lowercase()];
    let (source, _) = prepared.source(entry)?;
    let (parent, name) = recovery::open_parent(root, Path::new(&record.path))?;
    let mut stage = StagedNewFile::create(parent, recovery::PREFIX, name, &OpenOptions::new())?;
    let temporary = stage.temporary().to_owned();
    let mut checkpoint = None;
    copy_into_file(
        source,
        entry,
        Some(record),
        stage.file_mut(),
        progress,
        |file| {
            let created = Checkpoint::staged(&record.path, &temporary, file)?;
            journal.record(&created)?;
            checkpoint = Some(created);
            Ok(())
        },
    )?;
    stage
        .publish_tracking(
            ops,
            || {
                if progress.is_cancelled() {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            },
            |file| {
                let mut created = checkpoint.expect("copy records even empty files");
                created.fallback(file)?;
                journal.record(&created)
            },
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted && progress.is_cancelled() {
                super::super::InstallError::from(ExtractError::Cancelled)
            } else {
                error.into()
            }
        })
}

enum Destination {
    New,
    Verified(Dir, DirectoryReport),
    Repair(Dir),
    Incomplete(Dir, Option<Box<Recovery>>),
}

pub(super) struct RemainingExport {
    pub filesystem: FilesystemPlan,
    pub work: ResumePlan,
    destination: Destination,
    missing: BTreeSet<String>,
}

pub(super) fn inspect_remaining(
    prepared: &PreparedExport,
    manifest: &ExportManifest,
    destination: &ExportDestination,
    manager: Option<&Dir>,
    progress: &impl ExtractProgress,
) -> Result<RemainingExport> {
    let (existing, missing) =
        inspect_destination(prepared, manifest, destination, manager, progress)?;
    let filesystem = match &existing {
        Destination::Verified(_, report) if report.complete => {
            FilesystemPlan::read_only(&destination.path())?
        }
        Destination::New => space(&destination.parent_path, manifest, &missing, 0)?,
        Destination::Incomplete(_, Some(recovery)) => space(
            &destination.path(),
            manifest,
            &missing,
            recovery.reclaimable(),
        )?,
        _ => space(&destination.path(), manifest, &missing, 0)?,
    };
    let mut work = ResumePlan {
        reusable_files: manifest.files.len(),
        remaining_files: 0,
        remaining_bytes: 0,
    };
    for file in manifest.files.iter().filter(|f| missing.contains(&f.path)) {
        work.reusable_files -= 1;
        work.remaining_files += 1;
        work.remaining_bytes += file.bytes;
    }
    Ok(RemainingExport {
        filesystem,
        work,
        destination: existing,
        missing,
    })
}

fn inspect_destination(
    prepared: &PreparedExport,
    manifest: &ExportManifest,
    destination: &ExportDestination,
    manager: Option<&Dir>,
    progress: &impl ExtractProgress,
) -> Result<(Destination, BTreeSet<String>)> {
    let ExportDestination { parent, name, .. } = destination;
    if !storage::exists(parent, name)? {
        let missing = manifest.files.iter().map(|f| f.path.clone()).collect();
        return Ok((Destination::New, missing));
    }
    let dir = storage::open_dir_nofollow(parent, name)?;
    let mut previous = directory::read_manifest(&dir, progress)?;
    let complete = std::mem::take(&mut previous.complete);
    if &previous != manifest {
        return Err(invalid(
            "resume sources or manifest changed; choose a new output directory",
        ));
    }
    previous.complete = complete;
    let target = VerificationTarget::Resuming { parent, name };
    let verified = target.verify_read_manifest(&dir, &previous, progress)?;
    let mut missing = BTreeSet::new();
    if verified.issues.is_empty() {
        return Ok((Destination::Verified(dir, verified), missing));
    }

    let mut conflicts = Vec::new();
    for issue in verified.issues {
        if issue.kind == DirectoryIssueKind::Missing {
            missing.insert(issue.path);
        } else {
            conflicts.push(issue);
        }
    }
    let guard = RecoveryGuard {
        target: &target,
        dir: &dir,
        manifest: &previous,
    };
    let recovery = Recovery::inspect(
        &guard,
        prepared,
        manager.filter(|_| !complete),
        &conflicts,
        progress,
    )?;
    if complete {
        return Ok((Destination::Repair(dir), missing));
    }
    if let Some(path) = recovery.as_ref().and_then(Recovery::target) {
        missing.insert(path.to_owned());
    }
    Ok((
        Destination::Incomplete(dir, recovery.map(Box::new)),
        missing,
    ))
}

fn space(
    volume: &Path,
    manifest: &ExportManifest,
    missing: &BTreeSet<String>,
    reclaimable: u64,
) -> Result<FilesystemPlan> {
    FilesystemPlan::inspect_with_reclaimable(
        volume,
        manifest
            .files
            .iter()
            .filter(|f| missing.contains(&f.path))
            .map(|f| f.bytes),
        manifest.files.len() + manifest.directories.len(),
        reclaimable,
    )
}
