//! Bounded manifest reads and durable replacement through a temporary file.
use super::{InventoryError, Result, check_cancelled, invalid};
use crate::fs_output::file_identity;
use crate::{ExtractProgress, SilentProgress};
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{Read, Seek, Write};

const READ_CHUNK: usize = 64 * 1024;
pub(crate) const MAX_JSON: u64 = 64 * 1024 * 1024;

pub(crate) fn read_json<T: DeserializeOwned>(dir: &Dir, name: &str) -> Result<T> {
    JsonFile::open(dir, name)?.read(&SilentProgress)
}

pub(crate) struct JsonFile {
    file: File,
    metadata: Metadata,
    data: Vec<u8>,
    #[cfg(windows)]
    change_time: Option<i64>,
}

impl JsonFile {
    pub(crate) fn open(dir: &Dir, name: &str) -> Result<Self> {
        if !dir.symlink_metadata(name)?.is_file() {
            return Err(invalid("expected a regular file, not a symlink"));
        }
        let file = dir.open(name)?;
        let metadata = file.metadata()?;
        Ok(Self {
            #[cfg(windows)]
            change_time: change_time(&file),
            file,
            metadata,
            data: Vec::new(),
        })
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
        loop {
            check_cancelled(progress)?;
            let read = file
                .by_ref()
                .take(READ_CHUNK as u64)
                .read_to_end(&mut self.data)? as u64;
            if self.data.len() as u64 > MAX_JSON {
                return Err(InventoryError::ManifestTooLarge);
            }
            progress.bytes_processed(read);
            if read < READ_CHUNK as u64 {
                break;
            }
        }
        check_cancelled(progress)?;
        Ok(serde_json::from_slice(&self.data)?)
    }

    // A sync can preserve mtime, and portable filesystems can have coarse or
    // missing change times. Compare the bytes we actually parsed (even on a
    // parse error) using one scratch chunk, without parsing the JSON twice.
    pub(crate) fn contents_match(&mut self, progress: &impl ExtractProgress) -> Result<bool> {
        if self.metadata.len() > MAX_JSON {
            // Rejected on size before reading. still_current checks that size.
            return Ok(true);
        }
        self.file.rewind()?;
        let mut buffer = vec![0; self.data.len().clamp(1, READ_CHUNK)];
        for expected in self.data.chunks(buffer.len()) {
            check_cancelled(progress)?;
            let chunk = &mut buffer[..expected.len()];
            match self.file.read_exact(chunk) {
                Ok(()) if chunk == expected => {}
                Ok(()) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(self.file.read(&mut buffer[..1])? == 0)
    }

    pub(crate) fn still_current(&self, dir: &Dir, name: &str) -> Result<bool> {
        let current = Self::open(dir, name)?;
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            if (current.metadata.ctime(), current.metadata.ctime_nsec())
                != (self.metadata.ctime(), self.metadata.ctime_nsec())
            {
                return Ok(false);
            }
        }
        #[cfg(windows)]
        if current.change_time != self.change_time {
            return Ok(false);
        }
        Ok(file_identity(&current.file)? == file_identity(&self.file)?
            && current.metadata.len() == self.metadata.len()
            && current.metadata.modified()? == self.metadata.modified()?)
    }
}

#[cfg(windows)]
fn change_time(file: &File) -> Option<i64> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let mut info = MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // The handle is live, and a successful call initializes the entire buffer.
    unsafe {
        let ok = GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        );
        (ok != 0).then(|| info.assume_init().ChangeTime)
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
