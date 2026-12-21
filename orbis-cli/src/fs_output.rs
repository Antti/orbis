//! Publish staged output without replacing a concurrently created destination.
use cap_std::fs::{Dir, File, OpenOptions};
use std::{
    ffi::{OsStr, OsString},
    io,
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

/// Owns an exclusively created temporary file beside its destination inside one
/// opened directory handle. Cleanup is armed only after `create_new` succeeds,
/// and drop removes the temporary only when its file identity still matches.
pub(crate) struct StagedNewFile {
    parent: Dir,
    temporary: Option<String>,
    destination: OsString,
    file: File,
}

impl StagedNewFile {
    pub(crate) fn create(
        parent: Dir,
        prefix: &str,
        destination: &OsStr,
        options: &OpenOptions,
    ) -> io::Result<Self> {
        let destination = require_single_name(Path::new(destination))?.to_owned();
        let mut open = options.clone();
        // A fallback copy can read the creation handle even when the file
        // mode prevents reopening the staging name for reading.
        open.read(true).write(true).create_new(true);
        for _ in 0..128 {
            let temporary = format!("{prefix}{:032x}.tmp", fastrand::u128(..));
            require_single_name(Path::new(&temporary))?;
            match parent.open_with(&temporary, &open) {
                Ok(file) => {
                    return Ok(Self {
                        parent,
                        temporary: Some(temporary),
                        destination,
                        file,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("cannot allocate a temporary output file"))
    }

    pub(crate) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    pub(crate) fn temporary(&self) -> &str {
        self.temporary.as_deref().expect("stage is pending")
    }

    pub(crate) fn publish(mut self, checkpoint: impl FnMut() -> io::Result<()>) -> io::Result<()> {
        self.publish_with(PublicationOps::SYSTEM, checkpoint, |_| Ok(()))
            .map_err(PublishFailure::into_io)
    }

    pub(crate) fn publish_tracking(
        mut self,
        ops: PublicationOps,
        checkpoint: impl FnMut() -> io::Result<()>,
        fallback: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        let result = self.publish_with(ops, checkpoint, fallback);
        if matches!(result, Err(PublishFailure::Partial { .. })) {
            // Recovery needs the complete stage as evidence for the partial
            // destination. Transfer cleanup to the journal instead of Drop.
            self.temporary.take();
        }
        result.map_err(PublishFailure::into_io)
    }

    fn publish_with(
        &mut self,
        ops: PublicationOps,
        checkpoint: impl FnMut() -> io::Result<()>,
        fallback: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<(), PublishFailure> {
        (ops.sync)(&self.file)?;
        let temporary = self.temporary();
        let destination = Path::new(&self.destination);
        publish_tracked(
            &self.parent,
            destination,
            checkpoint,
            || {
                if !self.owns_temporary(temporary)? {
                    return Err(io::Error::other("staging file replaced before publication"));
                }
                (ops.rename)(&self.parent, temporary, destination)
            },
            || {
                let mut source = self.file.try_clone()?;
                source.rewind()?;
                Ok(source)
            },
            fallback,
            &ops,
        )?;
        // Do not advance the checkpoint until the staging name is gone.
        Ok(self.cleanup()?)
    }

    fn owns_temporary(&self, temporary: &str) -> io::Result<bool> {
        // Keep the handle alive through publication and cleanup, even on sync failure.
        // exFAT can change the synthetic inode at the first allocation.
        still_owned(
            &self.parent,
            Path::new(temporary),
            file_identity(&self.file)?,
        )
    }

    fn cleanup(&mut self) -> io::Result<()> {
        let Some(temporary) = self.temporary.take() else {
            return Ok(());
        };
        match self.owns_temporary(&temporary) {
            Ok(true) => self.parent.remove_file(temporary),
            Ok(false) => Err(io::Error::other("staging file replaced before cleanup")),
            // Exclusive rename already consumed the staging name.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for StagedNewFile {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Record a new file's identity once its first allocation has happened. An empty
/// file still gets a checkpoint, on the first (empty) read.
pub(crate) fn write_chunk(
    file: &mut File,
    bytes: &[u8],
    on_first: &mut Option<impl FnOnce(&File) -> io::Result<()>>,
    write_all: fn(&mut File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    // write_all can fail after allocating and writing a prefix. Capture the
    // identity from the live handle even then, before cleanup is attempted.
    let written = write_all(file, bytes);
    let recorded = on_first.take().map_or(Ok(()), |record| record(file));
    written.and(recorded)
}

fn require_single_name(path: &Path) -> io::Result<&OsStr> {
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) if path.as_os_str() == name => Ok(name),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "publication requires a single filename within the target directory",
        )),
    }
}

/// Write a new JSON report beside its temporary file. Prefer exclusive rename
/// and fall back to an exclusive copy on filesystems such as macOS exFAT.
pub fn save_new_json(destination: &Path, report: &impl serde::Serialize) -> io::Result<()> {
    let name = destination
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a report filename"))?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = Dir::open_ambient_dir(parent, cap_std::ambient_authority())?;
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        let mut private = options;
        cap_std::fs::OpenOptionsExt::mode(&mut private, 0o600);
        private
    };
    let mut staged = StagedNewFile::create(dir, ".orbis-report-", name, &options)?;
    let mut writer = io::BufWriter::new(staged.file_mut());
    serde_json::to_writer_pretty(&mut writer, report)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    drop(writer);
    staged.publish(|| Ok(()))
}

/// Prefer atomic publication. Filesystems such as macOS exFAT reject exclusive
/// rename and hard links, but still support exclusive file creation. On those
/// filesystems copy the completed staging file into a newly created destination.
/// This preserves no-overwrite semantics, but readers can see the final copy in
/// progress. The caller owns cleanup of the original staging file in either case.
pub(crate) fn publish_new_file(
    parent: &Dir,
    temporary: &str,
    destination: &Path,
    checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    publish_file_with(parent, temporary, destination, checkpoint, publish_new)
}

fn publish_file_with(
    parent: &Dir,
    temporary: &str,
    destination: &Path,
    checkpoint: impl FnMut() -> io::Result<()>,
    rename: impl FnOnce(&Dir, &str, &Path) -> io::Result<()>,
) -> io::Result<()> {
    require_single_name(Path::new(temporary))?;
    let destination = Path::new(require_single_name(destination)?);
    publish_tracked(
        parent,
        destination,
        checkpoint,
        || rename(parent, temporary, destination),
        || parent.open(temporary),
        |_| Ok(()),
        &PublicationOps::SYSTEM,
    )
    .map_err(PublishFailure::into_io)
}

pub(crate) struct PublicationOps {
    pub(crate) sync: fn(&File) -> io::Result<()>,
    pub(crate) rename: fn(&Dir, &str, &Path) -> io::Result<()>,
    pub(crate) write_fallback: fn(&mut File, &[u8]) -> io::Result<()>,
    pub(crate) remove_partial: fn(&Dir, &Path) -> io::Result<()>,
}

impl PublicationOps {
    pub(crate) const SYSTEM: Self = Self {
        sync: File::sync_all,
        rename: publish_new,
        write_fallback: Write::write_all,
        remove_partial: |dir, path| dir.remove_file(path),
    };
}

#[derive(Debug)]
enum PublishFailure {
    Io(io::Error),
    Partial { copy: io::Error, cleanup: io::Error },
}

impl From<io::Error> for PublishFailure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl PublishFailure {
    fn into_io(self) -> io::Error {
        match self {
            Self::Io(error) => error,
            Self::Partial { copy, cleanup } => io::Error::other(format!(
                "copy failed ({copy}) and the partial destination could not be removed ({cleanup})"
            )),
        }
    }
}

fn publish_tracked(
    parent: &Dir,
    destination: &Path,
    mut checkpoint: impl FnMut() -> io::Result<()>,
    rename: impl FnOnce() -> io::Result<()>,
    open_source: impl FnOnce() -> io::Result<File>,
    fallback: impl FnOnce(&File) -> io::Result<()>,
    ops: &PublicationOps,
) -> Result<(), PublishFailure> {
    checkpoint()?;
    match rename() {
        Err(error) if unsupported_publication(&error) => {}
        result => return result.map_err(PublishFailure::Io),
    }
    let mut source = open_source()?;
    let metadata = source.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "copy publication requires a regular file",
        )
        .into());
    }
    // O_EXCL/create_new refuses existing files, directories, and symlinks. Never
    // emulate NOREPLACE with an existence check followed by ordinary rename.
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    // Keep a private staging file private when rename requires a fallback copy.
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::mode(
        &mut options,
        cap_std::fs::PermissionsExt::mode(&metadata.permissions()) & 0o666,
    );
    // Read first so a read failure or cancellation cannot strand an
    // empty, unrecorded destination.
    let mut buffer = vec![0; 1024 * 1024];
    let mut n = source.read(&mut buffer)?;
    checkpoint()?;
    let mut output = parent.open_with(destination, &options)?;
    let result = (|| {
        let mut copied = 0;
        let mut on_first = Some(fallback);
        loop {
            write_chunk(&mut output, &buffer[..n], &mut on_first, ops.write_fallback)?;
            if n == 0 {
                break;
            }
            copied += n as u64;
            checkpoint()?;
            n = source.read(&mut buffer)?;
        }
        if copied != metadata.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "staging file changed during publication",
            ));
        }
        output.sync_all()
    })();
    let Err(copy) = result else { return Ok(()) };
    // exFAT can change identity on first allocation. Keep the handle
    // alive through cleanup and check the current identity before unlinking.
    let cleanup = file_identity(&output).and_then(|id| {
        if still_owned(parent, destination, id)? {
            (ops.remove_partial)(parent, destination)?;
        }
        Ok(())
    });
    match cleanup {
        Ok(()) => Err(copy.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(copy.into()),
        Err(cleanup) => Err(PublishFailure::Partial { copy, cleanup }),
    }
}

pub(crate) fn unsupported_publication(error: &io::Error) -> bool {
    // Darwin has distinct ENOTSUP (45) and EOPNOTSUPP (102). Rust currently
    // classifies the former as Uncategorized, though exFAT returns it here.
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error()) {
        return true;
    }
    // Linux filesystems (including older FUSE drivers) may reject the
    // RENAME_NOREPLACE flag with EINVAL. All callers use validated relative
    // paths and this one flag; exclusive-create fallback still refuses conflicts.
    #[cfg(target_os = "linux")]
    if error.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) {
        return true;
    }
    error.kind() == io::ErrorKind::Unsupported
}

/// Publish a completed directory on filesystems without exclusive rename.
/// The destination is reserved with mkdir, then populated using exclusive file
/// creation. It is visible while copying and requires space for both trees.
/// Copy only planned paths, parents before children: the filesystem may have
/// generated metadata sidecars in staging which must not be copied as game data.
pub(crate) fn copy_new_directory<'a>(
    parent: &Dir,
    temporary: &str,
    destination: &Path,
    entries: impl IntoIterator<Item = (&'a Path, bool)>,
    mut checkpoint: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<Dir> {
    checkpoint(0)?;
    let source = parent.open_dir(temporary)?;
    parent.create_dir(destination)?; // Fails even for an existing empty directory.
    let dir = parent.open_dir(destination)?;
    let identity = directory_identity(&dir)?;
    let mut copy = DirectoryCopy {
        parent,
        destination,
        dir: Some(dir),
        identity,
        created: Vec::new(),
        complete: false,
    };
    let mut buffer = vec![0; 1024 * 1024];
    for (path, directory) in entries {
        checkpoint(0)?;
        let meta = source.symlink_metadata(path)?;
        let output_dir = copy.dir.as_ref().unwrap();
        if directory && meta.is_dir() {
            output_dir.create_dir(path)?;
            let identity = directory_identity(&output_dir.open_dir(path)?)?;
            copy.created.push((path.to_owned(), true, identity));
        } else if !directory && meta.is_file() {
            let mut input = source.open(path)?;
            if !input.metadata()?.is_file() {
                return Err(io::Error::other("staging file changed during publication"));
            }
            let mut output = output_dir.open_with(
                path,
                OpenOptions::new().read(true).write(true).create_new(true),
            )?;
            let result = (|| {
                let mut bytes = 0;
                loop {
                    checkpoint(0)?;
                    let n = input.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    output.write_all(&buffer[..n])?;
                    bytes += n as u64;
                    checkpoint(n as u64)?;
                }
                if bytes != meta.len() {
                    return Err(io::Error::other("staging file changed during publication"));
                }
                output.sync_all()
            })();
            // exFAT assigns a new identity on the first write. Record the
            // live handle after copying, including when the copy failed.
            copy.created
                .push((path.to_owned(), false, file_identity(&output)?));
            result?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "staging entry type changed during publication",
            ));
        }
    }
    // Children must reach disk before their parent. Windows does not support
    // the directory syncing used here, matching the export's normal path.
    #[cfg(unix)]
    {
        let dir = copy.dir.as_ref().unwrap();
        for (path, directory, _) in copy.created.iter().rev() {
            checkpoint(0)?;
            if *directory {
                dir.open_dir(path)?.open(".")?.sync_all()?;
            }
        }
        dir.open(".")?.sync_all()?;
    }
    checkpoint(0)?;
    if !directory_still_owned(parent, destination, identity) {
        return Err(io::Error::other(
            "export destination changed during publication",
        ));
    }
    copy.complete = true;
    Ok(copy.dir.take().unwrap())
}

struct DirectoryCopy<'a> {
    parent: &'a Dir,
    destination: &'a Path,
    dir: Option<Dir>,
    identity: (u64, u64),
    // Creation order guarantees child directories are removed before parents.
    created: Vec<(PathBuf, bool, (u64, u64))>,
    complete: bool,
}

impl Drop for DirectoryCopy<'_> {
    fn drop(&mut self) {
        if self.complete || !directory_still_owned(self.parent, self.destination, self.identity) {
            return;
        }
        let dir = self.dir.as_ref().unwrap();
        for (path, directory, identity) in self.created.iter().rev() {
            if *directory {
                if directory_still_owned(dir, path, *identity) {
                    // Never recursively remove entries created by someone else.
                    let _ = dir.remove_dir(path);
                }
            } else if let Ok(true) = still_owned(dir, path, *identity) {
                let _ = dir.remove_file(path);
            }
        }
        // Windows requires closing our directory handle before removal.
        self.dir.take();
        if directory_still_owned(self.parent, self.destination, self.identity) {
            let _ = self.parent.remove_dir(self.destination);
        }
    }
}

pub(crate) fn directory_identity(dir: &Dir) -> io::Result<(u64, u64)> {
    file_identity(&File::from_std(dir.try_clone()?.into_std_file()))
}

/// Keeps the selected directory alive while its pathname can be moved or reused.
#[derive(Debug)]
pub(crate) struct PinnedDirectory(File);

impl PinnedDirectory {
    pub(crate) fn new(dir: &Dir) -> io::Result<Self> {
        #[cfg(not(windows))]
        let file = dir.try_clone()?.into_std_file();
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

            // cap-std denies delete sharing during traversal. Keep a separate
            // handle with std's default delete sharing so idle selections can move.
            let path = winx::file::get_file_path(&dir.try_clone()?.into_std_file())?;
            std::fs::File::options()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?
        };
        Ok(Self(File::from_std(file)))
    }

    pub(crate) fn matches(&self, dir: &Dir) -> io::Result<bool> {
        Ok(is_linked(&self.0)? && file_identity(&self.0)? == directory_identity(dir)?)
    }
}

#[cfg(unix)]
fn is_linked(file: &File) -> io::Result<bool> {
    use cap_std::fs::MetadataExt;
    Ok(file.metadata()?.nlink() != 0)
}

#[cfg(windows)]
fn is_linked(file: &File) -> io::Result<bool> {
    let info = standard_info(file)?;
    Ok(info.DeletePending == 0 && info.NumberOfLinks != 0)
}

/// Only the last link can release space. Treat missing allocation or link
/// information as zero credit until the filesystem can be measured again.
pub(crate) fn reclaimable_bytes(file: &File) -> u64 {
    #[cfg(unix)]
    if let Ok(metadata) = file.metadata() {
        use cap_std::fs::MetadataExt;
        if metadata.nlink() == 1 {
            return metadata.blocks().saturating_mul(512).min(metadata.len());
        }
    }
    #[cfg(windows)]
    if let Ok(info) = standard_info(file)
        && info.DeletePending == 0
        && info.NumberOfLinks == 1
    {
        return u64::try_from(info.AllocationSize.min(info.EndOfFile)).unwrap_or_default();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = file;
    0
}

#[cfg(windows)]
fn standard_info(
    file: &File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::FILE_STANDARD_INFO> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };
    let mut info = MaybeUninit::<FILE_STANDARD_INFO>::uninit();
    // The handle is live, and a successful call initializes the entire buffer.
    unsafe {
        if GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.assume_init())
    }
}

#[cfg(not(any(unix, windows)))]
fn is_linked(_file: &File) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

fn directory_still_owned(parent: &Dir, path: &Path, identity: (u64, u64)) -> bool {
    parent
        .symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir())
        && parent
            .open_dir(path)
            .and_then(|dir| directory_identity(&dir))
            .is_ok_and(|current| current == identity)
}

pub(crate) fn still_owned(parent: &Dir, path: &Path, identity: (u64, u64)) -> io::Result<bool> {
    let metadata = parent.symlink_metadata(path)?;
    if !metadata.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        // The creator may have write permission only. lstat already has
        // both identity fields and does not follow a replacement symlink.
        use cap_std::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()) == identity)
    }
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt;
        let handle = parent.open_with(path, OpenOptions::new().access_mode(0))?;
        Ok(file_identity(&handle)? == identity)
    }
    #[cfg(not(any(unix, windows)))]
    Ok(file_identity(&parent.open(path)?)? == identity)
}

#[cfg(unix)]
pub(crate) fn file_identity(file: &File) -> io::Result<(u64, u64)> {
    use cap_std::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
pub(crate) fn file_identity(file: &File) -> io::Result<(u64, u64)> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The file handle remains live and the API initializes info on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_identity(_file: &File) -> io::Result<(u64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity unavailable",
    ))
}

#[cfg(unix)]
pub(crate) fn path_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
pub(crate) fn path_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = std::fs::File::options()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    file_identity(&File::from_std(file))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn path_identity(_path: &Path) -> io::Result<(u64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity unavailable",
    ))
}

pub(crate) fn publish_new(parent: &Dir, temporary: &str, destination: &Path) -> io::Result<()> {
    require_single_name(Path::new(temporary))?;
    let destination = Path::new(require_single_name(destination)?);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        rustix::fs::renameat_with(
            parent,
            temporary,
            parent,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        // cap-std's Windows directory handles deny FILE_SHARE_DELETE, keeping
        // the directory stable during path-based operations (as in its rename).
        // Only single filenames, never archive-controlled parents, are joined.
        let directory = parent.try_clone()?.into_std_file();
        let root = winx::file::get_file_path(&directory)?;
        let from: Vec<_> = root
            .join(temporary)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let to: Vec<_> = root
            .join(destination)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // No REPLACE_EXISTING or COPY_ALLOWED: fail if the destination appears,
        // and rename within this directory without requiring hard-link support.
        let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        parent.hard_link(temporary, parent, destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    fn unsupported(_: &Dir, _: &str, _: &Path) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        return Err(io::Error::from_raw_os_error(
            rustix::io::Errno::NOTSUP.raw_os_error(),
        ));
        #[cfg(not(target_os = "macos"))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn setup() -> (tempfile::TempDir, Dir) {
        let temp = match std::env::var_os("ORBIS_TEST_EXTRACT_ROOT") {
            Some(root) => tempfile::tempdir_in(root).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        dir.write("staged", b"COMPLETE").unwrap();
        (temp, dir)
    }

    #[test]
    fn saves_new_reports_on_a_configured_external_filesystem() {
        let (tmp, _) = setup();
        let report = tmp.path().join("report.json");
        save_new_json(&report, &["first"]).unwrap();
        assert!(save_new_json(&report, &["second"]).is_err());
        let saved: Vec<String> = serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap();
        assert_eq!(saved, ["first"]);
    }

    fn directory_setup() -> (tempfile::TempDir, Dir) {
        let temp = match std::env::var_os("ORBIS_TEST_EXPORT_ROOT") {
            Some(root) => tempfile::tempdir_in(root).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        dir.create_dir_all("tree/nested/empty").unwrap();
        dir.write("tree/nested/file", vec![b'A'; 2 * 1024 * 1024])
            .unwrap();
        (temp, dir)
    }

    fn copy_test_directory(
        dir: &Dir,
        checkpoint: impl FnMut(u64) -> io::Result<()>,
    ) -> io::Result<()> {
        copy_new_directory(
            dir,
            "tree",
            Path::new("final"),
            [
                (Path::new("nested"), true),
                (Path::new("nested/empty"), true),
                (Path::new("nested/file"), false),
            ],
            checkpoint,
        )
        .map(drop)
    }

    #[test]
    fn directory_copy_preserves_contents_and_empty_directories() {
        let (_temp, dir) = directory_setup();
        let mut bytes = 0;
        copy_test_directory(&dir, |n| {
            bytes += n;
            Ok(())
        })
        .unwrap();
        assert_eq!(bytes, 2 * 1024 * 1024);
        assert!(dir.metadata("final/nested/empty").unwrap().is_dir());
        assert_eq!(
            dir.read("final/nested/file").unwrap(),
            dir.read("tree/nested/file").unwrap()
        );
        dir.write("final/nested/file", b"EDITED").unwrap();
        assert_eq!(dir.metadata("tree/nested/file").unwrap().len(), bytes);
    }

    #[test]
    fn directory_copy_refuses_existing_destinations() {
        for directory in [false, true] {
            let (_temp, dir) = directory_setup();
            if directory {
                dir.create_dir("final").unwrap();
            } else {
                dir.write("final", b"KEEP").unwrap();
            }
            assert!(copy_test_directory(&dir, |_| Ok(())).is_err());
            if directory {
                assert_eq!(dir.open_dir("final").unwrap().entries().unwrap().count(), 0);
            } else {
                assert_eq!(dir.read("final").unwrap(), b"KEEP");
            }
        }
    }

    #[test]
    fn directory_copy_cleans_up_after_cancellation_and_write_failure() {
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::StorageFull] {
            let (_temp, dir) = directory_setup();
            let error =
                copy_test_directory(
                    &dir,
                    |bytes| {
                        if bytes > 0 { Err(kind.into()) } else { Ok(()) }
                    },
                )
                .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(!dir.try_exists("final").unwrap());
            assert_eq!(
                dir.metadata("tree/nested/file").unwrap().len(),
                2 * 1024 * 1024
            );
        }
    }

    #[test]
    fn directory_copy_cleanup_preserves_concurrently_added_files() {
        let (_temp, dir) = directory_setup();
        let error = copy_test_directory(&dir, |bytes| {
            if bytes > 0 {
                dir.write("final/nested/keep", b"KEEP")?;
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(dir.read("final/nested/keep").unwrap(), b"KEEP");
        assert!(!dir.try_exists("final/nested/file").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_cleanup_preserves_replacement_files_and_roots() {
        for replace_root in [false, true] {
            let (_temp, dir) = directory_setup();
            dir.write("replacement", b"KEEP").unwrap();
            let error = copy_test_directory(&dir, |bytes| {
                if bytes > 0 {
                    if replace_root {
                        dir.rename("final", &dir, "moved")?;
                        dir.create_dir("final")?;
                        dir.write("final/keep", b"KEEP")?;
                    } else {
                        dir.rename("replacement", &dir, "final/nested/file")?;
                    }
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(
                dir.read(if replace_root {
                    "final/keep"
                } else {
                    "final/nested/file"
                })
                .unwrap(),
                b"KEEP"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_refuses_symlinks_in_staging_and_at_destination() {
        use std::os::unix::fs::symlink;
        let (temp, dir) = directory_setup();
        symlink("missing", temp.path().join("final")).unwrap();
        assert!(copy_test_directory(&dir, |_| Ok(())).is_err());
        assert_eq!(dir.read_link("final").unwrap(), Path::new("missing"));
        dir.remove_file("final").unwrap();
        dir.remove_file("tree/nested/file").unwrap();
        symlink("empty", temp.path().join("tree/nested/file")).unwrap();
        assert!(copy_test_directory(&dir, |_| Ok(())).is_err());
        assert!(!dir.try_exists("final").unwrap());
    }

    #[test]
    fn unsupported_rename_copies_complete_independent_file() {
        let (_temp, dir) = setup();
        publish_file_with(&dir, "staged", Path::new("final"), || Ok(()), unsupported).unwrap();
        assert_eq!(dir.read("final").unwrap(), b"COMPLETE");
        dir.write("final", b"EDITED").unwrap();
        assert_eq!(dir.read("staged").unwrap(), b"COMPLETE");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_rename_flags_use_exclusive_copy() {
        let (_temp, dir) = setup();
        publish_file_with(
            &dir,
            "staged",
            Path::new("final"),
            || Ok(()),
            |_, _, _| {
                Err(io::Error::from_raw_os_error(
                    rustix::io::Errno::INVAL.raw_os_error(),
                ))
            },
        )
        .unwrap();
        assert_eq!(dir.read("final").unwrap(), b"COMPLETE");
        assert!(
            publish_file_with(
                &dir,
                "staged",
                Path::new("final"),
                || Ok(()),
                |_, _, _| {
                    Err(io::Error::from_raw_os_error(
                        rustix::io::Errno::INVAL.raw_os_error(),
                    ))
                }
            )
            .is_err()
        );
        assert_eq!(dir.read("final").unwrap(), b"COMPLETE");
    }

    #[test]
    fn other_rename_errors_do_not_trigger_a_copy() {
        for kind in [
            io::ErrorKind::AlreadyExists,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
        ] {
            let (_temp, dir) = setup();
            let error = publish_file_with(
                &dir,
                "staged",
                Path::new("final"),
                || Ok(()),
                |_, _, _| Err(kind.into()),
            )
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(!dir.try_exists("final").unwrap());
            assert_eq!(dir.read("staged").unwrap(), b"COMPLETE");
        }
    }

    #[test]
    fn fallback_preserves_files_and_directories_created_before_exclusive_open() {
        for directory in [false, true] {
            let (_temp, dir) = setup();
            let error = publish_file_with(
                &dir,
                "staged",
                Path::new("final"),
                || Ok(()),
                |parent, _, path| {
                    if directory {
                        parent.create_dir(path)?;
                    } else {
                        parent.write(path, b"KEEP")?;
                    }
                    Err(io::ErrorKind::Unsupported.into())
                },
            )
            .unwrap_err();
            // Windows may report access denied for an existing destination.
            // Both errors must leave the conflicting entry untouched.
            assert!(matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            ));
            if directory {
                assert!(dir.metadata("final").unwrap().is_dir());
            } else {
                assert_eq!(dir.read("final").unwrap(), b"KEEP");
            }
        }
    }

    #[test]
    fn failed_or_cancelled_copy_removes_only_its_partial_destination() {
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::StorageFull] {
            let (_temp, dir) = setup();
            dir.write("staged", vec![b'A'; 2 * 1024 * 1024]).unwrap();
            let mut calls = 0;
            let error = publish_file_with(
                &dir,
                "staged",
                Path::new("final"),
                || {
                    calls += 1;
                    if calls == 2 {
                        assert!(!dir.try_exists("final").unwrap());
                    }
                    if calls == 3 {
                        assert_eq!(dir.metadata("final").unwrap().len(), 1024 * 1024);
                        Err(kind.into())
                    } else {
                        Ok(())
                    }
                },
                unsupported,
            )
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(!dir.try_exists("final").unwrap());
            assert_eq!(dir.metadata("staged").unwrap().len(), 2 * 1024 * 1024);
        }
    }

    #[cfg(unix)]
    #[test]
    fn fallback_refuses_symlinks_and_cleanup_preserves_a_replacement() {
        use std::os::unix::fs::symlink;
        let (temp, dir) = setup();
        dir.write("other", b"KEEP").unwrap();
        symlink("other", temp.path().join("final")).unwrap();
        assert!(
            publish_file_with(&dir, "staged", Path::new("final"), || Ok(()), unsupported).is_err()
        );
        assert_eq!(dir.read("other").unwrap(), b"KEEP");
        dir.remove_file("final").unwrap();
        let mut calls = 0;
        let error = publish_file_with(
            &dir,
            "staged",
            Path::new("final"),
            || {
                calls += 1;
                if calls == 3 {
                    dir.rename("other", &dir, "final")?;
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            },
            unsupported,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(dir.read("final").unwrap(), b"KEEP");
    }

    #[test]
    fn fallback_never_copies_a_directory_as_a_file() {
        let (_temp, dir) = setup();
        dir.create_dir("directory").unwrap();
        assert!(
            publish_file_with(
                &dir,
                "directory",
                Path::new("final"),
                || Ok(()),
                unsupported
            )
            .is_err()
        );
        assert!(!dir.try_exists("final").unwrap());
    }

    #[test]
    fn publication_rejects_nested_and_special_paths() {
        let (_temp, dir) = setup();
        dir.create_dir("sub").unwrap();
        for bad in ["sub/final", "final/", ".", "..", "", "/final"] {
            assert_eq!(
                publish_new(&dir, "staged", Path::new(bad))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "publish_new accepted destination {bad:?}"
            );
            assert_eq!(
                publish_file_with(&dir, "staged", Path::new(bad), || Ok(()), unsupported)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "publish_file_with accepted destination {bad:?}"
            );
            assert_eq!(
                StagedNewFile::create(
                    dir.try_clone().unwrap(),
                    ".tmp-",
                    OsStr::new(bad),
                    &OpenOptions::new(),
                )
                .err()
                .unwrap()
                .kind(),
                io::ErrorKind::InvalidInput,
                "StagedNewFile accepted destination {bad:?}"
            );
        }
        assert_eq!(
            publish_new(&dir, "sub/staged", Path::new("final"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            StagedNewFile::create(
                dir.try_clone().unwrap(),
                "sub/.tmp-",
                OsStr::new("final"),
                &OpenOptions::new(),
            )
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!dir.try_exists("sub/final").unwrap());
    }

    #[test]
    fn an_external_hard_link_prevents_reclaiming_space() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        dir.write("stage", vec![42; 128 * 1024]).unwrap();
        let stage = dir.open("stage").unwrap();
        assert!(reclaimable_bytes(&stage) > 0);
        dir.hard_link("stage", &dir, "retained").unwrap();
        assert_eq!(reclaimable_bytes(&stage), 0);
    }

    #[test]
    fn staged_new_file_publishes_and_cleans_up_temporary_on_drop() {
        let (_temp, dir) = setup();
        let mut staged = StagedNewFile::create(
            dir.try_clone().unwrap(),
            ".orbis-test-",
            OsStr::new("abandoned"),
            &OpenOptions::new(),
        )
        .unwrap();
        let temp_name = staged.temporary().to_owned();
        staged.file_mut().write_all(b"PARTIAL").unwrap();
        drop(staged);
        assert!(!dir.try_exists(&temp_name).unwrap());
        assert!(!dir.try_exists("abandoned").unwrap());

        let mut staged = StagedNewFile::create(
            dir.try_clone().unwrap(),
            ".orbis-test-",
            OsStr::new("done"),
            &OpenOptions::new(),
        )
        .unwrap();
        let temp_name = staged.temporary().to_owned();
        staged.file_mut().write_all(b"COMPLETE").unwrap();
        staged.publish(|| Ok(())).unwrap();
        assert!(!dir.try_exists(&temp_name).unwrap());
        assert_eq!(dir.read("done").unwrap(), b"COMPLETE");
    }

    #[cfg(unix)]
    #[test]
    fn write_only_stages_can_be_published_and_discarded() {
        use cap_std::fs::{OpenOptionsExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        let mut options = OpenOptions::new();
        options.mode(0o200);
        for destination in ["abandon", "rename", "copy"] {
            let mut staged = StagedNewFile::create(
                dir.try_clone().unwrap(),
                ".test-",
                OsStr::new(destination),
                &options,
            )
            .unwrap();
            staged.file_mut().write_all(b"PRIVATE").unwrap();
            let name = staged.temporary().to_owned();
            assert_eq!(dir.metadata(&name).unwrap().permissions().mode() & 0o444, 0);
            match destination {
                "abandon" => drop(staged),
                "rename" => staged.publish(|| Ok(())).unwrap(),
                _ => staged
                    .publish_tracking(
                        PublicationOps {
                            rename: unsupported,
                            ..PublicationOps::SYSTEM
                        },
                        || Ok(()),
                        |_| Ok(()),
                    )
                    .unwrap(),
            }
            assert!(!dir.try_exists(&name).unwrap());
            if destination == "abandon" {
                assert!(!dir.try_exists(destination).unwrap());
            } else {
                let saved = dir.metadata(destination).unwrap();
                assert_eq!(saved.permissions().mode() & 0o444, 0);
                assert_eq!(saved.len(), 7);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn fallback_reports_stage_cleanup_failure_before_the_next_copy() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        let mut staged = StagedNewFile::create(
            dir.try_clone().unwrap(),
            ".test-",
            OsStr::new("final"),
            &OpenOptions::new(),
        )
        .unwrap();
        staged.file_mut().write_all(b"COMPLETE").unwrap();
        let name = staged.temporary().to_owned();
        let original = tmp.path().metadata().unwrap().permissions();
        let result = staged.publish_tracking(
            PublicationOps {
                rename: unsupported,
                ..PublicationOps::SYSTEM
            },
            || Ok(()),
            |_| std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o500)),
        );
        std::fs::set_permissions(tmp.path(), original).unwrap();
        assert_eq!(dir.read("final").unwrap(), b"COMPLETE");
        // A privileged test runner may still unlink in a read-only directory.
        if dir.try_exists(&name).unwrap() {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(dir.read(name).unwrap(), b"COMPLETE");
        } else {
            result.unwrap();
        }
    }

    #[test]
    fn sync_failure_removes_the_owned_stage_before_publication() {
        let (_temp, dir) = setup();
        let mut staged = StagedNewFile::create(
            dir.try_clone().unwrap(),
            ".test-",
            OsStr::new("final"),
            &OpenOptions::new(),
        )
        .unwrap();
        let name = staged.temporary().to_owned();
        staged.file_mut().write_all(b"DATA").unwrap();
        let error = staged
            .publish_tracking(
                PublicationOps {
                    sync: |_| Err(io::ErrorKind::StorageFull.into()),
                    ..PublicationOps::SYSTEM
                },
                || panic!("published after a failed sync"),
                |_| panic!("fell back after a failed sync"),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(!dir.try_exists(name).unwrap());
        assert!(!dir.try_exists("final").unwrap());
    }

    #[test]
    fn staged_new_file_preserves_existing_and_replaced_files() {
        let (_temp, dir) = setup();
        dir.write("existing.tmp", b"KEEP").unwrap();
        let staged = StagedNewFile::create(
            dir.try_clone().unwrap(),
            ".test-",
            OsStr::new("existing.tmp"),
            &OpenOptions::new(),
        )
        .unwrap();
        let error = staged.publish(|| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(dir.read("existing.tmp").unwrap(), b"KEEP");

        #[cfg(unix)]
        {
            let mut staged = StagedNewFile::create(
                dir.try_clone().unwrap(),
                ".orbis-test-",
                OsStr::new("final"),
                &OpenOptions::new(),
            )
            .unwrap();
            let temp_name = staged.temporary().to_owned();
            staged.file_mut().write_all(b"OURS").unwrap();
            dir.remove_file(&temp_name).unwrap();
            dir.write(&temp_name, b"REPLACEMENT").unwrap();
            drop(staged);
            assert_eq!(dir.read(&temp_name).unwrap(), b"REPLACEMENT");
        }
    }
}
