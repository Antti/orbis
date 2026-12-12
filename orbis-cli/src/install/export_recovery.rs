//! The install lock serializes checkpoint updates. A checkpoint lives beside
//! the lock, so an interrupted JSON replacement cannot pollute the game tree.
//! Only a file recorded from its exclusive creation handle can be reclaimed.
use super::super::directory::{DirectoryIssue, DirectoryIssueKind, VerificationTarget};
use super::*;
use crate::fs_output::{file_identity, reclaimable_bytes, still_owned};
use crate::inventory::FileSnapshot;
use cap_std::fs::File;
use serde::{Deserialize, Serialize};
use std::io::Seek;

pub(super) const PREFIX: &str = ".orbis-resume-";

pub(super) struct Journal<'a> {
    manager: &'a Dir,
    name: String,
}

impl<'a> Journal<'a> {
    pub fn new(manager: &'a Dir, output: &Dir) -> Result<Self> {
        let (volume, id) = directory_identity(output)?;
        Ok(Self {
            manager,
            name: format!("export-{volume:016x}-{id:016x}.json"),
        })
    }

    pub fn read(&self) -> Result<Option<Checkpoint>> {
        if !storage::exists(self.manager, &self.name)? {
            return Ok(None);
        }
        Ok(Some(storage::read_json(self.manager, &self.name)?))
    }

    pub fn record(&self, checkpoint: &Checkpoint) -> io::Result<()> {
        storage::write_json(self.manager, &self.name, checkpoint).map_err(io::Error::other)
    }

    pub fn clear(&self) -> Result<()> {
        match self.manager.remove_file(&self.name) {
            Ok(()) => storage::sync_dir(self.manager),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Identity {
    id: (u64, u64),
    created: Option<std::time::SystemTime>,
    first_write: u64,
}

impl Identity {
    fn read(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            id: file_identity(file)?,
            created: meta.created().ok().map(|t| t.into_std()),
            first_write: meta.len(),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    target: String,
    temporary: String,
    stage: Identity,
    fallback: Option<Identity>,
}

impl Checkpoint {
    pub fn staged(target: &str, temporary: &str, file: &File) -> io::Result<Self> {
        Ok(Self {
            target: target.to_owned(),
            temporary: temporary.to_owned(),
            stage: Identity::read(file)?,
            fallback: None,
        })
    }

    pub fn fallback(&mut self, file: &File) -> io::Result<()> {
        self.fallback = Some(Identity::read(file)?);
        Ok(())
    }

    fn matches_stage(&self, path: &str) -> bool {
        let Some(hex) = self
            .temporary
            .strip_prefix(PREFIX)
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            return false;
        };
        hex.len() == 32
            && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && path.rsplit('/').next() == Some(&self.temporary)
            && Path::new(path).parent() == Path::new(&self.target).parent()
    }
}

fn conflict(issue: &DirectoryIssue) -> super::super::InstallError {
    invalid(format!(
        "resume refuses {} file {}; preserve or remove the conflict before retrying",
        issue.kind, issue.path
    ))
}

/// Recovery must check the live destination after reading a potentially
/// large file, immediately before unlinking it.
pub(super) struct RecoveryGuard<'a> {
    pub(super) target: &'a VerificationTarget<'a>,
    pub(super) dir: &'a Dir,
    pub(super) manifest: &'a ExportManifest,
}

impl RecoveryGuard<'_> {
    fn checked_dir(&self, progress: &impl ExtractProgress) -> Result<&Dir> {
        self.target
            .check_destination(self.dir, self.manifest, progress)?;
        Ok(self.dir)
    }
}

struct OwnedFile {
    path: PathBuf,
    file: File,
    snapshot: FileSnapshot,
    digest: [u8; 32],
}

impl OwnedFile {
    fn inspect(
        root: &Dir,
        issue: &DirectoryIssue,
        identity: &Identity,
        source: &mut File,
        progress: &impl ExtractProgress,
    ) -> Result<Self> {
        let path = Path::new(&issue.path);
        let (parent, name) = open_parent(root, path)?;
        if !parent.symlink_metadata(name)?.is_file() {
            return Err(conflict(issue));
        }
        let mut file = parent.open(name)?;
        let snapshot = FileSnapshot::capture(&file)?;
        let metadata = &snapshot.metadata;
        if file_identity(&file)? != identity.id
            || metadata.created().ok().map(|t| t.into_std()) != identity.created
            || metadata.len() < identity.first_write
        {
            return Err(conflict(issue));
        }
        progress.phase("Checking interrupted export file");
        progress.bytes_total(metadata.len());
        let digest =
            checked_digest(&mut file, Some(source), progress)?.ok_or_else(|| conflict(issue))?;
        Ok(Self {
            path: path.into(),
            file,
            snapshot,
            digest,
        })
    }

    fn reclaimable(&self) -> u64 {
        reclaimable_bytes(&self.file)
    }

    fn remove(mut self, guard: &RecoveryGuard<'_>, progress: &impl ExtractProgress) -> Result<()> {
        // Another copy may have taken minutes to inspect. A same-size edit
        // can preserve mtime, so check the pinned file's bytes again.
        progress.phase("Rechecking interrupted export file");
        progress.bytes_total(self.snapshot.metadata.len());
        self.file.rewind()?;
        let digest = checked_digest(&mut self.file, None, progress)?;
        let (parent, name) = open_parent(guard.checked_dir(progress)?, &self.path)?;
        if digest != Some(self.digest)
            || !self
                .snapshot
                .unchanged(&FileSnapshot::capture(&self.file)?)?
            || !still_owned(&parent, Path::new(name), file_identity(&self.file)?)?
        {
            return Err(invalid(format!(
                "resume file changed before recovery: {}",
                self.path.display()
            )));
        }
        parent.remove_file(name)?;
        drop(self.file);
        storage::sync_dir(&parent)
    }
}

pub(super) fn open_parent<'a>(root: &Dir, path: &'a Path) -> Result<(Dir, &'a std::ffi::OsStr)> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("invalid resume path"))?;
    let parent = storage::open_checked_dir(root, path.parent().unwrap_or(Path::new("")))?;
    Ok((parent, name))
}

/// While inspecting, only fingerprint a matching source prefix. During cleanup
/// the saved digest is authoritative, even if the source has since changed.
fn checked_digest(
    mut file: impl Read,
    source: Option<&mut dyn Read>,
    progress: &impl ExtractProgress,
) -> Result<Option<[u8; 32]>> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut reference = source.map(|reader| (reader, vec![0; buffer.len()]));
    loop {
        check_cancelled(progress)?;
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(Some(hash.finalize().into()));
        }
        if let Some((input, expected)) = &mut reference {
            match input.read_exact(&mut expected[..n]) {
                Ok(()) if buffer[..n] == expected[..n] => {}
                Ok(()) => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        hash.update(&buffer[..n]);
        progress.bytes_processed(n as u64);
    }
}

/// A partial destination is recoverable only alongside the complete stage
/// it was copied from. A lone changed destination is always a conflict.
pub(super) struct Recovery {
    stage: OwnedFile,
    partial: Option<OwnedFile>,
}

impl Recovery {
    pub fn inspect(
        root: &Dir,
        prepared: &PreparedExport,
        manager: Option<&Dir>,
        conflicts: &[DirectoryIssue],
        progress: &impl ExtractProgress,
    ) -> Result<Option<Self>> {
        let Some(first) = conflicts.first() else {
            return Ok(None);
        };
        let manager = manager.ok_or_else(|| conflict(first))?;
        let checkpoint = Journal::new(manager, root)?
            .read()?
            .ok_or_else(|| conflict(first))?;
        let entry = prepared
            .entries
            .get(&checkpoint.target.to_ascii_lowercase())
            .filter(|entry| !entry.directory && entry.path == checkpoint.target)
            .ok_or_else(|| conflict(first))?;
        let (source, _) = prepared.source(entry)?;
        let mut stage = None;
        let mut partial = None;
        // Use only paths discovered by the verifier, never one from a checkpoint.
        for issue in conflicts {
            match issue.kind {
                DirectoryIssueKind::Unexpected if checkpoint.matches_stage(&issue.path) => {
                    stage = Some(OwnedFile::inspect(
                        root,
                        issue,
                        &checkpoint.stage,
                        &mut source.open(&entry.path)?,
                        progress,
                    )?);
                }
                DirectoryIssueKind::Changed if issue.path == entry.path => {
                    let id = checkpoint
                        .fallback
                        .as_ref()
                        .ok_or_else(|| conflict(issue))?;
                    partial = Some(OwnedFile::inspect(
                        root,
                        issue,
                        id,
                        &mut source.open(&entry.path)?,
                        progress,
                    )?);
                }
                _ => return Err(conflict(issue)),
            }
        }
        let stage = stage.ok_or_else(|| conflict(first))?;
        if partial.is_some() && stage.snapshot.metadata.len() != entry.bytes {
            return Err(conflict(first));
        }
        Ok(Some(Self { stage, partial }))
    }

    pub fn target(&self) -> Option<&str> {
        self.partial.as_ref()?.path.to_str()
    }

    pub fn reclaimable(&self) -> u64 {
        self.stage
            .reclaimable()
            .saturating_add(self.partial.as_ref().map_or(0, OwnedFile::reclaimable))
    }

    pub fn remove(self, guard: &RecoveryGuard<'_>, progress: &impl ExtractProgress) -> Result<()> {
        // Keep both the checkpoint and the staging file until the partial
        // destination is gone. A second interruption can retry either step.
        for file in self.partial.into_iter().chain([self.stage]) {
            file.remove(guard, progress)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SilentProgress, install::InstallError};

    #[test]
    fn a_source_read_failure_is_not_a_content_conflict() {
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
        let candidate = &b"DATA"[..];
        for mut source in [&b"DA"[..], &b"DIFF"[..]] {
            assert_eq!(
                checked_digest(candidate, Some(&mut source), &SilentProgress).unwrap(),
                None
            );
        }
        let error = checked_digest(candidate, Some(&mut Unreadable), &SilentProgress).unwrap_err();
        assert!(
            matches!(error, InstallError::Io { source } if source.kind() == io::ErrorKind::PermissionDenied)
        );
    }
}
