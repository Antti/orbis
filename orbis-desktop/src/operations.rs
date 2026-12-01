//! Desktop operations use the same parser, extractor, and installer as the CLI.
use orbis_cli::{
    ExtractError, ExtractProgress, ExtractionScope, PkgExtractor, SelectedPackageFile, install,
};
use orbis_pkg::{
    EntryDataError, ParamSfoError,
    entry::EntryId,
    header::ContentId,
    passcode::ENTRY_KEY_COUNT,
    sfo::{Sfo, Value},
};
use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
};

mod contents;
mod passcode;
mod verification;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) use contents::{ContentListing, ContentPath};
pub use contents::{PackageContents, UnavailableLayer};
pub use passcode::Passcode;
pub use verification::VerificationReport;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
pub struct PackageInfo {
    file: Arc<SelectedPackageFile>,
    pub title: String,
    pub title_id: String,
    pub version: Option<String>,
    pub package_version: Option<String>,
    pub required_system: Option<String>,
    pub content_id: ContentId,
    pub region: Option<&'static str>,
    pub metadata_entries: usize,
    pub artwork: Option<eframe::egui::ColorImage>,
    pub can_unlock_details: bool,
    pub kind: String,
    pub size: u64,
    pub update: install::UpdateCheck,
    pub warnings: Vec<String>,
}

impl PackageInfo {
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn source(&self, passcode: Option<Arc<Passcode>>) -> PackageSource {
        PackageSource {
            file: self.file.clone(),
            passcode,
        }
    }
}

/// A package file and the credential used to open it for this operation.
#[derive(Clone, Debug)]
pub struct PackageSource {
    file: Arc<SelectedPackageFile>,
    passcode: Option<Arc<Passcode>>,
}

impl PackageSource {
    fn select(path: &Path) -> Result<Self> {
        Ok(Self {
            file: Arc::new(SelectedPackageFile::open(path)?),
            passcode: None,
        })
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }

    #[cfg(windows)]
    pub(crate) fn file_ref(&self) -> std::sync::Weak<SelectedPackageFile> {
        Arc::downgrade(&self.file)
    }

    pub(crate) fn open(&self) -> Result<orbis_cli::MappedPackage> {
        // The selected input must stay unchanged during the operation. Orbis never writes to it.
        let mut pkg = unsafe { self.file.inspect()? };
        if let Some(passcode) = &self.passcode {
            pkg.load_passcode_with_diagnostics(passcode.bytes())?;
        }
        let _ = pkg.load_entry_keys();
        Ok(pkg)
    }

    fn open_update(
        &self,
        base: &Path,
        mode: install::InstallMode,
        progress: &impl ExtractProgress,
    ) -> Result<orbis_cli::MappedPackage> {
        let mut pkg = self.open()?;
        install::inspect_update(&pkg)
            .readiness
            .require_readable_for(base, mode)?;
        orbis_cli::prepare_filesystem(&mut pkg)?;
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        Ok(pkg)
    }
}

#[derive(Debug)]
pub enum UpdatePackage {
    Readable {
        source: PackageSource,
        id: ContentId,
    },
    Locked(install::LockedUpdate),
}

impl UpdatePackage {
    fn content_id(&self) -> ContentId {
        match self {
            Self::Readable { id, .. } => *id,
            Self::Locked(update) => update.content_id(),
        }
    }
}

#[derive(Debug)]
pub struct UpdatePreview {
    source: PackageSource,
    base: install::GameTarget,
    pub plan: install::InstallPlan,
}

#[derive(Debug)]
pub enum Operation {
    OpenPackage(PathBuf),
    Inspect(PackageSource),
    Browse(PackageSource),
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    DragOut(crate::drag::Transfer),
    Verify {
        source: PackageSource,
        metadata_only: bool,
    },
    PreviewExport {
        base: install::GameTarget,
        output: PathBuf,
        resume: bool,
    },
    Export(Box<install::ExportPreview>),
    VerifyExport(install::ExportTarget),
    OpenFolder(install::GameTarget),
    Extract {
        source: PackageSource,
        output: PathBuf,
        resume: bool,
    },
    ExtractSelected {
        package: PackageSource,
        scope: ExtractionScope,
        paths: Vec<String>,
        output: PathBuf,
    },
    PreviewUpdate {
        package: UpdatePackage,
        base: install::GameTarget,
        mode: install::InstallMode,
    },
    CheckGame {
        target: install::GameTarget,
    },
    RestoreBase {
        target: install::GameTarget,
    },
    RollbackSeparate {
        target: install::GameTarget,
        plan: install::SeparateRollback,
    },
    RecoverBase {
        target: install::GameTarget,
    },
    InstallUpdate(Box<UpdatePreview>),
}

impl Operation {
    pub fn label(&self) -> &'static str {
        match self {
            Self::OpenPackage(_) | Self::Inspect(_) => "Reading package",
            Self::Browse(_) => "Reading package contents",
            #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
            Self::DragOut(_) => "Drag to a destination",
            Self::Verify { .. } => "Verifying package",
            Self::PreviewExport { .. } => "Checking export",
            Self::Export(_) => "Exporting merged game",
            Self::VerifyExport(_) => "Verifying exported files",
            Self::Extract { .. } => "Extracting package",
            Self::ExtractSelected { .. } => "Extracting selected paths",
            Self::PreviewUpdate { .. } => "Checking update",
            Self::InstallUpdate(_) => "Installing update",
            Self::CheckGame { .. } | Self::OpenFolder(_) => "Checking game folder",
            Self::RestoreBase { .. } => "Restoring base game",
            Self::RollbackSeparate { .. } => "Rolling back separate update",
            Self::RecoverBase { .. } => "Recovering game folder",
        }
    }

    pub fn failure_help(&self) -> &'static str {
        match self {
            Self::Verify { .. } => {
                "Review the report for failed or unavailable checks. Metadata checks do not verify game data."
            }
            Self::PreviewExport { .. } | Self::Export(_) => {
                "Choose an original base with a managed separate update, or the base alone. Close the emulator. Resume checks existing files and preserves conflicts. Do not use an export until verification succeeds."
            }
            #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
            Self::DragOut(_) => "Check the package and the drop destination, then drag again.",
            Self::Browse(_) => "Reopen the package and try browsing its contents again.",
            Self::OpenPackage(_) | Self::Inspect(_) => {
                "Choose a PlayStation 4 PKG file. Other .pkg formats are not supported."
            }
            Self::ExtractSelected { .. } => {
                "If the package changed, use Open PKG to inspect it again. Choose a different destination if an existing file conflicts."
            }
            Self::Extract { .. } => {
                "Completed files remain in the destination. To retry, select the same folder and enable Resume. Conflicting files are preserved; choose a new folder if needed."
            }
            Self::PreviewUpdate { .. } => {
                "Use a newer full-file update PKG with the same title and content IDs as the base game."
            }
            Self::CheckGame { target } if target.opened_export().is_some() => {
                "To select a changed folder, use Refresh on the Exported game screen. From Game folder, choose Back first."
            }
            Self::CheckGame { .. } | Self::OpenFolder(_) => {
                "Choose an extracted base game or a folder with its .orbis-export.json manifest. For an interrupted merge, choose the original game folder."
            }
            Self::VerifyExport(_) => {
                "Check that the export drive is connected. If the folder changed, refresh it and try again."
            }
            Self::RollbackSeparate { .. } => {
                "Keep the emulator closed. Refresh the game folder to check the installed version and available rollback target."
            }
            Self::InstallUpdate(_) | Self::RestoreBase { .. } | Self::RecoverBase { .. } => {
                "Keep the emulator closed and retain the backup folder beside your game. Open the game folder to check its status or recover an interrupted merge."
            }
        }
    }
}

#[derive(Debug)]
pub enum OutputFolder {
    Directory(PathBuf),
    ExtractedGame(PathBuf),
}

#[derive(Debug)]
pub enum CheckedExport {
    Opened(install::ExportTarget),
    Created(install::ExportReport),
}

impl OutputFolder {
    pub fn path(&self) -> &Path {
        match self {
            Self::Directory(path) | Self::ExtractedGame(path) => path,
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Inspected(Box<PackageInfo>),
    Contents(PackageContents),
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    DragDismissed,
    UpdateTarget(std::result::Result<install::GameTarget, install::InstallError>),
    Verified(Box<VerificationReport>),
    ExportPreview(Box<install::ExportPreview>),
    ExportOpened(install::ExportTarget),
    ExportVerified {
        export: CheckedExport,
        report: install::DirectoryReport,
    },
    Preview(Box<UpdatePreview>),
    GameStatus {
        target: install::GameTarget,
        status: Box<install::InstallationStatus>,
        rollback: Option<install::SeparateRollback>,
    },
    GameChanged {
        target: install::GameTarget,
        title: &'static str,
        message: String,
    },
    UpdateInstalled {
        target: install::GameTarget,
        plan: Box<install::InstallPlan>,
    },
    Finished {
        title: String,
        message: String,
        output: OutputFolder,
        incomplete: bool,
    },
}

#[derive(Debug)]
pub struct Failure {
    pub cancelled: bool,
    pub details: String,
}

#[derive(Debug)]
struct ExportVerificationError {
    output: PathBuf,
    source: install::InstallError,
}

impl std::fmt::Display for ExportVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Export created at {}, but verification did not finish. Resume and verify before using it.",
            self.output.display()
        )
    }
}

impl Error for ExportVerificationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

impl Failure {
    pub fn from_error(error: &(dyn Error + 'static)) -> Self {
        let mut parts = Vec::new();
        let mut current = Some(error);
        let mut cancelled = false;
        while let Some(error) = current {
            cancelled |= error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::Interrupted);
            cancelled |= matches!(
                error.downcast_ref::<ExtractError>(),
                Some(ExtractError::Cancelled)
            );
            let message = error.to_string();
            if parts.last() != Some(&message) {
                parts.push(message);
            }
            current = error.source();
        }
        Self {
            cancelled,
            details: parts.join("\n"),
        }
    }
}

pub fn run(
    operation: Operation,
    progress: &impl ExtractProgress,
) -> std::result::Result<Outcome, Failure> {
    execute(operation, progress).map_err(|error| Failure::from_error(error.as_ref()))
}

fn execute(operation: Operation, progress: &impl ExtractProgress) -> Result<Outcome> {
    match operation {
        // Verification records cancellation in its report, including before it opens the file.
        Operation::Verify {
            source,
            metadata_only,
        } => Ok(Outcome::Verified(Box::new(verification::verify(
            &source,
            metadata_only,
            progress,
        )))),
        _ if progress.is_cancelled() => Err(ExtractError::Cancelled.into()),
        Operation::OpenPackage(path) => {
            let source = PackageSource::select(&path)?;
            Ok(Outcome::Inspected(Box::new(inspect(&source)?)))
        }
        Operation::Inspect(source) => Ok(Outcome::Inspected(Box::new(inspect(&source)?))),
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        Operation::DragOut(transfer) => transfer.run(progress),
        Operation::Browse(source) => {
            Ok(Outcome::Contents(PackageContents::read(source, progress)?))
        }
        Operation::Extract {
            source,
            output,
            resume,
        } => extract(
            source.open()?,
            output,
            resume,
            ExtractionScope::All,
            &[],
            progress,
        ),
        Operation::ExtractSelected {
            package,
            scope,
            paths,
            output,
        } => extract(package.open()?, output, true, scope, &paths, progress),
        Operation::PreviewExport {
            base,
            output,
            resume,
        } => Ok(Outcome::ExportPreview(Box::new(
            install::ExportPreview::from_target(base, &output, resume, progress)?,
        ))),
        Operation::Export(preview) => export(&preview, progress),
        Operation::VerifyExport(mut opened) => Ok(Outcome::ExportVerified {
            report: opened.verify(progress)?,
            export: CheckedExport::Opened(opened),
        }),
        Operation::OpenFolder(target) => {
            let target = target.rediscover_export(progress)?;
            match target.export_target() {
                Some(export) => Ok(Outcome::ExportOpened(export)),
                None => check_game(target, progress),
            }
        }
        Operation::PreviewUpdate {
            package,
            base,
            mode,
        } => preview_update(package, base, mode, progress),
        Operation::InstallUpdate(preview) => {
            let UpdatePreview { source, base, plan } = *preview;
            let pkg = source.open_update(base.path(), plan.mode, progress)?;
            let target = base.with_update(*pkg.header().content_id(), progress)?;
            let plan = target.apply_update(&pkg, &plan, progress)?;
            Ok(Outcome::UpdateInstalled {
                target,
                plan: Box::new(plan),
            })
        }
        Operation::CheckGame { target } => check_game(target, progress),
        Operation::RollbackSeparate { target, plan } => {
            plan.apply(target.path(), progress)?;
            Ok(Outcome::GameChanged {
                target,
                title: "Rollback complete",
                message: format!("Version {} is now active.", plan.target_version()),
            })
        }
        Operation::RestoreBase { target } => {
            target.restore_merged(progress)?;
            Ok(Outcome::GameChanged {
                target,
                title: "Base restored",
                message: "The original game files have been restored.".into(),
            })
        }
        Operation::RecoverBase { target } => {
            target.recover(progress)?;
            Ok(Outcome::GameChanged {
                target,
                title: "Recovery complete",
                message: "Recovery finished for this game folder.".into(),
            })
        }
    }
}

fn check_game(mut target: install::GameTarget, progress: &impl ExtractProgress) -> Result<Outcome> {
    let (status, rollback) = target.refresh_status(progress)?;
    Ok(Outcome::GameStatus {
        target,
        status: Box::new(status),
        rollback,
    })
}

fn preview_update(
    package: UpdatePackage,
    base: install::GameTarget,
    mode: install::InstallMode,
    progress: &impl ExtractProgress,
) -> Result<Outcome> {
    // A merged game can be recovered even if the selected package is no longer available.
    let base = base.bind_export(progress)?;
    let target = base.clone().with_update(package.content_id(), progress)?;
    match target.merged_status(progress) {
        Ok(Some(status)) => {
            return Ok(Outcome::GameStatus {
                target,
                status: Box::new(status),
                rollback: None,
            });
        }
        Err(error @ install::InstallError::UpdateIdentityMismatch) => {
            return Ok(Outcome::UpdateTarget(Err(error)));
        }
        Err(error) => return Err(error.into()),
        Ok(None) => {}
    }

    // An interrupted export may lack PARAM.SFO. Recheck after planning in case the folder changes.
    target.validate_complete_export(progress)?;
    let outcome = match package {
        UpdatePackage::Locked(update) => {
            Outcome::UpdateTarget(update.check_target(target.path(), mode).map(|()| base))
        }
        UpdatePackage::Readable { source, .. } => {
            let pkg = source.open_update(target.path(), mode, progress)?;
            let plan = install::plan_with_mode(&pkg, target.path(), mode, progress)?;
            Outcome::Preview(Box::new(UpdatePreview { source, base, plan }))
        }
    };
    target.validate_complete_export(progress)?;
    Ok(outcome)
}

fn export(preview: &install::ExportPreview, progress: &impl ExtractProgress) -> Result<Outcome> {
    let exported = preview.export(progress)?;
    let checked = exported
        .verify(progress)
        .map_err(|source| ExportVerificationError {
            output: exported.report().destination.clone(),
            source,
        })?;
    Ok(Outcome::ExportVerified {
        export: CheckedExport::Created(exported.into_report()),
        report: checked,
    })
}

fn inspect(source: &PackageSource) -> Result<PackageInfo> {
    let pkg = source.open()?;
    let header = pkg.header();
    let mut info = PackageInfo {
        file: source.file.clone(),
        title: source
            .path()
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        title_id: header.content_id().title_id().to_owned(),
        version: None,
        package_version: None,
        required_system: None,
        content_id: *header.content_id(),
        region: content_region(header.content_id().service_id()),
        metadata_entries: header.entry_count(),
        artwork: None,
        can_unlock_details: false,
        kind: header.content_type_name().to_owned(),
        size: header.pkg_size(),
        update: install::inspect_update(&pkg),
        warnings: Vec::new(),
    };
    let mut locked_details = false;
    match pkg.param_sfo_data() {
        Ok(Some(data)) => match Sfo::parse(&data) {
            Ok(sfo) => {
                apply_sfo(&mut info, &sfo);
            }
            Err(e) => info
                .warnings
                .push(format!("Package details are unavailable: {e}")),
        },
        Ok(None) => info
            .warnings
            .push("This package has no application metadata.".into()),
        Err(e) => {
            if let ParamSfoError::ReadData { source } = &e {
                locked_details = passcode_supplies_key(source);
            }
            info.warnings
                .push(format!("Package details are unavailable: {e}"));
        }
    }
    if let Ok((entry, _)) = pkg.find_entry(EntryId::Icon0Png)
        && entry.data_size() <= 4 * 1024 * 1024
    {
        match pkg.entry_data(&entry) {
            Ok(bytes) => info.artwork = decode_artwork(&bytes),
            Err(error) => locked_details |= passcode_supplies_key(&error),
        }
    }
    info.can_unlock_details = locked_details && pkg.check_passcode_metadata().is_ok();
    Ok(info)
}

fn extract(
    mut pkg: orbis_cli::MappedPackage,
    output: PathBuf,
    resume: bool,
    scope: ExtractionScope,
    paths: &[String],
    progress: &impl ExtractProgress,
) -> Result<Outcome> {
    let report = extract_paths(&mut pkg, &output, resume, scope, paths, progress)?;
    let incomplete = !report.skipped.is_empty();
    let is_base = paths.is_empty()
        && !incomplete
        && install::base_metadata(&output)
            .is_ok_and(|base| base.content_id == pkg.header().content_id().as_str());
    Ok(Outcome::Finished {
        title: if incomplete {
            "Extraction incomplete"
        } else if !paths.is_empty() {
            "Selection extracted"
        } else {
            "Extraction complete"
        }
        .into(),
        message: if incomplete {
            format!(
                "Extracted {} files. Skipped entries: {}. Review the warnings; this output is incomplete.",
                report.files,
                report.skipped.len()
            )
        } else {
            format!(
                "Extracted {} files ({}).",
                report.files,
                human_size(report.bytes)
            )
        },
        output: if is_base {
            OutputFolder::ExtractedGame(output)
        } else {
            OutputFolder::Directory(output)
        },
        incomplete,
    })
}

pub(crate) fn extract_paths(
    pkg: &mut orbis_cli::MappedPackage,
    output: &Path,
    resume: bool,
    scope: ExtractionScope,
    paths: &[String],
    progress: &impl ExtractProgress,
) -> Result<orbis_cli::ExtractionReport> {
    if scope != ExtractionScope::Metadata {
        orbis_cli::prepare_filesystem(pkg)?;
    }
    Ok(PkgExtractor::new(pkg, progress, false)
        .with_resume(resume)
        .extract_paths(output, scope, paths)?)
}

fn passcode_supplies_key(error: &EntryDataError) -> bool {
    matches!(error, EntryDataError::NoDecryptionKey { key_index } if *key_index < ENTRY_KEY_COUNT)
}

fn apply_sfo(info: &mut PackageInfo, sfo: &Sfo<'_>) {
    if let Ok(title) = sfo.string("TITLE") {
        info.title = title.to_owned();
    }
    info.version = sfo.string("APP_VER").ok().map(str::to_owned);
    info.package_version = sfo.string("VERSION").ok().map(str::to_owned);
    info.required_system = match sfo.get("SYSTEM_VER") {
        Some(Value::Integer(value)) => {
            Some(format!("{:x}.{:02x}", value >> 24, (value >> 16) & 0xff))
        }
        _ => None,
    };
    match sfo.string("CATEGORY").unwrap_or("") {
        "gd" => info.kind = "Base game".into(),
        "gde" => info.kind = "Application".into(),
        "gp" => info.kind = "Game update".into(),
        "ac" => info.kind = "Add-on".into(),
        _ => {}
    }
}

fn content_region(service: &str) -> Option<&'static str> {
    match service {
        "UP" => Some("North America"),
        "EP" => Some("Europe"),
        "JP" => Some("Japan"),
        "HP" => Some("Asia"),
        _ => None,
    }
}

fn decode_artwork(bytes: &[u8]) -> Option<eframe::egui::ColorImage> {
    // Artwork is optional, untrusted package data. Bound both input and decoded
    // dimensions before allocating, and never let a bad icon block extraction.
    if bytes.len() > 4 * 1024 * 1024 {
        return None;
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(160, 160).into_rgba8();
    Some(eframe::egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}

pub fn folder_name_valid(name: &str) -> bool {
    // A deliberately small, portable set: package metadata cannot introduce paths.
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !matches!(
            name.to_ascii_uppercase().as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
}

pub fn suggested_folder(info: &PackageInfo) -> String {
    if folder_name_valid(&info.title_id) {
        info.title_id.clone()
    } else {
        "extracted-game".into()
    }
}

pub fn human_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 {
            break;
        }
        size /= 1024.0;
        unit = next;
    }
    format!("{size:.1} {unit}")
}

#[cfg(test)]
mod tests;
