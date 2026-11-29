//! Portable export inventories. These hashes detect changes, not authenticity.
use super::{InstallError, Result, invalid, storage};
use crate::ExtractProgress;
use crate::fs_output::directory_identity;
use crate::inventory::FileRecord;
pub use crate::inventory::{DirectoryIssue, DirectoryIssueKind};
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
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

/// The selected copy, including its directory identity when the manifest is damaged.
#[derive(Debug, Clone)]
pub struct OpenedExport {
    path: PathBuf,
    identity: (u64, u64),
    summary: std::result::Result<ExportSummary, Arc<InstallError>>,
}

#[derive(Debug, Clone)]
pub struct ExportSummary {
    pub title_id: String,
    base_version: String,
    update_version: Option<String>,
    pub complete: bool,
    fingerprint: [u8; 32],
}

impl ExportManifest {
    fn inventory_fingerprint(&self) -> Result<[u8; 32]> {
        // Resume rewrites only the completion flag. All inventory fields stay bound.
        crate::inventory::fingerprint(&(
            self.schema_version,
            &self.title_id,
            &self.content_id,
            &self.base_version,
            &self.update_version,
            &self.directories,
            &self.files,
        ))
        .map_err(Into::into)
    }
}

impl ExportSummary {
    pub fn version(&self) -> &str {
        self.update_version.as_deref().unwrap_or(&self.base_version)
    }

    pub fn is_base_only(&self) -> bool {
        self.update_version.is_none()
    }

    fn check(&self, manifest: &ExportManifest) -> Result<()> {
        if manifest.inventory_fingerprint()? != self.fingerprint {
            return Err(invalid(
                "The export inventory changed. Use Refresh on the Exported game screen to select the current copy.",
            ));
        }
        Ok(())
    }
}

impl OpenedExport {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn summary(&self) -> std::result::Result<&ExportSummary, &InstallError> {
        self.summary.as_ref().map_err(Arc::as_ref)
    }

    fn check_identity(&self, dir: &Dir) -> Result<()> {
        if directory_identity(dir)? != self.identity {
            return Err(invalid(
                "The export folder changed. Use Refresh on the Exported game screen to select the current copy.",
            ));
        }
        Ok(())
    }

    fn selected_manifest(&self, dir: &Dir) -> Result<ExportManifest> {
        self.check_identity(dir)?;
        let summary = self
            .summary()
            .map_err(|_| invalid("Use Refresh to reopen the repaired export manifest."))?;
        let manifest = read_manifest(dir)?;
        summary.check(&manifest)?;
        Ok(manifest)
    }

    // Recovery is also available for an export opened with an unreadable manifest.
    pub(super) fn installation_completion(&self, dir: &Dir) -> Result<Option<bool>> {
        if self.summary.is_err() {
            self.check_identity(dir)?;
            return Ok(None);
        }
        Ok(Some(self.selected_manifest(dir)?.complete))
    }

    pub(super) fn bind_install_path(&mut self, resolved: &Path) -> Result<()> {
        let dir = Dir::open_ambient_dir(resolved, ambient_authority())?;
        self.installation_completion(&dir)?;
        resolved.clone_into(&mut self.path);
        Ok(())
    }

    pub(super) fn require_complete(&self, dir: &Dir) -> Result<ExportManifest> {
        let manifest = self.selected_manifest(dir)?;
        if !manifest.complete {
            return Err(invalid(
                "The selected export is incomplete. Resume the export before using it as a base game.",
            ));
        }
        Ok(manifest)
    }

    pub(super) fn set_completion(&mut self, complete: bool) {
        if let Ok(summary) = &mut self.summary {
            summary.complete = complete;
        }
    }

    pub fn verify(&mut self, progress: impl ExtractProgress) -> Result<DirectoryReport> {
        let dir = Dir::open_ambient_dir(&self.path, ambient_authority())?;
        let manifest = self.selected_manifest(&dir)?;
        let report = verify_at_path(&self.path, &dir, &manifest, &progress)?;
        self.set_completion(report.complete);
        Ok(report)
    }
}

/// A present manifest identifies an export even if its inventory cannot be read.
pub fn inspect_export(path: &Path) -> Result<Option<OpenedExport>> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    if !storage::exists(&dir, MANIFEST)? {
        return Ok(None);
    }
    let summary = read_manifest(&dir).and_then(|manifest| {
        Ok(ExportSummary {
            fingerprint: manifest.inventory_fingerprint()?,
            title_id: manifest.title_id,
            base_version: manifest.base_version,
            update_version: manifest.update_version,
            complete: manifest.complete,
        })
    });
    Ok(Some(OpenedExport {
        path: path.to_path_buf(),
        identity: directory_identity(&dir)?,
        summary: summary.map_err(Arc::new),
    }))
}

pub(super) fn read_manifest(dir: &Dir) -> Result<ExportManifest> {
    let manifest: ExportManifest = storage::read_json(dir, MANIFEST)?;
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

pub(super) fn verify_at_path(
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
