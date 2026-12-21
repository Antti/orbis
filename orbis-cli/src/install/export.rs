//! Materialize the installed base/update overlay as an independent directory.
use super::{GameTarget, OpenedExport, Result, directory::ExportManifest, invalid, storage};
use crate::inventory::FileRecord;
use crate::{
    ExtractError, ExtractProgress,
    fs_output::{
        copy_new_directory, directory_identity, path_identity, publish_new, unsupported_publication,
    },
};
use cap_std::{ambient_authority, fs::Dir, fs::OpenOptions};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[path = "export_plan.rs"]
mod plan;
use plan::PreparedExport;

#[path = "export_recovery.rs"]
mod recovery;
#[path = "export_resume.rs"]
mod resume;

#[path = "export_receipt.rs"]
mod receipt;
pub use receipt::ExportedDirectory;

/// The exported version and the bytes actually copied (overridden base files are skipped).
#[derive(Debug, serde::Serialize)]
pub struct ExportReport {
    pub title_id: String,
    pub app_version: String,
    pub destination: PathBuf,
    pub files: usize,
    pub bytes: u64,
    pub update_files: usize,
}

/// A read-only snapshot. Revalidated when export starts.
#[derive(Debug, serde::Serialize)]
pub struct ExportPlan {
    pub schema_version: u32,
    pub title_id: String,
    pub base_version: String,
    pub update_version: Option<String>,
    pub destination: PathBuf,
    pub files: usize,
    pub update_files: usize,
    pub bytes: u64,
    pub filesystem: super::FilesystemPlan,
}

#[derive(Debug, serde::Serialize)]
pub struct ExportEstimate {
    #[serde(flatten)]
    pub plan: ExportPlan,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumePlan>,
}

impl ExportEstimate {
    /// Estimate a new or resumed export without creating installation state or output.
    pub fn new(
        base: &Path,
        output: &Path,
        resume: bool,
        progress: impl ExtractProgress,
    ) -> Result<Self> {
        Ok(prepare_preview(
            &GameTarget::open(base.to_owned()),
            output,
            resume,
            false,
            &progress,
        )?
        .0)
    }
}

/// Work remaining after verification of the chosen resume destination.
#[derive(Debug, serde::Serialize)]
pub struct ResumePlan {
    pub reusable_files: usize,
    pub remaining_files: usize,
    pub remaining_bytes: u64,
}

pub fn plan_export(
    base: &Path,
    output: &Path,
    progress: impl ExtractProgress,
) -> Result<ExportPlan> {
    plan_export_with_resume(base, output, false, progress)
}

/// Read-only export preview, including validation and remaining-space estimation
/// for an existing resumable export. Sources and destinations are checked again
/// by export/resume before writing.
pub fn plan_export_with_resume(
    base: &Path,
    output: &Path,
    resume: bool,
    progress: impl ExtractProgress,
) -> Result<ExportPlan> {
    Ok(ExportEstimate::new(base, output, resume, progress)?.plan)
}

fn prepare_preview(
    base: &GameTarget,
    output: &Path,
    resume: bool,
    for_confirmation: bool,
    progress: &impl ExtractProgress,
) -> Result<(ExportEstimate, Option<ExportManifest>)> {
    check_cancelled(progress)?;
    let location = storage::Layout::open(base.path())?;
    let destination = destination(&location, output, resume)?;
    let prepared = PreparedExport::new(
        &location,
        base.opened_export(),
        destination.path(),
        progress,
    )?;
    if resume && storage::exists(&destination.parent, &destination.name)? {
        prepared.verify_update(progress)?;
        let manifest = prepared.source_manifest(progress)?;
        let remaining = resume::inspect_remaining(
            &prepared,
            &manifest,
            &destination,
            location.root.as_ref(),
            progress,
        )?;
        let work = remaining.work;
        let estimate = ExportEstimate {
            plan: prepared.preview(remaining.filesystem),
            resume: Some(work),
        };
        return Ok((estimate, Some(manifest)));
    }
    let filesystem = prepared.filesystem_plan(&destination.parent_path)?;
    prepared.preview_new_destination(filesystem, resume, for_confirmation, progress)
}

/// An export awaiting confirmation. Keeps the approved versions, paths and hashes
/// together with the destination and publication mode selected by the caller.
#[derive(Debug)]
pub struct ExportPreview {
    base: GameTarget,
    resume: bool,
    estimate: ExportEstimate,
    manifest: Option<ExportManifest>,
}

impl ExportPreview {
    pub fn new(
        base: &Path,
        output: &Path,
        resume: bool,
        progress: impl ExtractProgress,
    ) -> Result<Self> {
        Self::from_target(GameTarget::open(base.to_owned()), output, resume, progress)
    }

    /// Keep the selected export bound to this preview and its confirmed copy.
    pub fn from_target(
        base: GameTarget,
        output: &Path,
        resume: bool,
        progress: impl ExtractProgress,
    ) -> Result<Self> {
        let base = base.bind_export(&progress)?;
        let (estimate, manifest) = prepare_preview(&base, output, resume, true, &progress)?;
        base.validate_complete_export(&progress)?;
        Ok(Self {
            base,
            resume,
            estimate,
            manifest,
        })
    }

    pub fn plan(&self) -> &ExportPlan {
        &self.estimate.plan
    }

    pub fn resume_plan(&self) -> Option<&ResumePlan> {
        self.estimate.resume.as_ref()
    }

    /// Return the verification made during this operation. A resumable export
    /// verifies the tree before committing; a staged export verifies after publication.
    pub fn export_and_verify(
        &self,
        progress: impl ExtractProgress,
    ) -> Result<(ExportReport, super::DirectoryReport)> {
        let mut exported = self.export(&progress)?;
        let verification = exported.finish_verification(&progress).map_err(|source| {
            super::InstallError::ExportVerification {
                output: exported.report().destination.clone(),
                source: Box::new(source),
            }
        })?;
        Ok((exported.into_report(), verification))
    }

    /// Revalidate under the install lock, then copy the approved content.
    pub fn export(&self, progress: impl ExtractProgress) -> Result<ExportedDirectory> {
        let manifest = self.manifest.as_ref().ok_or_else(|| invalid(format!(
            "insufficient export space at preview: {} more bytes needed. Check the export again before confirming.",
            self.plan().filesystem.shortfall_bytes()
        )))?;
        export_impl(
            &self.base,
            &self.plan().destination,
            progress,
            self.resume,
            Some((self.plan(), manifest)),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Base,
    Update,
}

struct Entry {
    path: String,
    layer: Layer,
    directory: bool,
    bytes: u64,
}

/// Copies an original base plus its managed installed update into a new directory.
///
/// Update files win at matching paths. With no installed update, copies the base.
/// Validates the managed update, excludes installer metadata, and holds the install
/// lock throughout. The output parent must already exist and must be outside the
/// base, update, and installation state. Existing destinations are never replaced.
/// Symlinks, special files, case collisions, and file/directory conflicts are rejected.
///
/// All content is copied, not linked. Filesystems without exclusive rename use a
/// second copy into an exclusively created destination, visible while copying.
/// Errors or cooperative cancellation discard staging and attempt to remove owned
/// fallback output. A forced exit can leave staging and a partial destination.
/// Callers must keep the source files unchanged during export. This does not decrypt
/// executables, apply binary deltas, or establish that a game will run in a consumer.
pub fn export_merged<P: ExtractProgress>(
    base: &Path,
    output: &Path,
    progress: P,
) -> Result<ExportReport> {
    export_for_verification(base, output, false, progress).map(|exported| exported.into_report())
}

/// Export directly into a resumable directory. The output is visible while
/// incomplete; rerun with resume to verify completed files and copy missing ones.
pub fn resume_export<P: ExtractProgress>(
    base: &Path,
    output: &Path,
    progress: P,
) -> Result<ExportReport> {
    export_for_verification(base, output, true, progress).map(|exported| exported.into_report())
}

/// Export while retaining the directory handle and expected manifest for an
/// immediate verification of this copy. Uses the same rules as `export_merged`
/// or `resume_export`, selected by `resume`.
pub fn export_for_verification(
    base: &Path,
    output: &Path,
    resume: bool,
    progress: impl ExtractProgress,
) -> Result<ExportedDirectory> {
    export_impl(
        &GameTarget::open(base.to_owned()),
        output,
        progress,
        resume,
        None,
    )
}

fn export_impl<P: ExtractProgress>(
    base: &GameTarget,
    output: &Path,
    progress: P,
    resume: bool,
    approved: Option<(&ExportPlan, &ExportManifest)>,
) -> Result<ExportedDirectory> {
    check_cancelled(&progress)?;
    // Validate the destination before creating the state directory/lock.
    let location = storage::Layout::open(base.path())?;
    base.check_complete_export(&location, &progress)?;
    let destination = destination(&location, output, resume)?;
    let location = location.lock_for_write()?;
    let mut prepared = PreparedExport::new(
        &location,
        base.opened_export(),
        destination.path(),
        &progress,
    )?;
    if !resume || !storage::exists(&destination.parent, &destination.name)? {
        prepared
            .filesystem_plan(&destination.parent_path)?
            .require_space()?;
    }
    prepared.verify_update(&progress)?;
    if resume || approved.is_some() {
        let manifest = prepared.source_manifest(&progress)?;
        if let Some((plan, expected)) = approved
            && (&manifest != expected
                || prepared.report.update_files != plan.update_files
                || prepared.report.destination != plan.destination)
        {
            return Err(invalid(
                "The game or destination changed after the preview. Check the export again.",
            ));
        }
        base.validate_complete_export(&progress)?;
        if resume {
            let (dir, manifest, verification) = resume::run(
                &prepared,
                &destination,
                location.manager()?,
                manifest,
                &progress,
            )?;
            return Ok(ExportedDirectory::resumed(
                prepared.report,
                dir,
                manifest,
                verification,
            ));
        }
    }
    prepared
        .filesystem_plan(&destination.parent_path)?
        .require_space()?;
    let stage = Stage::new(destination.parent, destination.name)?;
    progress.phase("Exporting merged game");
    progress.bytes_total(prepared.report.bytes);
    let mut records = Vec::new();
    for entry in prepared.entries.values() {
        check_cancelled(&progress)?;
        if entry.directory {
            stage.dir.as_ref().unwrap().create_dir_all(&entry.path)?;
            continue;
        }
        let (source, record) = prepared.source(entry)?;
        records.push(copy_file(
            source,
            stage.dir.as_ref().unwrap(),
            entry,
            record,
            &entry.path,
            &progress,
        )?);
    }
    // A base file can also change during the staged copy. Check the bytes
    // actually copied before publishing the directory.
    if let Some((_, expected)) = approved
        && records != expected.files
    {
        return Err(invalid("source changed during export"));
    }
    let export_manifest = prepared.manifest(records, true);
    storage::write_json(
        stage.dir.as_ref().unwrap(),
        super::directory::MANIFEST,
        &export_manifest,
    )?;
    prepared.entries.insert(
        super::directory::MANIFEST.into(),
        Entry {
            path: super::directory::MANIFEST.into(),
            layer: Layer::Base,
            directory: false,
            bytes: 0,
        },
    );
    // Persist all newly created directories before publishing their common root.
    for entry in prepared
        .entries
        .values()
        .rev()
        .filter(|entry| entry.directory)
    {
        check_cancelled(&progress)?;
        storage::sync_dir(&stage.dir.as_ref().unwrap().open_dir(&entry.path)?)?;
    }
    check_cancelled(&progress)?;
    let dir = stage.publish(&prepared.entries, prepared.report.bytes, &progress)?;
    progress.pfs_completed();
    Ok(ExportedDirectory::new(
        prepared.report,
        dir,
        export_manifest,
    ))
}

fn check_cancelled(progress: &impl ExtractProgress) -> Result<()> {
    if progress.is_cancelled() {
        return Err(ExtractError::Cancelled.into());
    }
    Ok(())
}

struct ExportDestination {
    parent: Dir,
    parent_path: PathBuf,
    name: OsString,
}

impl ExportDestination {
    fn path(&self) -> PathBuf {
        self.parent_path.join(&self.name)
    }
}

fn destination(
    location: &storage::Layout,
    output: &Path,
    allow_existing: bool,
) -> Result<ExportDestination> {
    let name = output
        .file_name()
        .ok_or_else(|| invalid("export output must name a new directory"))?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = std::fs::canonicalize(parent).map_err(|e| {
        invalid(format!(
            "cannot open export parent directory (it must already exist): {e}"
        ))
    })?;
    let path = parent.join(name);
    for source in [&location.base, &location.active, &location.root_name] {
        if path.starts_with(location.parent_path.join(source)) {
            return Err(invalid(
                "export output must be outside the base, update, and installation state",
            ));
        }
    }
    let dir = Dir::open_ambient_dir(&parent, ambient_authority())?;
    // realpath/canonicalize can preserve an alias's capitalization on macOS.
    // Compare directory identities too, so aliases cannot hide a nested output.
    #[cfg(any(unix, windows))]
    {
        let mut sources = Vec::new();
        for source in [&location.base, &location.active, &location.root_name] {
            if storage::exists(&location.parent, source)? {
                sources.push(directory_identity(&location.parent.open_dir(source)?)?);
            }
        }
        // Resume can accept an existing directory. Compare that root too:
        // a case alias must not turn a source export into its own destination.
        if allow_existing
            && storage::exists(&dir, name)?
            && dir.symlink_metadata(name)?.is_dir()
            && sources.contains(&directory_identity(&dir.open_dir(name)?)?)
        {
            return Err(invalid(
                "export output must be outside the base, update, and installation state",
            ));
        }
        if sources.contains(&directory_identity(&dir)?) {
            return Err(invalid(
                "export output must be outside the base, update, and installation state",
            ));
        }
        for ancestor in parent.ancestors().skip(1) {
            if !ancestor.as_os_str().is_empty() && sources.contains(&path_identity(ancestor)?) {
                return Err(invalid(
                    "export output must be outside the base, update, and installation state",
                ));
            }
        }
    }
    if !allow_existing && storage::exists(&dir, name)? {
        return Err(invalid(
            "export output already exists; choose a new --output directory",
        ));
    }
    Ok(ExportDestination {
        parent: dir,
        parent_path: parent,
        name: name.to_owned(),
    })
}

fn scan(
    root: &Dir,
    layer: Layer,
    entries: &mut BTreeMap<String, Entry>,
    progress: &impl ExtractProgress,
) -> Result<()> {
    // Queue relative paths rather than open directories to bound descriptor usage.
    let mut pending = vec![String::new()];
    while let Some(prefix) = pending.pop() {
        check_cancelled(progress)?;
        let path = if prefix.is_empty() {
            "."
        } else {
            prefix.trim_end_matches('/')
        };
        storage::require_directory(root, path)?;
        let dir = root.open_dir(path)?;
        for entry in dir.entries()? {
            check_cancelled(progress)?;
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| invalid("non-UTF8 export filename"))?;
            let path = format!("{prefix}{name}");
            if path == storage::MANIFEST
                || path == super::directory::MANIFEST
                || crate::inventory::apple_double(&dir, &name)?
            {
                continue;
            }
            storage::validate_path(&path)?;
            let meta = dir.symlink_metadata(&name)?;
            if !meta.is_dir() && !meta.is_file() {
                return Err(invalid(format!(
                    "symlinks and special files cannot be exported: {path}"
                )));
            }
            let key = path.to_ascii_lowercase();
            if let Some(previous) = entries.get(&key) {
                if previous.path != path || previous.layer == layer {
                    return Err(invalid(format!("case-colliding export path: {path}")));
                }
                if previous.directory != meta.is_dir() {
                    return Err(invalid(format!("export file/directory conflict: {path}")));
                }
            }
            if meta.is_dir() {
                pending.push(format!("{path}/"));
            }
            entries.insert(
                key,
                Entry {
                    path,
                    layer,
                    directory: meta.is_dir(),
                    bytes: meta.len(),
                },
            );
        }
    }
    Ok(())
}

fn copy_file(
    source: &Dir,
    destination: &Dir,
    entry: &Entry,
    expected: Option<&FileRecord>,
    target_path: &str,
    progress: &impl ExtractProgress,
) -> Result<FileRecord> {
    let mut output =
        destination.open_with(target_path, OpenOptions::new().write(true).create_new(true))?;
    let record = copy_into_file(source, entry, expected, &mut output, progress, |_| Ok(()))?;
    output.sync_all()?;
    Ok(record)
}

fn copy_into_file(
    source: &Dir,
    entry: &Entry,
    expected: Option<&FileRecord>,
    output: &mut cap_std::fs::File,
    progress: &impl ExtractProgress,
    created: impl FnOnce(&cap_std::fs::File) -> io::Result<()>,
) -> Result<FileRecord> {
    if !source.symlink_metadata(&entry.path)?.is_file() {
        return Err(invalid(format!(
            "source is no longer a regular file: {}",
            entry.path
        )));
    }
    let mut input = source.open(&entry.path)?;
    let before = input.metadata()?;
    if !before.is_file() || before.len() != entry.bytes {
        return Err(invalid(format!(
            "source changed during export: {}",
            entry.path
        )));
    }
    let mut buffer = vec![0; 1024 * 1024];
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut on_first = Some(created);
    loop {
        check_cancelled(progress)?;
        let n = input.read(&mut buffer)?;
        bytes += n as u64;
        if bytes > entry.bytes {
            return Err(invalid(format!(
                "source grew during export: {}",
                entry.path
            )));
        }
        crate::fs_output::write_chunk(output, &buffer[..n], &mut on_first, io::Write::write_all)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        progress.bytes_processed(n as u64);
    }
    let after = input.metadata()?;
    if bytes != entry.bytes || before.modified()? != after.modified()? {
        return Err(invalid(format!(
            "source changed during export: {}",
            entry.path
        )));
    }
    let sha256 = format!("{:x}", hash.finalize());
    if let Some(record) = expected
        && (bytes != record.bytes || sha256 != record.sha256)
    {
        return Err(invalid(format!(
            "update changed during export: {}",
            entry.path
        )));
    }
    Ok(FileRecord {
        path: entry.path.clone(),
        bytes,
        sha256,
    })
}

struct Stage {
    parent: Dir,
    dir: Option<Dir>,
    temporary: String,
    destination: OsString,
    identity: Option<(u64, u64)>,
}

impl Stage {
    fn new(parent: Dir, destination: OsString) -> Result<Self> {
        let temporary = format!(".orbis-export-{:032x}.tmp", fastrand::u128(..));
        parent.create_dir(&temporary)?;
        let mut stage = Self {
            parent,
            dir: None,
            temporary,
            destination,
            identity: None,
        };
        stage.dir = Some(stage.parent.open_dir(&stage.temporary)?);
        #[cfg(any(unix, windows))]
        {
            stage.identity = Some(directory_identity(stage.dir.as_ref().unwrap())?);
        }
        Ok(stage)
    }

    fn publish(
        self,
        entries: &BTreeMap<String, Entry>,
        bytes: u64,
        progress: &impl ExtractProgress,
    ) -> Result<Dir> {
        self.publish_with(entries, bytes, progress, publish_new)
    }

    fn publish_with(
        mut self,
        entries: &BTreeMap<String, Entry>,
        bytes: u64,
        progress: &impl ExtractProgress,
        rename: impl FnOnce(&Dir, &str, &Path) -> std::io::Result<()>,
    ) -> Result<Dir> {
        storage::sync_dir(self.dir.as_ref().unwrap())?;
        // Windows cannot rename a directory while it has an open directory handle.
        self.dir.take();
        let dir = match rename(&self.parent, &self.temporary, Path::new(&self.destination)) {
            Err(error) if unsupported_publication(&error) => {
                progress.phase("Publishing export on this filesystem");
                progress.bytes_total(bytes);
                copy_new_directory(
                    &self.parent,
                    &self.temporary,
                    Path::new(&self.destination),
                    entries
                        .values()
                        .map(|entry| (Path::new(&entry.path), entry.directory)),
                    |bytes| {
                        if progress.is_cancelled() {
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        progress.bytes_processed(bytes);
                        Ok(())
                    },
                )
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::Interrupted && progress.is_cancelled() {
                        super::InstallError::from(ExtractError::Cancelled)
                    } else {
                        error.into()
                    }
                })?
            }
            result => {
                result?;
                let dir = self.parent.open_dir(&self.destination)?;
                if self
                    .identity
                    .is_some_and(|identity| directory_identity(&dir).ok() != Some(identity))
                {
                    return Err(invalid("export destination changed during publication"));
                }
                dir
            }
        };
        if let Err(error) = storage::sync_dir(&self.parent) {
            progress.warning(&format!(
                "Export completed, but syncing its parent directory failed: {error}"
            ));
        }
        Ok(dir)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.dir.take();
        let _ = remove_staging(&self.parent, Path::new(&self.temporary), self.identity);
    }
}

fn remove_staging(parent: &Dir, path: &Path, identity: Option<(u64, u64)>) -> io::Result<()> {
    if !parent.symlink_metadata(path)?.is_dir() {
        return Ok(());
    }
    let root = match parent.open_dir(path) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    // Do not recurse into a replacement directory after the original was moved.
    #[cfg(any(unix, windows))]
    if identity != Some(directory_identity(&root)?) {
        return Ok(());
    }
    #[cfg(not(any(unix, windows)))]
    let _ = identity;
    // exFAT on macOS removes AppleDouble sidecars alongside their associated
    // files. A previously enumerated sidecar may therefore disappear before
    // unlink. Tolerate those missing entries at every level of this private tree.
    let mut pending = vec![(PathBuf::new(), false)];
    while let Some((relative, visited)) = pending.pop() {
        let result = (|| {
            if visited {
                return root.remove_dir(&relative);
            }
            let dir = root.open_dir(if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                &relative
            })?;
            if !relative.as_os_str().is_empty() {
                pending.push((relative.clone(), true));
            }
            for entry in dir.entries()? {
                let entry = match entry {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    entry => entry?,
                };
                let child = relative.join(entry.file_name());
                match root.symlink_metadata(&child) {
                    Ok(metadata) if metadata.is_dir() => pending.push((child, false)),
                    Ok(_) => match root.remove_file(&child) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                        _ => {}
                    },
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })();
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    drop(root);
    parent.remove_dir(path)
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
