//! Explorer reads virtual file descriptors first, then asks for a stream by index.
use super::Item;
use crate::operations::{Operation, Outcome, PackageContents, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    ffi::c_void,
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};

#[derive(Debug)]
pub(super) struct Entry {
    name: String,
    bytes: Option<u64>,
}

pub(super) fn entries(
    contents: &PackageContents,
    index: usize,
    scope: ExtractionScope,
) -> Vec<Entry> {
    let row = &contents.items[index];
    let start = row.path.rfind('/').map_or(0, |i| i + 1);
    let entry = |row: &crate::operations::ContentPath| Entry {
        name: row.path[start..].replace('/', "\\"),
        bytes: row.bytes,
    };
    let mut entries = vec![entry(row)];
    if row.bytes.is_none() {
        let prefix = format!("{}/", row.path);
        let first = contents.items.partition_point(|r| r.path < prefix);
        entries.extend(
            contents.items[first..]
                .iter()
                .take_while(|r| r.path.starts_with(&prefix))
                .filter(|r| {
                    scope == ExtractionScope::All
                        || r.scope == ExtractionScope::All
                        || r.scope == scope
                })
                .map(entry),
        );
    }
    entries
}

type Request = Sender<bool>;

#[derive(Debug)]
pub struct Transfer {
    item: Item,
    stage: Arc<tempfile::TempDir>,
    requests: Receiver<Request>,
}

impl Transfer {
    pub fn run(self, progress: &impl ExtractProgress) -> Result<Outcome> {
        loop {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            match self.requests.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => {
                    let result = self.item.extract(self.stage.path(), progress);
                    let _ = reply.send(result.is_ok());
                    result?;
                    return Ok(Outcome::DragDismissed);
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(Outcome::DragDismissed),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

// The COM data object retains this offer. Each returned stream also keeps the
// data object alive until Explorer releases its storage medium.
struct Offer {
    request: Sender<Request>,
    prepared: OnceLock<bool>,
    _stage: Arc<tempfile::TempDir>,
    entries: Vec<Descriptor>,
}

struct Descriptor {
    name: Vec<u16>,
    staged_path: Vec<u16>,
    bytes: Option<u64>,
}

fn prepare_offer(mut item: Item) -> Result<(Box<Offer>, Transfer)> {
    let stage = Arc::new(tempfile::Builder::new().prefix("orbis-drag-").tempdir()?);
    let parent = std::path::Path::new(&item.path)
        .parent()
        .unwrap_or(std::path::Path::new(""));
    let root = stage.path().join(parent);
    let mut descriptors = Vec::with_capacity(item.entries.len());
    for e in std::mem::take(&mut item.entries) {
        let name: Vec<_> = e.name.encode_utf16().chain([0]).collect();
        if name.len() > 260 {
            return Err(format!(
                "This path exceeds File Explorer’s 259-character virtual file limit: {}",
                e.name
            )
            .into());
        }
        descriptors.push(Descriptor {
            name,
            bytes: e.bytes,
            staged_path: root
                .join(PathBuf::from(e.name))
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect(),
        });
    }
    let (request, requests) = mpsc::channel();
    let offer = Box::new(Offer {
        request,
        prepared: OnceLock::new(),
        _stage: stage.clone(),
        entries: descriptors,
    });
    Ok((
        offer,
        Transfer {
            item,
            stage,
            requests,
        },
    ))
}

pub fn begin(frame: &eframe::Frame, item: Item, start: impl FnOnce(Operation)) -> Result<()> {
    let RawWindowHandle::Win32(window) = frame.window_handle()?.as_raw() else {
        return Err("File Explorer dragging requires a Windows window.".into());
    };
    let (offer, transfer) = prepare_offer(item)?;
    let count = i32::try_from(offer.entries.len())?;
    start(Operation::DragOut(transfer));
    // The OLE modal loop runs on the window thread. Its data object takes ownership
    // of the offer even on failure and can serve asynchronous drops after this call.
    let hr = unsafe { orbis_explorer_drag(window.hwnd.get(), Box::into_raw(offer).cast(), count) };
    if hr < 0 {
        return Err(format!("File Explorer drag failed (HRESULT {:#010x}).", hr as u32).into());
    }
    Ok(())
}

unsafe extern "C" {
    fn orbis_explorer_drag(window: isize, offer: *mut c_void, count: i32) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_descriptor(
    offer: &Offer,
    index: i32,
    size: &mut u64,
    directory: &mut bool,
) -> *const u16 {
    let entry = &offer.entries[index as usize];
    *directory = entry.bytes.is_none();
    *size = entry.bytes.unwrap_or(0);
    entry.name.as_ptr()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_stream_path(offer: &Offer, index: i32) -> *const u16 {
    let prepared = offer.prepared.get_or_init(|| {
        let (reply, result) = mpsc::channel();
        offer.request.send(reply).is_ok() && result.recv() == Ok(true)
    });
    if *prepared {
        offer.entries[index as usize].staged_path.as_ptr()
    } else {
        std::ptr::null()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbis_release_offer(offer: *mut Offer) {
    drop(unsafe { Box::from_raw(offer) });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common, operations};
    use orbis_cli::SilentProgress;
    use std::fs;

    // Exercise the public Shell formats, including the lifetime of data returned
    // to a receiver that drops its IDataObject and retains the storage medium.
    fn receive_folder(item: Item, contains_game_file: bool) {
        use windows::{
            Win32::{
                System::{
                    Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL, TYMED_ISTREAM},
                    DataExchange::RegisterClipboardFormatW,
                    Memory::{GlobalLock, GlobalUnlock},
                    Ole::{OleInitialize, OleUninitialize, ReleaseStgMedium},
                },
                UI::Shell::{CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FILEGROUPDESCRIPTORW},
            },
            core::Interface,
        };
        unsafe extern "C" {
            fn orbis_create_explorer_offer(offer: *mut c_void, count: i32) -> *mut c_void;
        }
        let (offer, transfer) = prepare_offer(item).unwrap();
        let count = offer.entries.len() as i32;
        let index = offer
            .entries
            .iter()
            .position(|d| {
                d.name
                    == "sce_sys\\param.sfo"
                        .encode_utf16()
                        .chain([0])
                        .collect::<Vec<_>>()
            })
            .unwrap() as i32;
        let path = transfer.stage.path().to_owned();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || transfer.run(&SilentProgress).unwrap());
            unsafe {
                OleInitialize(None).unwrap();
                let object = orbis_create_explorer_offer(Box::into_raw(offer).cast(), count);
                assert!(!object.is_null());
                let object = IDataObject::from_raw(object);
                let descriptor = FORMATETC {
                    cfFormat: RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                    ..Default::default()
                };
                let mut group = object.GetData(&descriptor).unwrap();
                let memory = group.u.hGlobal;
                let header = GlobalLock(memory).cast::<FILEGROUPDESCRIPTORW>();
                assert!(!header.is_null());
                let items = (*header).cItems;
                assert_eq!(items, count as u32);
                let folder = (*header).fgd[0];
                assert_eq!(folder.dwFileAttributes & 0x10, 0x10);
                let name = folder.cFileName;
                assert_eq!(String::from_utf16(&name[..7]).unwrap(), "sce_sys");
                let _ = GlobalUnlock(memory);
                ReleaseStgMedium(&mut group);
                assert_eq!(fs::read_dir(&path).unwrap().count(), 0);

                let contents = FORMATETC {
                    cfFormat: RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
                    lindex: index,
                    tymed: TYMED_ISTREAM.0 as u32,
                    ..descriptor
                };
                let mut medium = object.GetData(&contents).unwrap();
                drop(object);
                worker.join().unwrap();
                let game_file = path.join("sce_sys/payload.txt");
                assert_eq!(game_file.exists(), contains_game_file);
                if contains_game_file {
                    assert_eq!(fs::read(game_file).unwrap(), b"game");
                }
                let mut bytes = [0_u8; 3];
                let mut read = 0;
                medium
                    .u
                    .pstm
                    .as_ref()
                    .unwrap()
                    .Read(bytes.as_mut_ptr().cast(), 3, Some(&mut read))
                    .ok()
                    .unwrap();
                assert_eq!(read, 3);
                assert_eq!(&bytes, b"NEW");
                ReleaseStgMedium(&mut medium);
                assert!(!path.exists());
                OleUninitialize();
            }
        });
    }

    #[test]
    fn folder_descriptors_and_streams_use_the_same_source_and_names() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("test.pkg");
        fs::write(&pkg, common::pkg_with_sce_sys_file("payload.txt", b"game")).unwrap();
        let Outcome::Inspected(info) =
            operations::run(Operation::OpenPackage(pkg), &SilentProgress).unwrap()
        else {
            panic!()
        };
        let Outcome::Contents(contents) =
            operations::run(Operation::Browse(info.source(None)), &SilentProgress).unwrap()
        else {
            panic!()
        };
        let index = contents
            .items
            .iter()
            .position(|r| r.path == "sce_sys")
            .unwrap();
        for (scope, game) in [
            (ExtractionScope::Metadata, false),
            (ExtractionScope::All, true),
        ] {
            let item = Item::from_row(&contents, index, scope);
            assert_eq!(item.entries[0].name, "sce_sys");
            assert!(item.entries[0].bytes.is_none());
            assert!(item.entries.iter().any(|r| r.name == "sce_sys\\param.sfo"));
            assert_eq!(
                item.entries
                    .iter()
                    .any(|r| r.name == "sce_sys\\payload.txt"),
                game
            );
            receive_folder(item, game);
        }
    }
}
