//! Advertise the two Shell formats immediately. Render the selected subtree when a receiver asks for data.
use super::{Selection, Session, Staging, directories};
use std::sync::{Arc, OnceLock};
use virtual_file_transfer::{FactorySource, TransferRequest, VirtualFile};
use windows::{
    Win32::{
        Foundation::{
            DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_ABORT, E_FAIL, E_NOTIMPL,
            OLE_E_ADVISENOTSUPPORTED, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, TYMED_HGLOBAL,
                TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
        },
        UI::Shell::{CFSTR_FILECONTENTS, SHCreateStdEnumFmtEtc},
    },
    core::{AgileReference, BOOL, ComObject, Error, HRESULT, Ref, Result, implement},
};

pub(super) fn offer(
    selection: Selection,
    stage: Arc<Staging>,
) -> crate::operations::Result<ComObject<DeferredFiles>> {
    let descriptors = directories::descriptor_format()?.cfFormat;
    let contents = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16;
    if contents == 0 {
        return Err(Error::from_thread().into());
    }
    Ok(ComObject::new(DeferredFiles {
        selection,
        stage,
        count: OnceLock::new(),
        descriptors,
        contents,
        rendered: OnceLock::new(),
    }))
}

struct Rendered {
    entries: Vec<super::Entry>,
    streams: AgileReference<IDataObject>,
}

#[implement(IDataObject)]
pub(super) struct DeferredFiles {
    selection: Selection,
    stage: Arc<Staging>,
    descriptors: u16,
    contents: u16,
    rendered: OnceLock<Result<Rendered>>,
    count: OnceLock<usize>,
}

impl DeferredFiles {
    pub(super) fn owns(&self, format: Option<&FORMATETC>) -> bool {
        format.is_some_and(|f| f.cfFormat == self.contents || f.cfFormat == self.descriptors)
    }

    fn render(&self) -> crate::operations::Result<Rendered> {
        let entries = self.selection.entries();
        let mut files = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let stage = self.stage.clone();
            let data = entry.clone();
            // The crate disallows a file that also names a parent. Use private stream
            // slots and advertise the validated package names in the Shell descriptors.
            let file = VirtualFile::new(
                &index.to_string(),
                Box::new(FactorySource::new(move || stage.open(&data))),
            )?;
            files.push(match entry.bytes {
                Some(size) => file.with_size(size),
                None => file,
            });
        }
        let request = TransferRequest::new(files);
        self.stage
            .session
            .upgrade()
            .ok_or_else(|| Error::from(E_ABORT))?
            .attach(request.cancellation_token())?;
        let streams = virtual_file_transfer::windows::create_data_object(request)?;
        Ok(Rendered {
            entries,
            streams: AgileReference::new(&streams)?,
        })
    }

    fn rendered(&self) -> Result<&Rendered> {
        self.rendered
            .get_or_init(|| self.render().map_err(|e| Error::new(E_FAIL, e.to_string())))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn check(&self, format: &FORMATETC) -> Result<Arc<Session>> {
        if format.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT.into());
        }
        let medium = if format.cfFormat == self.descriptors {
            if format.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            TYMED_HGLOBAL
        } else if format.cfFormat == self.contents {
            TYMED_ISTREAM
        } else {
            return Err(DV_E_FORMATETC.into());
        };
        if format.tymed & medium.0 as u32 == 0 {
            return Err(DV_E_TYMED.into());
        }
        if format.cfFormat == self.contents
            && (format.lindex < -1
                || (format.lindex > 0
                    && format.lindex as usize
                        >= *self.count.get_or_init(|| self.selection.count())))
        {
            return Err(DV_E_LINDEX.into());
        }
        let session = self
            .stage
            .session
            .upgrade()
            .ok_or_else(|| Error::from(E_ABORT))?;
        session.check_active()?;
        Ok(session)
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for DeferredFiles_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let format = unsafe { format.as_ref() }.ok_or(DV_E_FORMATETC)?;
        let session = self.check(format)?;
        if format.cfFormat == self.descriptors {
            self.stage.validate_source(&session)?;
        }
        let result = (|| {
            let rendered = self.rendered()?;
            let streams = rendered.streams.resolve()?;
            let medium = unsafe { streams.GetData(format)? };
            if format.cfFormat == self.descriptors {
                return directories::name_descriptors(medium, &rendered.entries)
                    .map_err(|e| Error::new(E_FAIL, e.to_string()));
            }
            Ok(medium)
        })()
        .map(directories::Medium);
        // Rendering and opening the first stream can both overlap cancellation.
        session.check_active()?;
        Ok(std::mem::take(&mut result?.0))
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let Some(format) = (unsafe { format.as_ref() }) else {
            return DV_E_FORMATETC;
        };
        self.check(format).map_or_else(|e| e.code(), |_| S_OK)
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let formats = [
            FORMATETC {
                cfFormat: self.descriptors,
                lindex: -1,
                dwAspect: DVASPECT_CONTENT.0,
                tymed: TYMED_HGLOBAL.0 as u32,
                ..Default::default()
            },
            FORMATETC {
                cfFormat: self.contents,
                lindex: 0,
                dwAspect: DVASPECT_CONTENT.0,
                tymed: TYMED_ISTREAM.0 as u32,
                ..Default::default()
            },
        ];
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
