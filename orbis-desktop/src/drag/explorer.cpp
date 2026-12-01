// Windows Shell virtual files. The drag and the destination both have copy semantics.
#include <windows.h>
#include <shlobj.h>
#include <shlwapi.h>
#include <wrl.h>
#include <cstdint>
#include <cstring>
#include <cstddef>

using Microsoft::WRL::ComPtr;
using Microsoft::WRL::FtmBase;
using Microsoft::WRL::Make;
using Microsoft::WRL::RuntimeClass;
using Microsoft::WRL::RuntimeClassFlags;
using Microsoft::WRL::ClassicCom;

extern "C" const wchar_t *orbis_descriptor(const void *, int, uint64_t *, bool *);
extern "C" const wchar_t *orbis_stream_path(const void *, int);
extern "C" void orbis_release_offer(void *);

class StreamMedium final : public RuntimeClass<RuntimeClassFlags<ClassicCom>, IUnknown> {
public:
    // Release the file handle before the offer removes its temporary directory.
    ComPtr<IDataObject> owner;
    ComPtr<IStream> stream;
};

class VirtualFiles final : public RuntimeClass<RuntimeClassFlags<ClassicCom>,
        IDataObject, IDataObjectAsyncCapability, FtmBase> {
    void *offer;
    int count;
    CLIPFORMAT descriptor = static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW));
    CLIPFORMAT contents = static_cast<CLIPFORMAT>(RegisterClipboardFormatW(CFSTR_FILECONTENTS));
    LONG async = TRUE;
    LONG operating = FALSE;

    HRESULT descriptors(STGMEDIUM *medium) {
        const size_t header = offsetof(FILEGROUPDESCRIPTORW, fgd);
        if (static_cast<size_t>(count) > (SIZE_MAX - header) / sizeof(FILEDESCRIPTORW))
            return E_OUTOFMEMORY;
        HGLOBAL mem = GlobalAlloc(GHND, header + sizeof(FILEDESCRIPTORW) * count);
        if (!mem) return E_OUTOFMEMORY;
        auto *group = static_cast<FILEGROUPDESCRIPTORW *>(GlobalLock(mem));
        if (!group) { GlobalFree(mem); return E_OUTOFMEMORY; }
        group->cItems = static_cast<UINT>(count);
        for (int i = 0; i < count; ++i) {
            auto &fd = group->fgd[i];
            uint64_t bytes;
            bool directory;
            const wchar_t *name = orbis_descriptor(offer, i, &bytes, &directory);
            wcscpy_s(fd.cFileName, name);  // Rust checked the UTF-16 length before starting.
            fd.dwFlags = FD_ATTRIBUTES | FD_PROGRESSUI | FD_UNICODE;
            fd.dwFileAttributes = directory ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
            if (!directory) {
                fd.dwFlags |= FD_FILESIZE;
                fd.nFileSizeLow = static_cast<DWORD>(bytes);
                fd.nFileSizeHigh = static_cast<DWORD>(bytes >> 32);
            }
        }
        GlobalUnlock(mem);
        medium->tymed = TYMED_HGLOBAL;
        medium->hGlobal = mem;
        return S_OK;
    }

public:
    VirtualFiles(void *offer, int count) : offer(offer), count(count) {}
    ~VirtualFiles() { orbis_release_offer(offer); }

    HRESULT STDMETHODCALLTYPE QueryGetData(FORMATETC *fmt) override {
        if (!fmt) return E_POINTER;
        if (fmt->dwAspect != DVASPECT_CONTENT) return DV_E_DVASPECT;
        if (fmt->cfFormat == descriptor)
            return (fmt->tymed & TYMED_HGLOBAL) ? S_OK : DV_E_TYMED;
        if (fmt->cfFormat != contents) return DV_E_FORMATETC;
        if (fmt->lindex < -1 || fmt->lindex >= count) return DV_E_LINDEX;
        return (fmt->tymed & TYMED_ISTREAM) ? S_OK : DV_E_TYMED;
    }

    HRESULT STDMETHODCALLTYPE GetData(FORMATETC *fmt, STGMEDIUM *medium) override {
        if (!medium) return E_POINTER;
        *medium = {};
        HRESULT hr = QueryGetData(fmt);
        if (FAILED(hr)) return hr;
        if (fmt->cfFormat == descriptor) return descriptors(medium);
        if (fmt->lindex < 0) return DV_E_LINDEX;
        auto lease = Make<StreamMedium>();
        if (!lease) return E_OUTOFMEMORY;
        uint64_t bytes;
        bool directory;
        orbis_descriptor(offer, fmt->lindex, &bytes, &directory);
        if (directory) {
            lease->stream.Attach(SHCreateMemStream(nullptr, 0));
            if (!lease->stream) return E_OUTOFMEMORY;
        } else {
            const wchar_t *path = orbis_stream_path(offer, fmt->lindex);
            if (!path) return STG_E_READFAULT;
            hr = SHCreateStreamOnFileEx(path, STGM_READ | STGM_SHARE_DENY_WRITE,
                                        FILE_ATTRIBUTE_NORMAL, FALSE, nullptr, &lease->stream);
            if (FAILED(hr)) return hr;
        }
        lease->owner = static_cast<IDataObject *>(this);
        medium->tymed = TYMED_ISTREAM;
        medium->pstm = lease->stream.Get();
        medium->pUnkForRelease = lease.Detach();
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE EnumFormatEtc(DWORD direction, IEnumFORMATETC **out) override {
        if (direction != DATADIR_GET) return E_NOTIMPL;
        FORMATETC formats[] = {{descriptor, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL},
                               {contents, nullptr, DVASPECT_CONTENT, -1, TYMED_ISTREAM}};
        return SHCreateStdEnumFmtEtc(2, formats, out);
    }
    HRESULT STDMETHODCALLTYPE GetDataHere(FORMATETC *, STGMEDIUM *) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetCanonicalFormatEtc(FORMATETC *, FORMATETC *out) override {
        if (!out) return E_POINTER;
        out->ptd = nullptr;
        return DATA_S_SAMEFORMATETC;
    }
    HRESULT STDMETHODCALLTYPE SetData(FORMATETC *, STGMEDIUM *, BOOL) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE DAdvise(FORMATETC *, DWORD, IAdviseSink *, DWORD *) override { return OLE_E_ADVISENOTSUPPORTED; }
    HRESULT STDMETHODCALLTYPE DUnadvise(DWORD) override { return OLE_E_ADVISENOTSUPPORTED; }
    HRESULT STDMETHODCALLTYPE EnumDAdvise(IEnumSTATDATA **) override { return OLE_E_ADVISENOTSUPPORTED; }

    HRESULT STDMETHODCALLTYPE SetAsyncMode(BOOL enabled) override { InterlockedExchange(&async, enabled); return S_OK; }
    HRESULT STDMETHODCALLTYPE GetAsyncMode(BOOL *enabled) override {
        if (!enabled) return E_POINTER;
        *enabled = InterlockedCompareExchange(&async, 0, 0); return S_OK;
    }
    HRESULT STDMETHODCALLTYPE StartOperation(IBindCtx *) override {
        if (!InterlockedExchange(&operating, TRUE)) AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE InOperation(BOOL *active) override {
        if (!active) return E_POINTER;
        *active = InterlockedCompareExchange(&operating, 0, 0); return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EndOperation(HRESULT, IBindCtx *, DWORD) override {
        if (InterlockedExchange(&operating, FALSE)) Release();
        return S_OK;
    }
};

class CopySource final : public RuntimeClass<RuntimeClassFlags<ClassicCom>, IDropSource> {
public:
    HRESULT STDMETHODCALLTYPE QueryContinueDrag(BOOL escape, DWORD keys) override {
        if (escape) return DRAGDROP_S_CANCEL;
        return (keys & MK_LBUTTON) ? S_OK : DRAGDROP_S_DROP;
    }
    HRESULT STDMETHODCALLTYPE GiveFeedback(DWORD) override { return DRAGDROP_S_USEDEFAULTCURSORS; }
};

extern "C" IDataObject *orbis_create_explorer_offer(void *offer, int count) {
    auto files = Make<VirtualFiles>(offer, count);
    if (!files) orbis_release_offer(offer);
    return files.Detach();
}

extern "C" HRESULT orbis_explorer_drag(INT_PTR hwnd, void *offer, int count) {
    HRESULT hr = OleInitialize(nullptr);
    if (FAILED(hr)) { orbis_release_offer(offer); return hr; }
    {
        ComPtr<IDataObject> files;
        files.Attach(orbis_create_explorer_offer(offer, count));
        auto source = Make<CopySource>();
        if (!files || !source) hr = E_OUTOFMEMORY;
        else if (GetAsyncKeyState(VK_LBUTTON) < 0) {
            DWORD effect = DROPEFFECT_NONE;
            hr = SHDoDragDrop(reinterpret_cast<HWND>(hwnd), files.Get(), source.Get(), DROPEFFECT_COPY, &effect);
            // The modal loop consumes WM_LBUTTONUP. Deliver the release to winit so the next
            // row click starts with the correct pointer state.
            if (GetAsyncKeyState(VK_LBUTTON) >= 0) {
                POINT p;
                if (GetCursorPos(&p) && ScreenToClient(reinterpret_cast<HWND>(hwnd), &p))
                    PostMessageW(reinterpret_cast<HWND>(hwnd), WM_LBUTTONUP, 0, MAKELPARAM(p.x, p.y));
            }
        }
    }
    OleUninitialize();
    return hr;
}
