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

pub fn begin(frame: &eframe::Frame, mut item: Item, start: impl FnOnce(Operation)) -> Result<()> {
    let RawWindowHandle::Win32(window) = frame.window_handle()?.as_raw() else {
        return Err("File Explorer dragging requires a Windows window.".into());
    };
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
    let count = i32::try_from(descriptors.len())?;
    let (request, requests) = mpsc::channel();
    let offer = Box::new(Offer {
        request,
        prepared: OnceLock::new(),
        _stage: stage.clone(),
        entries: descriptors,
    });
    start(Operation::DragOut(Transfer {
        item,
        stage,
        requests,
    }));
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
            let stage = Arc::new(tempfile::tempdir().unwrap());
            let (request, requests) = mpsc::channel();
            let (reply, result) = mpsc::channel();
            request.send(reply).unwrap();
            Transfer {
                item,
                stage: stage.clone(),
                requests,
            }
            .run(&SilentProgress)
            .unwrap();
            assert!(result.recv().unwrap());
            assert_eq!(
                fs::read(stage.path().join("sce_sys/param.sfo")).unwrap(),
                b"NEW"
            );
            assert_eq!(stage.path().join("sce_sys/payload.txt").exists(), game);
        }
    }
}
