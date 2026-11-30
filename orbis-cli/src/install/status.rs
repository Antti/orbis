//! Inspect installations and bind recovery actions to the game selected for an update.
use super::{
    InstallPlan, OpenedExport, Result, SeparateRollback,
    rollback::VerifiedUpdate,
    storage::{self, Layout, Manifest, RollbackTarget},
};
use crate::ExtractProgress;
use cap_std::{ambient_authority, fs::Dir};
use fs2::FileExt;
use orbis_pkg::header::ContentId;
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Serialize)]
pub struct InstallationStatus {
    pub mode: super::InstallMode,
    pub schema_version: u32,
    pub title_id: String,
    pub base_version: String,
    pub active_version: Option<String>,
    pub rollback: String,
    pub rollback_version: Option<String>,
    pub pending_recovery: bool,
    pub unmanaged_directories: Vec<PathBuf>,
    pub modified_files: Vec<String>,
    pub issues: Vec<String>,
    /// Untouched base files are not tracked; merge mode checks replaced paths.
    pub base_integrity: String,
}
struct ReadLock(std::fs::File);
impl Drop for ReadLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// A folder selection and the update edition required for operations on it.
#[derive(Clone, Debug)]
pub struct FolderTarget<F> {
    pub(super) folder: F,
    pub(super) update: Option<ContentId>,
}

impl<F> FolderTarget<F> {
    fn with_folder<T>(&self, folder: T) -> FolderTarget<T> {
        FolderTarget {
            folder,
            update: self.update,
        }
    }
}

/// A game opened directly, or selected as the destination for a specific update PKG.
pub type GameTarget = FolderTarget<ExportSelection>;

/// An export open in the verifier, retaining the edition required for later game actions.
pub type ExportTarget = FolderTarget<Arc<OpenedExport>>;

impl ExportTarget {
    pub fn opened(&self) -> &OpenedExport {
        &self.folder
    }

    pub fn verify(&mut self, progress: impl ExtractProgress) -> Result<super::DirectoryReport> {
        Arc::make_mut(&mut self.folder).verify(progress)
    }

    pub fn game_target(&self) -> GameTarget {
        self.with_folder(ExportSelection::Opened(Arc::clone(&self.folder)))
    }
}

/// A preview records whether the game had a manifest. One-shot operations can use an uninspected path.
#[derive(Clone, Debug)]
pub enum ExportSelection {
    Uninspected(PathBuf),
    NoManifest(PathBuf),
    Opened(Arc<OpenedExport>),
}

impl ExportSelection {
    fn path(&self) -> &Path {
        match self {
            Self::Uninspected(path) | Self::NoManifest(path) => path,
            Self::Opened(export) => export.path(),
        }
    }

    fn inspect(path: &Path, progress: &impl ExtractProgress) -> Result<Self> {
        Ok(match super::inspect_export_with_progress(path, progress)? {
            Some(export) => Self::Opened(Arc::new(export)),
            None => Self::NoManifest(path.to_owned()),
        })
    }

    fn opened(&self) -> Option<&Arc<OpenedExport>> {
        match self {
            Self::Opened(export) => Some(export),
            _ => None,
        }
    }

    fn open_selected(
        &self,
        open_dir: impl FnOnce() -> Result<Dir>,
    ) -> Result<Option<(&OpenedExport, Dir)>> {
        match self {
            Self::Uninspected(_) => Ok(None),
            Self::NoManifest(_) => {
                if storage::exists(&open_dir()?, super::directory::MANIFEST)? {
                    return Err(super::invalid(
                        "An export manifest appeared in the selected game folder. Refresh the folder or choose it again.",
                    ));
                }
                Ok(None)
            }
            Self::Opened(export) => Ok(Some((export, open_dir()?))),
        }
    }

    pub(super) fn installation_completion(
        &self,
        open_dir: impl FnOnce() -> Result<Dir>,
        progress: &impl ExtractProgress,
    ) -> Result<Option<bool>> {
        match self.open_selected(open_dir)? {
            Some((export, dir)) => export.installation_completion(&dir, progress),
            None => Ok(None),
        }
    }

    fn require_complete(
        &self,
        open_dir: impl FnOnce() -> Result<Dir>,
        progress: &impl ExtractProgress,
    ) -> Result<()> {
        if let Some((export, dir)) = self.open_selected(open_dir)? {
            export.require_complete(&dir, progress)?;
        }
        Ok(())
    }
}

impl GameTarget {
    pub fn open(path: PathBuf) -> Self {
        Self {
            update: None,
            folder: ExportSelection::Uninspected(path),
        }
    }

    pub fn from_export(export: OpenedExport) -> Self {
        Self {
            update: None,
            folder: ExportSelection::Opened(Arc::new(export)),
        }
    }

    pub fn path(&self) -> &Path {
        self.folder.path()
    }

    pub fn opened_export(&self) -> Option<&OpenedExport> {
        self.folder.opened().map(Arc::as_ref)
    }

    pub fn export_target(&self) -> Option<ExportTarget> {
        self.folder
            .opened()
            .map(|export| self.with_folder(Arc::clone(export)))
    }

    /// Discover an uninspected folder once. A checked game stays a plain game until refresh.
    pub fn bind_export(self, progress: &impl ExtractProgress) -> Result<Self> {
        match self.folder {
            ExportSelection::Uninspected(_) => self.rediscover_export(progress),
            ExportSelection::NoManifest(_) => {
                self.validate_selection(progress)?;
                Ok(self)
            }
            ExportSelection::Opened(_) => Ok(self),
        }
    }

    /// Select the current copy on an explicit open or refresh, retaining the required update ID.
    pub fn rediscover_export(mut self, progress: &impl ExtractProgress) -> Result<Self> {
        self.folder = ExportSelection::inspect(self.path(), progress)?;
        Ok(self)
    }

    pub fn for_update(path: &Path, id: ContentId) -> Result<Self> {
        Self::open(path.to_owned()).with_update(id, &crate::SilentProgress)
    }

    /// Resolve the destination once while retaining the export selected in the desktop app.
    pub fn with_update(mut self, id: ContentId, progress: &impl ExtractProgress) -> Result<Self> {
        crate::inventory::check_cancelled(progress)?;
        let resolved = self.path().canonicalize()?;
        match &mut self.folder {
            ExportSelection::Uninspected(path) | ExportSelection::NoManifest(path) => {
                *path = resolved
            }
            ExportSelection::Opened(export) => Arc::make_mut(export).bind_install_path(resolved)?,
        }
        self.update = Some(id);
        Ok(self)
    }

    /// Check that the path still refers to the export selected for this operation.
    fn validate_selection(&self, progress: &impl ExtractProgress) -> Result<()> {
        self.selection_completion(progress).map(|_| ())
    }

    fn selection_completion(&self, progress: &impl ExtractProgress) -> Result<Option<bool>> {
        self.folder.installation_completion(
            || Ok(Dir::open_ambient_dir(self.path(), ambient_authority())?),
            progress,
        )
    }

    /// Installing or re-exporting needs a complete copy. Recovery can use an incomplete one.
    pub fn validate_complete_export(&self, progress: &impl ExtractProgress) -> Result<()> {
        self.folder.require_complete(
            || Ok(Dir::open_ambient_dir(self.path(), ambient_authority())?),
            progress,
        )
    }

    pub(super) fn check_complete_export(
        &self,
        layout: &Layout,
        progress: &impl ExtractProgress,
    ) -> Result<()> {
        self.folder.require_complete(|| layout.base_dir(), progress)
    }

    /// Apply the confirmed plan to this target, with the selected export checked under the lock.
    pub fn apply_update<R: AsRef<[u8]> + Sync>(
        &self,
        pkg: &orbis_pkg::Pkg<R>,
        preview: &InstallPlan,
        progress: impl ExtractProgress,
    ) -> Result<InstallPlan> {
        if self
            .update
            .is_some_and(|id| &id != pkg.header().content_id())
        {
            return Err(super::InstallError::UpdateIdentityMismatch);
        }
        super::run_install(pkg, self, preview.mode, Some(preview), progress)
    }

    pub fn merged_status(
        &self,
        progress: &impl ExtractProgress,
    ) -> Result<Option<InstallationStatus>> {
        let status = super::merge::status(self.path(), self.update.as_ref(), progress)?;
        if status.is_some() {
            self.validate_selection(progress)?;
        }
        Ok(status)
    }

    pub fn status_with_rollback(
        &self,
        progress: &impl ExtractProgress,
    ) -> Result<(InstallationStatus, Option<SeparateRollback>)> {
        self.clone().refresh_status(progress)
    }

    /// Refresh both the installation status and the selected export's completion flag.
    pub fn refresh_status(
        &mut self,
        progress: &impl ExtractProgress,
    ) -> Result<(InstallationStatus, Option<SeparateRollback>)> {
        if matches!(self.folder, ExportSelection::Uninspected(_)) {
            self.folder = ExportSelection::inspect(self.path(), progress)?;
        } else {
            self.validate_selection(progress)?;
        }
        let result = scan(self, progress, true)?;
        if let Some(complete) = self.selection_completion(progress)?
            && let ExportSelection::Opened(export) = &mut self.folder
        {
            Arc::make_mut(export).set_completion(complete);
        }
        Ok(result)
    }

    // A PKG can only lead here through an existing merge. Never create state
    // in a replacement folder while trying to restore the selected edition.
    fn lock_for_recovery(&self, progress: &impl ExtractProgress) -> Result<Layout> {
        self.validate_selection(progress)?;
        if self.update.is_some() {
            Layout::open_locked_existing(self.path())
        } else {
            Layout::open_for_write(self.path())
        }
    }

    pub fn restore_merged(&self, progress: &impl ExtractProgress) -> Result<()> {
        let location = self.lock_for_recovery(progress)?;
        location.require_recovered()?;
        if !super::merge::present(&location)? {
            return Err(super::invalid("this game has no merged update to restore"));
        }
        super::merge::restore(&location, self, progress)
    }

    pub fn recover(&self, progress: &impl ExtractProgress) -> Result<()> {
        let location = self.lock_for_recovery(progress)?;
        super::merge::recover(&location, self, progress)?;
        location.recover_transaction(progress)?;
        location.clean_uncommitted()
    }
}

pub fn status(base: &Path, progress: impl ExtractProgress) -> Result<InstallationStatus> {
    Ok(scan(&GameTarget::open(base.to_owned()), &progress, false)?.0)
}

/// Returns the status and an optional separate rollback from the same verified scan.
pub fn status_with_rollback(
    base: &Path,
    progress: impl ExtractProgress,
) -> Result<(InstallationStatus, Option<SeparateRollback>)> {
    GameTarget::open(base.to_owned()).refresh_status(&progress)
}

fn scan(
    target: &GameTarget,
    progress: &impl ExtractProgress,
    prepare_rollback: bool,
) -> Result<(InstallationStatus, Option<SeparateRollback>)> {
    if let Some(report) = super::merge::status(target.path(), target.update.as_ref(), progress)? {
        return Ok((report, None));
    }
    let layout = Layout::inspect(target.path())?;
    let base_dir = layout.original_base_dir()?;
    let metadata = storage::base_game_metadata(&base_dir)?;
    if let Some(id) = &target.update {
        super::compatibility::check_identity(id, &metadata.title_id, &metadata.content_id)?;
    }
    let mut report = InstallationStatus {
        schema_version: 1,
        mode: super::InstallMode::Separate,
        title_id: metadata.title_id.clone(),
        base_version: metadata.version.to_string(),
        active_version: None,
        rollback: "none".into(),
        rollback_version: None,
        pending_recovery: false,
        unmanaged_directories: Vec::new(),
        modified_files: Vec::new(),
        issues: Vec::new(),
        base_integrity: "not_tracked".into(),
    };
    // Lock only an existing lock file. An untouched base remains untouched.
    let guard = if let Some(root) = &layout.root {
        if storage::exists(root, "lock")? {
            if !root.symlink_metadata("lock")?.is_file() {
                report
                    .issues
                    .push("installation lock is not a regular file".into());
                return Ok((report, None));
            }
            let file = root.open("lock")?.into_std();
            if FileExt::try_lock_shared(&file).is_err() {
                report.issues.push(
                    "installation operation is in progress; retry status when it finishes".into(),
                );
                return Ok((report, None));
            }
            Some(ReadLock(file))
        } else {
            None
        }
    } else {
        None
    };
    for suffix in ["-PATCH", "-patch"] {
        let mut name = layout.base.clone();
        name.push(suffix);
        if storage::exists(&layout.parent, &name)? {
            let path = layout.parent_path.join(name);
            if !report.unmanaged_directories.contains(&path) {
                report.unmanaged_directories.push(path);
            }
        }
    }
    if let Some(root) = &layout.root {
        report.pending_recovery = storage::exists(root, "journal.json")?;
        if report.pending_recovery {
            report.issues.push(
                "pending installation journal; run recover --base <DIR> with the emulator stopped"
                    .into(),
            );
        }
        for path in ["staging", "retired"] {
            if storage::exists(root, path)? {
                report.issues.push(format!(
                    "abandoned {path} directory; run recover --base <DIR>"
                ));
            }
        }
    }
    let state = match layout.state() {
        Ok(s) => s,
        Err(e) => {
            report.issues.push(e.to_string());
            return Ok((report, None));
        }
    };
    report.rollback = match state.rollback {
        RollbackTarget::None => "none",
        RollbackTarget::Base => "base",
        RollbackTarget::Update => "update",
    }
    .into();
    if state.rollback == RollbackTarget::Base {
        report.rollback_version = Some(report.base_version.clone());
    }
    let present = storage::exists(&layout.parent, &layout.active)?;
    if present && !state.active {
        report.unmanaged_directories.push(layout.active_path());
    }
    if state.active && !present {
        report
            .issues
            .push("managed -UPDATE directory is missing".into());
    }
    let mut active = None;
    if state.active && present {
        let checked = (|| -> Result<()> {
            storage::require_directory(&layout.parent, &layout.active)?;
            let dir = layout.parent.open_dir(&layout.active)?;
            let manifest: Manifest = storage::read_json(&dir, storage::MANIFEST)?;
            report.active_version = Some(manifest.app_version.clone());
            let differences = storage::compare_inventory(&dir, &manifest, progress)?;
            report.modified_files = differences.modified_files;
            if !differences.matches {
                report
                    .issues
                    .push("managed update inventory differs from its manifest".into());
            }
            if let Err(error) = storage::validate_manifest_metadata(&dir, &manifest, &metadata) {
                match error {
                    super::InstallError::Invalid { .. } => report
                        .issues
                        .push("managed update metadata is inconsistent".into()),
                    other => return Err(other),
                }
            }
            if prepare_rollback
                && state.rollback != RollbackTarget::None
                && report.issues.is_empty()
                && report.unmanaged_directories.is_empty()
            {
                if guard.is_some() {
                    active = Some(VerifiedUpdate::from_manifest(manifest)?);
                } else {
                    report.issues.push(
                        "The installation lock is missing. Close the emulator and run orbis recover --base <DIR> before restoring.".into(),
                    );
                }
            }
            Ok(())
        })();
        if let Err(error) = checked {
            if progress.is_cancelled() {
                return Err(error);
            }
            report.issues.push(error.to_string());
        }
    }
    let previous = match layout.verify_previous(&state, &metadata, progress) {
        Ok(manifest) => manifest,
        Err(error) if progress.is_cancelled() => return Err(error),
        Err(error) => {
            report.issues.push(format!("rollback: {error}"));
            return Ok((report, None));
        }
    };
    if let Some(manifest) = &previous {
        report.rollback_version = Some(manifest.app_version.clone());
    }
    let Some(active) = active else {
        return Ok((report, None));
    };
    match SeparateRollback::new(
        &layout,
        &base_dir,
        report.base_version.clone(),
        active,
        previous,
        target.folder.clone(),
    ) {
        Ok(plan) => Ok((report, Some(plan))),
        Err(error) => {
            report
                .issues
                .push(format!("cannot prepare rollback: {error}"));
            Ok((report, None))
        }
    }
}
