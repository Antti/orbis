//! Write FILEGROUPDESCRIPTORW directly into the storage transferred to the Shell.
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_OUTOFMEMORY, HGLOBAL},
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{
                GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
            },
            Ole::ReleaseStgMedium,
        },
        UI::Shell::{
            CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE,
            FILEDESCRIPTORW,
        },
    },
    core::{Error, Result},
};

pub(super) fn descriptor_format() -> Result<FORMATETC> {
    let format = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) };
    if format == 0 {
        return Err(Error::from_thread());
    }
    Ok(FORMATETC {
        cfFormat: format as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    })
}

pub(super) struct Medium(pub(super) STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}

impl Medium {
    pub(super) fn into_inner(mut self) -> STGMEDIUM {
        std::mem::take(&mut self.0)
    }

    fn with_table<T>(
        &mut self,
        f: impl FnOnce(&mut u32, &mut [FILEDESCRIPTORW]) -> Result<T>,
    ) -> Result<T> {
        if self.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err(Error::new(E_FAIL, "Expected a descriptor table"));
        }
        let memory = unsafe { self.0.u.hGlobal };
        let size = unsafe { GlobalSize(memory) };
        if size < size_of::<u32>() {
            return Err(Error::new(E_FAIL, "Missing descriptor count"));
        }
        let header = unsafe { GlobalLock(memory) }.cast::<u32>();
        if header.is_null() {
            return Err(Error::from_thread());
        }
        struct Unlock(HGLOBAL);
        impl Drop for Unlock {
            fn drop(&mut self) {
                unsafe {
                    let _ = GlobalUnlock(self.0);
                }
            }
        }
        let _unlock = Unlock(memory);
        let capacity = (size - size_of::<u32>()) / size_of::<FILEDESCRIPTORW>();
        // A UINT count followed by packed records in exclusively owned, initialized storage.
        unsafe {
            f(
                &mut *header,
                std::slice::from_raw_parts_mut(header.add(1).cast(), capacity),
            )
        }
    }

    #[cfg(test)]
    pub(super) fn with_descriptors<T>(
        &mut self,
        f: impl FnOnce(&mut [FILEDESCRIPTORW]) -> Result<T>,
    ) -> Result<T> {
        self.with_table(|count, rows| {
            f(rows
                .get_mut(..*count as usize)
                .ok_or_else(|| Error::new(E_FAIL, "Truncated descriptor table"))?)
        })
    }
}

pub(super) fn descriptors<'a>(
    count: usize,
    mut entries: impl Iterator<Item = (&'a str, Option<u64>)>,
) -> Result<Medium> {
    let count = u32::try_from(count).map_err(|_| Error::from(E_OUTOFMEMORY))?;
    let size = (count as usize)
        .checked_mul(size_of::<FILEDESCRIPTORW>())
        .and_then(|bytes| bytes.checked_add(size_of::<u32>()))
        .ok_or_else(|| Error::from(E_OUTOFMEMORY))?;
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)? };
    let mut medium = Medium(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: memory },
        ..Default::default()
    });
    medium.with_table(|header, rows| {
        *header = count;
        for row in &mut rows[..count as usize] {
            let (path, size) = entries
                .next()
                .ok_or_else(|| Error::new(E_FAIL, "Missing descriptor entry"))?;
            let mut name = [0u16; 260];
            for (i, unit) in path.encode_utf16().enumerate() {
                let slot = name[..259].get_mut(i).ok_or_else(|| {
                    Error::new(
                        E_FAIL,
                        format!("File Explorer path exceeds 259 UTF-16 units: {path}"),
                    )
                })?;
                *slot = if unit == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    unit
                };
            }
            row.cFileName = name;
            row.dwFlags = (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32;
            if let Some(bytes) = size {
                row.dwFlags |= FD_FILESIZE.0 as u32;
                row.dwFileAttributes = FILE_ATTRIBUTE_NORMAL.0;
                row.nFileSizeHigh = (bytes >> 32) as u32;
                row.nFileSizeLow = bytes as u32;
            } else {
                row.dwFileAttributes = FILE_ATTRIBUTE_DIRECTORY.0;
            }
        }
        if entries.next().is_some() {
            return Err(Error::new(E_FAIL, "Extra descriptor entry"));
        }
        Ok(())
    })?;
    Ok(medium)
}
