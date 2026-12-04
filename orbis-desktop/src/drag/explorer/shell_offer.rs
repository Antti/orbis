//! Keep the Shell's format storage and async-operation lifetime, and deliver
//! the receiver's EndOperation result to the extraction worker.
use super::{Completion, Session, data_object::DeferredFiles};
use std::sync::Weak;
use windows::{
    Win32::{
        System::Com::{
            FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl, IEnumFORMATETC,
            IEnumSTATDATA, STGMEDIUM,
        },
        UI::Shell::{
            IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateDataObject,
        },
    },
    core::{AgileReference, BOOL, ComObject, HRESULT, Interface, Ref, Result, implement},
};

pub(super) fn offer(
    formats: ComObject<DeferredFiles>,
    session: Weak<Session>,
) -> Result<IDataObject> {
    let shell: IDataObject =
        unsafe { SHCreateDataObject(None, None, &formats.to_interface::<IDataObject>())? };
    Ok(ShellOffer {
        capability: AgileReference::new(&shell.cast::<IDataObjectAsyncCapability>()?)?,
        data: AgileReference::new(&shell)?,
        formats,
        session,
    }
    .into())
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct ShellOffer {
    formats: ComObject<DeferredFiles>,
    data: AgileReference<IDataObject>,
    capability: AgileReference<IDataObjectAsyncCapability>,
    session: Weak<Session>,
}

#[allow(non_snake_case)]
impl IDataObjectAsyncCapability_Impl for ShellOffer_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        unsafe { self.capability.resolve()?.SetAsyncMode(enabled.as_bool()) }
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        unsafe { self.capability.resolve()?.GetAsyncMode() }
    }
    fn StartOperation(&self, ctx: Ref<'_, IBindCtx>) -> Result<()> {
        unsafe {
            self.capability.resolve()?.StartOperation(ctx.as_ref())?;
        }
        if let Some(session) = self.session.upgrade() {
            session.start_async();
        }
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        unsafe { self.capability.resolve()?.InOperation() }
    }
    fn EndOperation(&self, result: HRESULT, ctx: Ref<'_, IBindCtx>, effects: u32) -> Result<()> {
        if let Some(session) = self.session.upgrade() {
            session.finish(Completion::from_shell(result, effects));
        }
        unsafe {
            self.capability
                .resolve()?
                .EndOperation(result, ctx.as_ref(), effects)
        }
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for ShellOffer_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        if self.formats.owns(unsafe { format.as_ref() }) {
            return unsafe { self.formats.as_interface::<IDataObject>().GetData(format) };
        }
        unsafe { self.data.resolve()?.GetData(format) }
    }
    fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
        unsafe { self.data.resolve()?.GetDataHere(format, medium) }
    }
    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        if self.formats.owns(unsafe { format.as_ref() }) {
            return unsafe {
                self.formats
                    .as_interface::<IDataObject>()
                    .QueryGetData(format)
            };
        }
        self.data
            .resolve()
            .map_or_else(|e| e.code(), |data| unsafe { data.QueryGetData(format) })
    }
    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        self.data.resolve().map_or_else(
            |e| e.code(),
            |data| unsafe { data.GetCanonicalFormatEtc(input, output) },
        )
    }
    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> Result<()> {
        unsafe {
            self.data
                .resolve()?
                .SetData(format, medium, release.as_bool())
        }
    }
    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        unsafe { self.data.resolve()?.EnumFormatEtc(direction) }
    }
    fn DAdvise(
        &self,
        format: *const FORMATETC,
        flags: u32,
        sink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        unsafe { self.data.resolve()?.DAdvise(format, flags, sink.as_ref()) }
    }
    fn DUnadvise(&self, connection: u32) -> Result<()> {
        unsafe { self.data.resolve()?.DUnadvise(connection) }
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        unsafe { self.data.resolve()?.EnumDAdvise() }
    }
}
