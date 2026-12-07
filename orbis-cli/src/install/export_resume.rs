use super::super::directory::{self, DirectoryIssueKind};
use super::*;
use crate::fs_output::StagedNewFile;
use std::collections::BTreeSet;

const RESUME_TEMP_PREFIX: &str = ".orbis-resume-";
const MANIFEST_TEMP_PREFIX: &str = ".write-";
const TEMP_SUFFIX: &str = ".tmp";

pub(super) fn run(
    prepared: &PreparedExport,
    destination: &ExportDestination,
    mut manifest: directory::ExportManifest,
    progress: &impl ExtractProgress,
) -> Result<(Dir, directory::ExportManifest)> {
    let remaining = inspect_remaining(&manifest, destination, progress)?;
    remaining.filesystem.require_space()?;
    let missing = remaining.missing;
    let parent = &destination.parent;
    let name = &destination.name;
    let dir = match remaining.directory {
        Some(dir) => dir,
        None => {
            parent.create_dir(name)?;
            parent.open_dir(name)?
        }
    };
    remove_stale_temporaries(&dir, &remaining.stale_temporaries, progress)?;
    // Record intent before exposing any game files. A crash before this write
    // leaves an unowned empty directory that resume refuses to adopt.
    storage::write_json(&dir, directory::MANIFEST, &manifest)?;
    for path in &manifest.directories {
        dir.create_dir_all(path)?;
    }
    progress.phase("Resuming merged export");
    progress.bytes_total(
        manifest
            .files
            .iter()
            .filter(|f| missing.contains(&f.path))
            .map(|f| f.bytes)
            .sum(),
    );
    for record in &manifest.files {
        check_cancelled(progress)?;
        if !missing.contains(&record.path) {
            continue;
        }
        let entry = &prepared.entries[&record.path.to_ascii_lowercase()];
        let (source, _) = prepared.source(entry)?;
        let rel = Path::new(&record.path);
        let file_name = rel
            .file_name()
            .ok_or_else(|| invalid(format!("invalid resume file path: {}", record.path)))?;
        let leaf = storage::open_checked_dir(&dir, rel.parent().unwrap_or(Path::new(".")))?;
        let staged = StagedNewFile::new(leaf, RESUME_TEMP_PREFIX, file_name)?;
        copy_file(
            source,
            staged.parent(),
            entry,
            Some(record),
            staged.temporary(),
            progress,
        )?;
        staged
            .publish(|| {
                if progress.is_cancelled() {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            })
            .map_err(|e| {
                if e.kind() == io::ErrorKind::Interrupted && progress.is_cancelled() {
                    super::super::InstallError::from(ExtractError::Cancelled)
                } else {
                    e.into()
                }
            })?;
    }
    for path in manifest.directories.iter().rev() {
        storage::sync_dir(&storage::open_checked_dir(&dir, Path::new(path))?)?;
    }
    check_cancelled(progress)?;
    manifest.complete = true;
    storage::write_json(&dir, directory::MANIFEST, &manifest)?;
    storage::sync_dir(parent)?;
    Ok((dir, manifest))
}

pub(super) struct RemainingExport {
    pub filesystem: super::super::FilesystemPlan,
    directory: Option<Dir>,
    missing: BTreeSet<String>,
    stale_temporaries: Vec<String>,
}

impl RemainingExport {
    pub fn work(&self, manifest: &directory::ExportManifest) -> ResumePlan {
        let mut remaining_files = 0;
        let mut remaining_bytes = 0;
        for file in &manifest.files {
            if self.missing.contains(&file.path) {
                remaining_files += 1;
                remaining_bytes += file.bytes;
            }
        }
        ResumePlan {
            reusable_files: manifest.files.len() - remaining_files,
            remaining_files,
            remaining_bytes,
        }
    }
}

pub(super) fn inspect_remaining(
    manifest: &directory::ExportManifest,
    destination: &ExportDestination,
    progress: &impl ExtractProgress,
) -> Result<RemainingExport> {
    let ExportDestination { parent, name, .. } = destination;
    let (existing_dir, missing, stale_temporaries): (_, BTreeSet<String>, Vec<String>) =
        if storage::exists(parent, name)? {
            storage::require_directory(parent, name)?;
            let dir = parent.open_dir(name)?;
            let mut previous = directory::read_manifest(&dir, progress)?;
            let was_complete = previous.complete;
            previous.complete = false;
            if &previous != manifest {
                return Err(invalid(
                    "resume sources or manifest changed; choose a new output directory",
                ));
            }
            let verification = directory::verify_files(&dir, manifest, progress)?;
            let mut missing = BTreeSet::new();
            let mut stale_temporaries = Vec::new();
            for issue in verification.issues {
                match issue.kind {
                    DirectoryIssueKind::Missing => {
                        missing.insert(issue.path);
                    }
                    DirectoryIssueKind::Unexpected
                        if !was_complete && is_leftover_resume_temp(&dir, &issue.path)? =>
                    {
                        stale_temporaries.push(issue.path);
                    }
                    _ => {
                        return Err(invalid(format!(
                            "resume refuses {} file {}; preserve or remove the conflict before retrying",
                            issue.kind, issue.path
                        )));
                    }
                }
            }
            (Some(dir), missing, stale_temporaries)
        } else {
            (
                None,
                manifest.files.iter().map(|f| f.path.clone()).collect(),
                Vec::new(),
            )
        };
    let volume = if existing_dir.is_some() {
        destination.path()
    } else {
        destination.parent_path.clone()
    };
    let filesystem = super::super::FilesystemPlan::inspect(
        &volume,
        manifest
            .files
            .iter()
            .filter(|f| missing.contains(&f.path))
            .map(|f| f.bytes),
        manifest.files.len() + manifest.directories.len(),
    )?;
    Ok(RemainingExport {
        filesystem,
        missing,
        directory: existing_dir,
        stale_temporaries,
    })
}

fn is_hex_temp(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(TEMP_SUFFIX))
        .is_some_and(|hex| {
            hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn is_leftover_resume_temp(dir: &Dir, path: &str) -> Result<bool> {
    let rel = Path::new(path);
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    let is_root = rel.parent().is_none_or(|p| p.as_os_str().is_empty());
    if !is_hex_temp(name, RESUME_TEMP_PREFIX)
        && !(is_root && is_hex_temp(name, MANIFEST_TEMP_PREFIX))
    {
        return Ok(false);
    }
    let parent = storage::open_checked_dir(dir, rel.parent().unwrap_or(Path::new(".")))?;
    match parent.symlink_metadata(name) {
        Ok(meta) => Ok(meta.is_file()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn remove_stale_temporaries(
    dir: &Dir,
    stale_temporaries: &[String],
    progress: &impl ExtractProgress,
) -> Result<()> {
    for stale in stale_temporaries {
        check_cancelled(progress)?;
        let rel = Path::new(stale);
        let name = rel
            .file_name()
            .ok_or_else(|| invalid("invalid resume temporary path"))?;
        let parent = storage::open_checked_dir(dir, rel.parent().unwrap_or(Path::new(".")))?;
        match parent.symlink_metadata(name) {
            Ok(meta) if meta.is_file() => match parent.remove_file(name) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            },
            Ok(_) => {
                return Err(invalid(format!("resume temporary changed type: {stale}")));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}
