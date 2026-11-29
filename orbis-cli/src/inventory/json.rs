//! Bounded manifest reads and durable replacement through a temporary file.
use super::{InventoryError, Result, check_cancelled, invalid};
use crate::fs_output::file_identity;
use crate::{ExtractProgress, SilentProgress};
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{Read, Write};

pub(crate) const MAX_JSON: u64 = 64 * 1024 * 1024;

pub(crate) fn read_json<T: DeserializeOwned>(dir: &Dir, name: &str) -> Result<T> {
    JsonFile::open(dir, name)?.read(&SilentProgress)
}

pub(crate) struct JsonFile {
    file: File,
    metadata: Metadata,
}

impl JsonFile {
    pub(crate) fn open(dir: &Dir, name: &str) -> Result<Self> {
        if !dir.symlink_metadata(name)?.is_file() {
            return Err(invalid("expected a regular file, not a symlink"));
        }
        let file = dir.open(name)?;
        let metadata = file.metadata()?;
        Ok(Self { file, metadata })
    }

    pub(crate) fn read<T: DeserializeOwned>(
        &mut self,
        progress: &impl ExtractProgress,
    ) -> Result<T> {
        if self.metadata.len() > MAX_JSON {
            return Err(InventoryError::ManifestTooLarge);
        }
        progress.bytes_total(self.metadata.len());
        let mut file = (&mut self.file).take(MAX_JSON + 1);
        let mut data = Vec::new();
        const CHUNK: u64 = 64 * 1024;
        loop {
            check_cancelled(progress)?;
            let read = file.by_ref().take(CHUNK).read_to_end(&mut data)? as u64;
            if data.len() as u64 > MAX_JSON {
                return Err(InventoryError::ManifestTooLarge);
            }
            progress.bytes_processed(read);
            if read < CHUNK {
                break;
            }
        }
        check_cancelled(progress)?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub(crate) fn still_current(&self, dir: &Dir, name: &str) -> Result<bool> {
        let current = Self::open(dir, name)?;
        Ok(file_identity(&current.file)? == file_identity(&self.file)?
            && current.metadata.len() == self.metadata.len()
            && current.metadata.modified()? == self.metadata.modified()?)
    }
}

pub(crate) fn write_json(dir: &Dir, name: &str, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    // Never replace a manifest with one that our own reader refuses.
    if data.len() as u64 > MAX_JSON {
        return Err(InventoryError::ManifestTooLarge);
    }
    let tmp = format!(".write-{:032x}.tmp", fastrand::u128(..));
    let result = (|| {
        let mut file = dir.open_with(&tmp, OpenOptions::new().write(true).create_new(true))?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        dir.rename(&tmp, dir, name)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = dir.remove_file(tmp);
    }
    result
}
pub(crate) fn sync_dir(dir: &Dir) -> Result<()> {
    #[cfg(unix)]
    // On Linux, Dir may hold an O_PATH descriptor, which fsync rejects with
    // EBADF. Reopen "." for reading while retaining the directory capability.
    dir.open(".")?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
