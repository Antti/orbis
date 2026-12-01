//! Add Explorer's directory attributes to the virtual file transfer. The Shell
//! owns the descriptor table and delegates indexed FileContents to the crate.
use super::Entry;
use crate::operations::Result;
use windows::{
    Win32::{
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::ReleaseStgMedium,
        },
        UI::Shell::{
            CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_PROGRESSUI, FILEDESCRIPTORW,
            SHCreateDataObject,
        },
    },
    core::Error,
};

pub(super) fn descriptor_format() -> Result<FORMATETC> {
    let format = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) };
    if format == 0 {
        return Err(Error::from_thread().into());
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
    pub(super) fn with_descriptors<T>(
        &mut self,
        f: impl FnOnce(&mut [FILEDESCRIPTORW]) -> Result<T>,
    ) -> Result<T> {
        if self.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err("Expected a file descriptor table".into());
        }
        let memory = unsafe { self.0.u.hGlobal };
        let size = unsafe { GlobalSize(memory) };
        if size < size_of::<u32>() {
            return Err("Missing file descriptor count".into());
        }
        let header = unsafe { GlobalLock(memory) }.cast::<u32>();
        if header.is_null() {
            return Err(Error::from_thread().into());
        }
        let count = unsafe { header.read() } as usize;
        let result = if count <= (size - size_of::<u32>()) / size_of::<FILEDESCRIPTORW>() {
            // FILEGROUPDESCRIPTORW has a UINT count followed by packed records.
            let rows = unsafe { std::slice::from_raw_parts_mut(header.add(1).cast(), count) };
            f(rows)
        } else {
            Err("Truncated file descriptor table".into())
        };
        unsafe {
            let _ = GlobalUnlock(memory);
        }
        result
    }
}

pub(super) fn with_names_and_attributes(
    streams: &IDataObject,
    entries: &[Entry],
) -> Result<IDataObject> {
    let format = descriptor_format()?;
    let mut group = Medium(unsafe { streams.GetData(&format)? });
    group.with_descriptors(|rows| {
        if rows.len() != entries.len() {
            return Err("Mismatched stream and descriptor counts".into());
        }
        for (row, entry) in rows.iter_mut().zip(entries) {
            let mut name = [0u16; 260];
            for (i, unit) in entry.name.encode_utf16().enumerate() {
                if i >= name.len() - 1 {
                    return Err(format!(
                        "File Explorer's 259-character virtual path limit was exceeded: {}",
                        entry.name
                    )
                    .into());
                }
                name[i] = unit;
            }
            row.cFileName = name;
            row.dwFlags |= (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0) as u32;
            row.dwFileAttributes = if entry.bytes.is_none() {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                FILE_ATTRIBUTE_NORMAL.0
            };
        }
        Ok(())
    })?;
    let offer: IDataObject = unsafe { SHCreateDataObject(None, None, streams)? };
    unsafe {
        offer.SetData(&format, &group.0, true)?;
    }
    std::mem::forget(group); // SetData took ownership of the HGLOBAL.
    Ok(offer)
}
