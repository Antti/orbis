//! Bounded manifest reads and durable replacement through a temporary file.
use super::{InventoryError, Result, check_cancelled, invalid};
use crate::fs_output::file_identity;
use crate::{ExtractProgress, SilentProgress};
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Seek, Write};

const MIN_READ_CHUNK: u64 = 4 * 1024;
const MAX_READ_CHUNK: u64 = 64 * 1024;
pub(crate) const MAX_JSON: u64 = 64 * 1024 * 1024;

pub(crate) fn read_json<T: DeserializeOwned>(dir: &Dir, name: &str) -> Result<T> {
    JsonFile::open(dir, name)?.read(&SilentProgress)
}

pub(crate) struct JsonFile {
    file: File,
    metadata: Metadata,
    contents: JsonContents,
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
            contents: JsonContents::default(),
        })
    }

    pub(crate) fn read<T: DeserializeOwned>(
        &mut self,
        progress: &impl ExtractProgress,
    ) -> Result<T> {
        self.contents
            .read(&mut self.file, self.metadata.len(), progress)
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
        self.contents
            .matches(&mut self.file, self.metadata.len(), progress)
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

/// A failed read observes a byte prefix and its terminal I/O error. Confirmation
/// must reproduce both before recovery can treat the manifest as damaged.
#[derive(Default)]
struct JsonContents {
    bytes: Vec<u8>,
    read_error: Option<(io::ErrorKind, Option<i32>)>,
}

impl JsonContents {
    fn read<T: DeserializeOwned>(
        &mut self,
        reader: impl Read,
        size: u64,
        progress: &impl ExtractProgress,
    ) -> Result<T> {
        if size > MAX_JSON {
            return Err(InventoryError::ManifestTooLarge);
        }
        progress.bytes_total(size);
        read_chunks(reader, size, progress, |chunk| {
            self.bytes.extend_from_slice(chunk);
            progress.bytes_processed(chunk.len() as u64);
            true
        })
        .inspect_err(|error| {
            if let InventoryError::Io { source } = error {
                self.read_error = Some((source.kind(), source.raw_os_error()));
            }
        })?;
        Ok(serde_json::from_slice(&self.bytes)?)
    }

    fn matches(
        &self,
        reader: impl Read,
        size: u64,
        progress: &impl ExtractProgress,
    ) -> Result<bool> {
        let mut remaining = self.bytes.as_slice();
        let result = read_chunks(reader, size, progress, |chunk| {
            if let Some(rest) = remaining.strip_prefix(chunk) {
                remaining = rest;
                true
            } else {
                false
            }
        });
        let same_end = match (result, self.read_error) {
            (Err(InventoryError::Io { source }), Some(expected)) => {
                (source.kind(), source.raw_os_error()) == expected
            }
            (result, expected_error) => result? && expected_error.is_none(),
        };
        Ok(same_end && remaining.is_empty())
    }
}

/// Both passes use the same request size because a device can reject an entire
/// request when only part of its range is unreadable.
fn read_chunks(
    mut reader: impl Read,
    size: u64,
    progress: &impl ExtractProgress,
    mut accept: impl FnMut(&[u8]) -> bool,
) -> Result<bool> {
    let mut buffer = vec![0; size.clamp(MIN_READ_CHUNK, MAX_READ_CHUNK) as usize];
    let mut total = 0;
    loop {
        check_cancelled(progress)?;
        let count = match reader.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        total += count as u64;
        if total > MAX_JSON {
            return Err(InventoryError::ManifestTooLarge);
        }
        if !accept(&buffer[..count]) {
            return Ok(false);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    struct ReadFault(i32);

    impl Read for ReadFault {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(self.0))
        }
    }

    #[test]
    fn a_manifest_that_grows_from_empty_is_read_and_confirmed_in_blocks() {
        struct CountReads<'a> {
            data: &'a [u8],
            calls: usize,
        }
        impl Read for CountReads<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                self.data.read(buffer)
            }
        }

        let mut json = b"true".to_vec();
        json.resize(256 * 1024, b' ');
        let reader = || CountReads {
            data: &json,
            calls: 0,
        };
        let mut first = reader();
        let mut second = reader();
        let mut contents = JsonContents::default();
        assert!(
            contents
                .read::<bool>(&mut first, 0, &SilentProgress)
                .unwrap()
        );
        assert!(contents.matches(&mut second, 0, &SilentProgress).unwrap());
        assert_eq!(first.calls, second.calls);
        assert!(
            first.calls <= json.len() / 4096 + 1,
            "{} reads",
            first.calls
        );
    }

    #[test]
    fn a_failed_read_matches_only_the_same_prefix_and_error() {
        let mut contents = JsonContents::default();
        let prefix = b"partial".as_slice();
        let size = 16;
        let error = contents
            .read::<serde_json::Value>(prefix.chain(ReadFault(5)), size, &SilentProgress)
            .unwrap_err();
        assert!(matches!(error, InventoryError::Io { source } if source.raw_os_error() == Some(5)));

        for (other_prefix, code, same) in [
            (prefix, 5, true),
            (prefix, 6, false),
            (b"changed", 5, false),
            (b"part", 5, false),
            (b"partial!", 5, false),
        ] {
            assert_eq!(
                contents
                    .matches(other_prefix.chain(ReadFault(code)), size, &SilentProgress)
                    .unwrap(),
                same
            );
        }
        assert!(!contents.matches(prefix, size, &SilentProgress).unwrap());
    }
}
