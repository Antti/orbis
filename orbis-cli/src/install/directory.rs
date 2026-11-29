//! Portable export inventories. These hashes detect changes, not authenticity.
use super::{GameTarget, InstallationStatus, Result, SeparateRollback, invalid, storage};
use crate::ExtractProgress;
use crate::fs_output::directory_identity;
use crate::inventory::FileRecord;
pub use crate::inventory::{DirectoryIssue, DirectoryIssueKind};
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(super) const MANIFEST: &str = ".orbis-export.json";

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportManifest {
    pub schema_version: u32,
    pub title_id: String,
    pub content_id: String,
    pub base_version: String,
    pub update_version: Option<String>,
    pub complete: bool,
    pub directories: Vec<String>,
    pub files: Vec<FileRecord>,
}

#[derive(Debug, Serialize)]
pub struct DirectoryReport {
    pub schema_version: u32,
    pub title_id: String,
    pub base_version: String,
    pub update_version: Option<String>,
    pub complete: bool,
    pub checked_files: usize,
    pub issues: Vec<DirectoryIssue>,
}

/// The export selected for a later read-only check. No open handle keeps the drive busy.
#[derive(Debug, Clone)]
pub struct OpenedExport {
    path: PathBuf,
    identity: (u64, u64),
    content_id: String,
    pub title_id: String,
    base_version: String,
    update_version: Option<String>,
    pub complete: bool,
}

impl OpenedExport {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> &str {
        self.update_version.as_deref().unwrap_or(&self.base_version)
    }

    pub fn is_base_only(&self) -> bool {
        self.update_version.is_none()
    }

    fn open_selected(&self, path: &Path) -> Result<Dir> {
        let dir = Dir::open_ambient_dir(path, ambient_authority())?;
        if directory_identity(&dir)? != self.identity {
            return Err(invalid(
                "The export folder changed. Refresh the folder before continuing.",
            ));
        }
        Ok(dir)
    }

    fn selected_manifest(&self, dir: &Dir) -> Result<ExportManifest> {
        let manifest = read_manifest(dir)?;
        if manifest.content_id != self.content_id
            || manifest.title_id != self.title_id
            || manifest.base_version != self.base_version
            || manifest.update_version != self.update_version
        {
            return Err(invalid(
                "The selected export changed. Refresh the folder before continuing.",
            ));
        }
        Ok(manifest)
    }

    /// Inspect installation state adjacent to the selected export, including a separate update.
    pub fn installation_status(
        &self,
        progress: &impl ExtractProgress,
    ) -> Result<(GameTarget, InstallationStatus, Option<SeparateRollback>)> {
        let target = GameTarget::open(self.path.canonicalize()?);
        let dir = self.open_selected(&target.path)?;
        let manifest = self.selected_manifest(&dir)?;
        let (status, rollback) = target.status_with_rollback(progress)?;
        check_destination(&self.path, &dir, &manifest)?;
        Ok((target, status, rollback))
    }

    pub fn verify(&mut self, progress: impl ExtractProgress) -> Result<DirectoryReport> {
        let dir = self.open_selected(&self.path)?;
        let manifest = self.selected_manifest(&dir)?;
        let report = verify_at_path(&self.path, &dir, &manifest, &progress)?;
        self.complete = report.complete;
        Ok(report)
    }
}

/// Returns None for a folder without an export manifest. A present but unreadable
/// manifest is an error so that a damaged export is still distinguished from a base game.
pub fn inspect_export(path: &Path) -> Result<Option<OpenedExport>> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    if !storage::exists(&dir, MANIFEST)? {
        return Ok(None);
    }
    let manifest = read_manifest(&dir)?;
    Ok(Some(OpenedExport {
        path: path.to_path_buf(),
        identity: directory_identity(&dir)?,
        content_id: manifest.content_id,
        title_id: manifest.title_id,
        base_version: manifest.base_version,
        update_version: manifest.update_version,
        complete: manifest.complete,
    }))
}

pub(super) fn read_manifest(dir: &Dir) -> Result<ExportManifest> {
    let manifest: ExportManifest =
        crate::inventory::read_json(dir, MANIFEST).map_err(|error| match error {
            crate::inventory::InventoryError::Json { source } => {
                invalid(format!("Invalid {MANIFEST}: {source}"))
            }
            other => other.into(),
        })?;
    if manifest.schema_version != 1 {
        return Err(invalid("unsupported export manifest version"));
    }
    let mut paths = BTreeMap::new();
    for (path, directory) in manifest
        .directories
        .iter()
        .map(|p| (p, true))
        .chain(manifest.files.iter().map(|f| (&f.path, false)))
    {
        storage::validate_path(path)?;
        if paths
            .insert(path.to_ascii_lowercase(), (path, directory))
            .is_some()
        {
            return Err(invalid("duplicate or case-colliding export manifest path"));
        }
    }
    for (path, _) in paths.values() {
        let mut ancestor = Path::new(path).parent();
        while let Some(parent) = ancestor.filter(|p| !p.as_os_str().is_empty()) {
            let name = parent
                .to_str()
                .ok_or_else(|| invalid("invalid manifest path"))?;
            if !matches!(paths.get(&name.to_ascii_lowercase()), Some((stored, true)) if stored.as_str() == name)
            {
                return Err(invalid(
                    "manifest omits a parent directory or uses a file as a directory",
                ));
            }
            ancestor = parent.parent();
        }
    }
    for file in &manifest.files {
        if file.sha256.len() != 64
            || !file
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid("invalid SHA-256 in export manifest"));
        }
    }
    Ok(manifest)
}

/// Read-only verification against the export's manifest. A modified manifest is
/// not authenticated; retain a trusted copy externally when provenance matters.
pub fn verify_directory(path: &Path, progress: impl ExtractProgress) -> Result<DirectoryReport> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    let manifest = read_manifest(&dir)?;
    verify_at_path(path, &dir, &manifest, &progress)
}

fn verify_at_path(
    path: &Path,
    dir: &Dir,
    manifest: &ExportManifest,
    progress: &impl ExtractProgress,
) -> Result<DirectoryReport> {
    let report = verify_open_directory(dir, manifest, progress)?;
    check_destination(path, dir, manifest)?;
    Ok(report)
}

pub(super) fn check_destination(path: &Path, dir: &Dir, manifest: &ExportManifest) -> Result<()> {
    let current = Dir::open_ambient_dir(path, ambient_authority())?;
    if directory_identity(&current)? != directory_identity(dir)? {
        return Err(invalid(
            "export destination changed before verification completed",
        ));
    }
    if read_manifest(&current)? != *manifest {
        return Err(invalid(
            "export manifest changed before verification completed",
        ));
    }
    Ok(())
}

pub(super) fn verify_open_directory(
    dir: &Dir,
    manifest: &ExportManifest,
    progress: &impl ExtractProgress,
) -> Result<DirectoryReport> {
    progress.phase("Verifying exported files");
    let verification = crate::inventory::verify_tree(
        dir,
        &manifest.files,
        &manifest.directories,
        progress,
        |current, name, path| Ok(path == MANIFEST || crate::inventory::apple_double(current, name)?),
    )?;
    Ok(DirectoryReport {
        schema_version: 1,
        title_id: manifest.title_id.clone(),
        base_version: manifest.base_version.clone(),
        update_version: manifest.update_version.clone(),
        complete: manifest.complete,
        checked_files: verification.checked_files,
        issues: verification.issues,
    })
}
