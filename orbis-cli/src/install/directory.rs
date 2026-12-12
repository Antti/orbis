//! Portable export inventories. These hashes detect changes, not authenticity.
use super::{InstallError, Result, invalid, storage};
use crate::fs_output::{PinnedDirectory, directory_identity};
pub use crate::inventory::{DirectoryIssue, DirectoryIssueKind};
use crate::inventory::{FileRecord, JsonFile, TreeVerification, check_cancelled};
use crate::{ExtractProgress, SilentProgress};
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    directory: Arc<PinnedDirectory>,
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
    fn inventory_fingerprint(&self, progress: &impl ExtractProgress) -> Result<[u8; 32]> {
        // Resume rewrites only the completion flag. All inventory fields stay bound.
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                self.schema_version,
                &self.title_id,
                &self.content_id,
                &self.base_version,
                &self.update_version,
                self.directories.len(),
                self.files.len(),
            ),
        )?;
        for directory in &self.directories {
            check_cancelled(progress)?;
            serde_json::to_writer(&mut hash, directory)?;
        }
        for file in &self.files {
            check_cancelled(progress)?;
            serde_json::to_writer(&mut hash, file)?;
        }
        Ok(hash.finalize().into())
    }
}

impl ExportSummary {
    pub fn version(&self) -> &str {
        self.update_version.as_deref().unwrap_or(&self.base_version)
    }

    pub fn is_base_only(&self) -> bool {
        self.update_version.is_none()
    }

    fn check(&self, manifest: &ExportManifest, progress: &impl ExtractProgress) -> Result<()> {
        if manifest.inventory_fingerprint(progress)? != self.fingerprint {
            // Preserve the repair diagnostic when the replacement itself is invalid.
            validate_manifest(manifest, progress).map_err(unreadable_manifest)?;
            return Err(invalid(
                "The export inventory changed. Choose the folder again or use Refresh on the Exported game screen.",
            ));
        }
        Ok(())
    }
}

fn unreadable_manifest(source: InstallError) -> InstallError {
    if source.is_cancelled() {
        source
    } else {
        InstallError::UnreadableExportManifest {
            source: Arc::new(source),
        }
    }
}

impl OpenedExport {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn summary(&self) -> std::result::Result<&ExportSummary, &InstallError> {
        self.summary.as_ref().map_err(Arc::as_ref)
    }

    fn selected_manifest(
        &self,
        dir: &Dir,
        progress: &impl ExtractProgress,
    ) -> Result<ExportManifest> {
        check_export_identity(dir, &self.directory)?;
        let summary =
            self.summary
                .as_ref()
                .map_err(|source| InstallError::UnreadableExportManifest {
                    source: Arc::clone(source),
                })?;
        with_current_manifest(
            dir,
            progress,
            || reopen_export(&self.path, &self.directory),
            |read| {
                let manifest = read.map_err(unreadable_manifest)?;
                summary.check(&manifest, progress)?;
                Ok(manifest)
            },
        )?
    }

    // Recovery is also available for an export opened with an unreadable manifest.
    pub(super) fn installation_completion(
        &self,
        dir: &Dir,
        progress: &impl ExtractProgress,
    ) -> Result<Option<bool>> {
        if self.summary.is_err() {
            check_export_identity(dir, &self.directory)?;
            // Any readable inventory means the damaged selection is stale.
            let read = with_current_manifest(
                dir,
                progress,
                || reopen_export(&self.path, &self.directory),
                |read| validate_manifest(&read?, progress),
            )?;
            return match read {
                Ok(()) => Err(invalid(
                    "The export manifest changed. Use Refresh on the Exported game screen before checking installation status again.",
                )),
                Err(error) if error.is_cancelled() => Err(error),
                Err(_) => Ok(None),
            };
        }
        Ok(Some(self.selected_manifest(dir, progress)?.complete))
    }

    pub(super) fn bind_install_path(&mut self, resolved: PathBuf) -> Result<()> {
        let dir = Dir::open_ambient_dir(&resolved, ambient_authority())?;
        check_export_identity(&dir, &self.directory)?;
        self.path = resolved;
        Ok(())
    }

    pub(super) fn require_complete(
        &self,
        dir: &Dir,
        progress: &impl ExtractProgress,
    ) -> Result<ExportManifest> {
        let manifest = self.selected_manifest(dir, progress)?;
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
        let manifest = self.selected_manifest(&dir, &progress)?;
        let report = VerificationTarget::Selected(&self.path).verify(&dir, &manifest, &progress)?;
        self.set_completion(report.complete);
        Ok(report)
    }
}

/// A present manifest identifies an export even if its inventory cannot be read.
pub fn inspect_export(path: &Path) -> Result<Option<OpenedExport>> {
    inspect_export_with_progress(path, &SilentProgress)
}

/// Discover a selected folder's export inventory with cooperative cancellation.
pub fn inspect_export_with_progress(
    path: &Path,
    progress: &impl ExtractProgress,
) -> Result<Option<OpenedExport>> {
    check_cancelled(progress)?;
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    if !storage::exists(&dir, MANIFEST)? {
        check_cancelled(progress)?;
        return Ok(None);
    }
    let directory = PinnedDirectory::new(&dir)?;
    check_export_identity(&dir, &directory)?;
    let summary = with_current_manifest(
        &dir,
        progress,
        || reopen_export(path, &directory),
        |read| {
            let manifest = read?;
            validate_manifest(&manifest, progress)?;
            Ok(ExportSummary {
                fingerprint: manifest.inventory_fingerprint(progress)?,
                title_id: manifest.title_id,
                base_version: manifest.base_version,
                update_version: manifest.update_version,
                complete: manifest.complete,
            })
        },
    )?;
    Ok(Some(OpenedExport {
        path: path.to_path_buf(),
        directory: Arc::new(directory),
        summary: summary.map_err(Arc::new),
    }))
}

pub(super) fn read_manifest(dir: &Dir, progress: &impl ExtractProgress) -> Result<ExportManifest> {
    with_current_manifest(
        dir,
        progress,
        || Ok(dir.try_clone()?),
        |read| {
            let manifest = read?;
            validate_manifest(&manifest, progress)?;
            Ok(manifest)
        },
    )?
}

fn reopen_export(path: &Path, selected: &PinnedDirectory) -> Result<Dir> {
    let current = Dir::open_ambient_dir(path, ambient_authority())?;
    check_export_identity(&current, selected)?;
    Ok(current)
}

fn check_export_identity(dir: &Dir, selected: &PinnedDirectory) -> Result<()> {
    match selected.matches(dir) {
        Ok(true) => Ok(()),
        Ok(false) => Err(invalid(
            "The export folder changed. Choose the folder again or use Refresh on the Exported game screen.",
        )),
        Err(error) => Err(invalid(format!(
            "Cannot confirm the selected export folder ({error}). Choose the folder again or use Refresh on the Exported game screen."
        ))),
    }
}

// A parse error is an observation about a particular file, just like a valid
// inventory. Only deliver either result after checking the displayed directory
// and its current manifest, including time spent validating or fingerprinting.
fn with_current_manifest<T>(
    dir: &Dir,
    progress: &impl ExtractProgress,
    current_directory: impl FnOnce() -> Result<Dir>,
    inspect: impl FnOnce(Result<ExportManifest>) -> T,
) -> Result<T> {
    progress.phase("Reading export manifest");
    check_cancelled(progress)?;
    let changed = || {
        invalid(
            "The export manifest changed while it was being checked. Refresh the export and try again.",
        )
    };
    let mut file = match JsonFile::open(dir, MANIFEST) {
        Ok(file) => file,
        Err(_) => {
            // No file handle to pin (e.g. a symlink or permission failure).
            // Only report damage if the entry is still present and unreadable.
            let current = current_directory()?;
            let error = match JsonFile::open(&current, MANIFEST) {
                Ok(_) => return Err(changed()),
                Err(crate::inventory::InventoryError::Io { source })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(source.into());
                }
                Err(error) => error,
            };
            check_cancelled(progress)?;
            return Ok(inspect(Err(error.into())));
        }
    };
    let read = file.read(progress).map_err(InstallError::from);
    let result = inspect(read);
    check_cancelled(progress)?;
    if !file.contents_match(progress)? || !file.still_current(&current_directory()?, MANIFEST)? {
        return Err(changed());
    }
    check_cancelled(progress)?;
    Ok(result)
}

fn validate_manifest(manifest: &ExportManifest, progress: &impl ExtractProgress) -> Result<()> {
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
        check_cancelled(progress)?;
        storage::validate_path(path)?;
        if paths
            .insert(path.to_ascii_lowercase(), (path, directory))
            .is_some()
        {
            return Err(invalid("duplicate or case-colliding export manifest path"));
        }
    }
    for (path, _) in paths.values() {
        check_cancelled(progress)?;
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
        check_cancelled(progress)?;
        if file.sha256.len() != 64
            || !file
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid("invalid SHA-256 in export manifest"));
        }
    }
    Ok(())
}

/// Read-only verification against the export's manifest. A modified manifest is
/// not authenticated; retain a trusted copy externally when provenance matters.
pub fn verify_directory(path: &Path, progress: impl ExtractProgress) -> Result<DirectoryReport> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    let manifest = read_manifest(&dir, &progress)?;
    VerificationTarget::Selected(path).verify(&dir, &manifest, &progress)
}

pub(super) enum VerificationTarget<'a> {
    /// The caller read the manifest from the selected directory.
    Selected(&'a Path),
    /// An export receipt holds the manifest and directory from publication.
    Published(&'a Path),
    /// The validated parent may itself move. Reopen the leaf without following links.
    Resuming {
        parent: &'a Dir,
        name: &'a std::ffi::OsStr,
    },
}

impl VerificationTarget<'_> {
    pub(super) fn verify(
        &self,
        dir: &Dir,
        manifest: &ExportManifest,
        progress: &impl ExtractProgress,
    ) -> Result<DirectoryReport> {
        if !matches!(self, Self::Selected(_)) {
            self.check_destination(dir, manifest, progress)?;
        }
        self.verify_read_manifest(dir, manifest, progress)
    }

    /// The caller just read and validated the manifest from this handle.
    pub(super) fn verify_read_manifest(
        &self,
        dir: &Dir,
        manifest: &ExportManifest,
        progress: &impl ExtractProgress,
    ) -> Result<DirectoryReport> {
        let files = verify_files(dir, manifest, progress)?;
        self.check_destination(dir, manifest, progress)?;
        check_cancelled(progress)?;
        Ok(DirectoryReport {
            schema_version: 1,
            title_id: manifest.title_id.clone(),
            base_version: manifest.base_version.clone(),
            update_version: manifest.update_version.clone(),
            complete: manifest.complete,
            checked_files: files.checked_files,
            issues: files.issues,
        })
    }

    pub(super) fn check_destination(
        &self,
        dir: &Dir,
        manifest: &ExportManifest,
        progress: &impl ExtractProgress,
    ) -> Result<()> {
        // The expected inventory was validated on selection or built during export.
        // Compare the entire persisted manifest before trusting the scan result.
        with_current_manifest(
            dir,
            progress,
            || self.current_directory(dir),
            |read| {
                let persisted = read?;
                if persisted != *manifest {
                    validate_manifest(&persisted, progress)?;
                    return Err(invalid(
                        "export manifest changed before verification completed",
                    ));
                }
                Ok(())
            },
        )?
    }

    fn current_directory(&self, dir: &Dir) -> Result<Dir> {
        let current = match self {
            Self::Published(path) if !path.symlink_metadata()?.is_dir() => {
                return Err(invalid(
                    "export destination changed before verification completed",
                ));
            }
            Self::Selected(path) | Self::Published(path) => {
                Dir::open_ambient_dir(path, ambient_authority())?
            }
            Self::Resuming { parent, name } => storage::open_dir_nofollow(parent, name)?,
        };
        if directory_identity(&current)? != directory_identity(dir)? {
            return Err(invalid(
                "export destination changed before verification completed",
            ));
        }
        Ok(current)
    }
}

fn verify_files(
    dir: &Dir,
    manifest: &ExportManifest,
    progress: &impl ExtractProgress,
) -> Result<TreeVerification> {
    progress.phase("Verifying exported files");
    Ok(crate::inventory::verify_tree(
        dir,
        &manifest.files,
        &manifest.directories,
        progress,
        |current, name, path| Ok(path == MANIFEST || crate::inventory::apple_double(current, name)?),
    )?)
}
