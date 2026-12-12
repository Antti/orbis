//! Preview and execution share a read-only plan. Only execution under the
//! installation lock may reclaim interrupted copies or publish new files.
use super::super::{
    FilesystemPlan,
    directory::{self, DirectoryIssueKind, DirectoryReport, VerificationTarget},
};
use super::recovery::{self, Checkpoint, Journal, Recovery};
use super::*;
use crate::fs_output::StagedNewFile;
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
    let dir = match remaining.destination {
        Destination::Complete(dir, verified) => {
            manifest.complete = true;
            return Ok((dir, manifest, verified));
        }
        Destination::Interrupted(dir, recovery) => {
            recovery.remove(&dir, progress)?;
            // Quotas, snapshots or extra links can keep deleted blocks allocated.
            space(&destination.path(), &manifest, &remaining.missing, 0)?.require_space()?;
            dir
        }
        Destination::Existing(dir) => dir,
        Destination::New => {
            parent.create_dir(name)?;
            storage::open_dir_nofollow(parent, name)?
        }
    };
    let journal = Journal::new(manager, &dir)?;
    // Record intent before exposing game files. An empty directory without
    // this manifest cannot be adopted by a later resume.
    storage::write_json(&dir, directory::MANIFEST, &manifest)?;
    for path in &manifest.directories {
        dir.create_dir_all(path)?;
    }
    progress.phase("Resuming merged export");
    progress.bytes_total(remaining.work.remaining_bytes);
    for record in &manifest.files {
        check_cancelled(progress)?;
        if remaining.missing.contains(&record.path) {
            copy_missing(prepared, &dir, record, &journal, progress)?;
        }
    }
    for path in manifest.directories.iter().rev() {
        check_cancelled(progress)?;
        storage::sync_dir(&storage::open_checked_dir(&dir, Path::new(path))?)?;
    }
    let target = VerificationTarget::Resuming { parent, name };
    let mut verified = target.verify(&dir, &manifest, progress)?;
    if let Some(issue) = verified.issues.first() {
        return Err(invalid(format!(
            "export destination failed verification before completion: {} {}",
            issue.kind, issue.path
        )));
    }
    // No staged files remain. A failed cleanup must leave the export retryable.
    journal.clear()?;
    manifest.complete = true;
    storage::write_json(&dir, directory::MANIFEST, &manifest)?;
    storage::sync_dir(parent)?;
    verified.complete = true;
    Ok((dir, manifest, verified))
}

fn copy_missing(
    prepared: &PreparedExport,
    root: &Dir,
    record: &FileRecord,
    journal: &Journal<'_>,
    progress: &impl ExtractProgress,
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
    Complete(Dir, DirectoryReport),
    Existing(Dir),
    Interrupted(Dir, Box<Recovery>),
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
        Destination::Complete(..) => FilesystemPlan::read_only(&destination.path())?,
        Destination::New => space(&destination.parent_path, manifest, &missing, 0)?,
        Destination::Existing(_) => space(&destination.path(), manifest, &missing, 0)?,
        Destination::Interrupted(_, recovery) => space(
            &destination.path(),
            manifest,
            &missing,
            recovery.reclaimable(),
        )?,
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
    let verified = VerificationTarget::Resuming { parent, name }
        .verify_read_manifest(&dir, &previous, progress)?;
    let mut missing = BTreeSet::new();
    if verified.complete && verified.issues.is_empty() {
        return Ok((Destination::Complete(dir, verified), missing));
    }

    let mut conflicts = Vec::new();
    for issue in verified.issues {
        if issue.kind == DirectoryIssueKind::Missing {
            missing.insert(issue.path);
        } else {
            conflicts.push(issue);
        }
    }
    let Some(recovery) = Recovery::inspect(
        &dir,
        prepared,
        manager.filter(|_| !complete),
        &conflicts,
        progress,
    )?
    else {
        return Ok((Destination::Existing(dir), missing));
    };
    if let Some(path) = recovery.target() {
        missing.insert(path.to_owned());
    }
    Ok((Destination::Interrupted(dir, Box::new(recovery)), missing))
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
