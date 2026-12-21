//! Metadata checks supplement content comparisons when a file stays open
//! across a scan. Filesystems can preserve or coarsen timestamps.
use cap_std::fs::{File, Metadata};
use std::io;

pub(crate) struct FileSnapshot {
    pub(crate) metadata: Metadata,
    #[cfg(windows)]
    change_time: Option<i64>,
}

impl FileSnapshot {
    pub(crate) fn capture(file: &File) -> io::Result<Self> {
        Ok(Self {
            metadata: file.metadata()?,
            #[cfg(windows)]
            change_time: change_time(file),
        })
    }

    pub(crate) fn unchanged(&self, current: &Self) -> io::Result<bool> {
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
        Ok(current.metadata.len() == self.metadata.len()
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
