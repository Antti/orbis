use super::*;
use crate::operations::{self, ContentPath, PackageContents};
use orbis_cli::{ExtractionScope, SilentProgress};
use std::fs;
use windows::{
    Win32::{
        Foundation::POINTL,
        Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY,
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, TYMED_ISTREAM},
            DataExchange::RegisterClipboardFormatW,
            Ole::IDropTarget,
            SystemServices::{MK_CONTROL, MK_LBUTTON},
        },
        UI::Shell::{
            BHID_SFUIObject, CFSTR_FILECONTENTS, FD_ATTRIBUTES, IShellItem,
            SHCreateItemFromParsingName,
        },
    },
    core::{AgileReference, HSTRING},
};

// uroot/sce_sys contains the game file and an explicitly empty directory.
// Package metadata contributes param.sfo to the same folder in the combined view.
fn listing(root: &Path) -> Arc<PackageContents> {
    let path = root.join("test.pkg");
    fs::write(&path, crate::drag::fixtures::pkg_with_empty_folder()).unwrap();
    let Outcome::Inspected(info) =
        operations::run(Operation::OpenPackage(path), &SilentProgress).unwrap()
    else {
        panic!("expected package")
    };
    let Outcome::Contents(contents) =
        operations::run(Operation::Browse(info.source(None)), &SilentProgress).unwrap()
    else {
        panic!("expected contents")
    };
    Arc::new(contents)
}

fn select(contents: &Arc<PackageContents>, path: &str, scope: ExtractionScope) -> Item {
    Item::from_row(
        contents,
        contents.items.iter().position(|e| e.path == path).unwrap(),
        scope,
    )
}

fn file_contents(index: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed: TYMED_ISTREAM.0 as u32,
        ..Default::default()
    }
}

fn descriptors(object: &IDataObject) -> Vec<(String, bool)> {
    let format = directories::descriptor_format().unwrap();
    let mut group = directories::Medium(unsafe { object.GetData(&format).unwrap() });
    group
        .with_descriptors(|rows| {
            Ok(rows
                .iter()
                .map(|row| {
                    let name = row.cFileName;
                    let end = name.iter().position(|&ch| ch == 0).unwrap();
                    assert_ne!(row.dwFlags & FD_ATTRIBUTES.0 as u32, 0);
                    (
                        String::from_utf16(&name[..end]).unwrap(),
                        row.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
                    )
                })
                .collect())
        })
        .unwrap()
}

#[test]
fn advertised_names_match_file_streams_and_the_selected_layer() {
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let listing = listing(temp.path());
    for scope in [ExtractionScope::Metadata, ExtractionScope::All] {
        let (object, transfer) = prepare_offer(select(&listing, "sce_sys", scope)).unwrap();
        let stage = transfer.stage.path().to_owned();
        let names = descriptors(&object);
        assert_eq!(names[0], ("sce_sys".into(), true));
        let has_game = scope == ExtractionScope::All;
        assert_eq!(
            names.contains(&(r"sce_sys\payload.txt".into(), false)),
            has_game
        );
        assert_eq!(names.contains(&(r"sce_sys\empty".into(), true)), has_game);
        assert!(fs::read_dir(&stage).unwrap().next().is_none());

        std::thread::scope(|threads| {
            let object = object;
            let worker = threads.spawn(move || transfer.run(&SilentProgress));
            let fmt = FORMATETC {
                cfFormat: unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16,
                dwAspect: DVASPECT_CONTENT.0,
                lindex: names
                    .iter()
                    .position(|entry| entry.0 == r"sce_sys\param.sfo")
                    .unwrap() as i32,
                tymed: TYMED_ISTREAM.0 as u32,
                ..Default::default()
            };
            let contents = directories::Medium(unsafe { object.GetData(&fmt).unwrap() });
            drop(object);
            assert_eq!(stage.join("sce_sys/payload.txt").is_file(), has_game);
            assert!(!worker.is_finished());
            let mut bytes = [0; 3];
            let mut read = 0;
            unsafe {
                contents
                    .0
                    .u
                    .pstm
                    .as_ref()
                    .unwrap()
                    .Read(bytes.as_mut_ptr().cast(), 3, Some(&mut read))
                    .ok()
                    .unwrap();
            }
            assert_eq!(read, 3);
            assert_eq!(&bytes, b"NEW");
            drop(contents);
            worker.join().unwrap().unwrap();
        });
        assert!(!stage.exists());
    }
}

// Use the filesystem folder's real Shell drop target, the receiver behind
// Explorer. This exercises the copy engine's interpretation of the descriptors.
#[test]
fn shell_copies_selected_files_and_folders_including_empty_directories() {
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let listing = listing(temp.path());
    for (path, asynchronous) in [
        ("sce_sys", false),
        ("sce_sys", true),
        ("sce_sys/empty", true),
        ("sce_sys/payload.txt", true),
    ] {
        let dest = tempfile::tempdir().unwrap();
        let (object, transfer) =
            prepare_offer(select(&listing, path, ExtractionScope::Filesystem)).unwrap();
        let folder: IShellItem = unsafe {
            SHCreateItemFromParsingName(&HSTRING::from(dest.path().as_os_str()), None).unwrap()
        };
        let target: IDropTarget = unsafe { folder.BindToHandler(None, &BHID_SFUIObject).unwrap() };
        let worker = std::thread::spawn(move || transfer.run(&SilentProgress));
        let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            capability.SetAsyncMode(asynchronous).unwrap();
            target
                .DragEnter(
                    &object,
                    MK_LBUTTON | MK_CONTROL,
                    POINTL::default(),
                    &mut effect,
                )
                .unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            target
                .Drop(&object, MK_CONTROL, POINTL::default(), &mut effect)
                .unwrap();
        }
        if !unsafe { capability.InOperation().unwrap() }.as_bool() {
            unsafe { capability.SetAsyncMode(false).unwrap() };
        }
        drop(capability);
        drop(object);
        drop(target);
        // Keep the source STA dispatching while Explorer's background copy releases the offer.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !worker.is_finished() {
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
            };
            let mut message = MSG::default();
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Shell copy did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.join().unwrap().unwrap();
        match path {
            "sce_sys" => {
                assert_eq!(
                    fs::read(dest.path().join("sce_sys/payload.txt")).unwrap(),
                    b"game"
                );
                assert_eq!(
                    fs::read_dir(dest.path().join("sce_sys/empty"))
                        .unwrap()
                        .count(),
                    0
                );
                assert_eq!(
                    fs::read_dir(dest.path().join("sce_sys")).unwrap().count(),
                    2
                );
            }
            "sce_sys/empty" => {
                assert_eq!(fs::read_dir(dest.path().join("empty")).unwrap().count(), 0)
            }
            _ => assert_eq!(fs::read(dest.path().join("payload.txt")).unwrap(), b"game"),
        }
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 1);
    }
}

#[test]
fn invalid_windows_names_fail_before_offering_the_selected_layer() {
    let temp = tempfile::tempdir().unwrap();
    let mut listing = listing(temp.path());
    let contents = Arc::get_mut(&mut listing).unwrap();
    let long = format!("deep/{}/{}", "a".repeat(150), "b".repeat(110));
    contents.items.push(ContentPath {
        path: "deep".into(),
        bytes: None,
        scope: ExtractionScope::Filesystem,
    });
    for path in [
        "sce_sys/level?.bin",
        "sce_sys/bad?/regular.bin",
        "sce_sys/NUL.txt",
        "sce_sys/trailing.",
        &long,
    ] {
        contents.items.push(ContentPath {
            path: path.to_owned(),
            bytes: Some(3),
            scope: ExtractionScope::Filesystem,
        });
    }
    contents.items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    contents.explorer_index = ExplorerIndex::index(&contents.items, &SilentProgress).unwrap();
    for path in [
        "sce_sys/level?.bin",
        "sce_sys/bad?/regular.bin",
        "sce_sys/NUL.txt",
        "sce_sys/trailing.",
    ] {
        let err = prepare_offer(select(&listing, path, ExtractionScope::Filesystem)).unwrap_err();
        assert!(err.to_string().contains(path));
    }
    let root = select(&listing, "sce_sys", ExtractionScope::All);
    assert!(
        prepare_offer(root)
            .unwrap_err()
            .to_string()
            .contains("sce_sys/")
    );
    select(&listing, "sce_sys", ExtractionScope::Metadata)
        .selection
        .validate()
        .unwrap();
    assert!(
        prepare_offer(select(&listing, "deep", ExtractionScope::Filesystem))
            .unwrap_err()
            .to_string()
            .contains(&long)
    );
    // The full package path exceeds the descriptor limit, but its leaf is a valid drag.
    select(&listing, &long, ExtractionScope::Filesystem)
        .selection
        .validate()
        .unwrap();
}

#[test]
fn large_folder_enters_the_drag_without_rendering_descriptors() {
    use windows::Win32::System::Com::DATADIR_GET;
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let mut listing = listing(temp.path());
    let contents = Arc::get_mut(&mut listing).unwrap();
    contents.items.extend((0..100_000).map(|i| ContentPath {
        path: format!("sce_sys/texture-{i:06}"),
        bytes: Some(4),
        scope: ExtractionScope::Filesystem,
    }));
    contents.items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    contents.explorer_index = ExplorerIndex::index(&contents.items, &SilentProgress).unwrap();
    let (object, transfer) =
        prepare_offer(select(&listing, "sce_sys", ExtractionScope::Filesystem)).unwrap();
    let formats = unsafe { object.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap() };
    unsafe {
        object
            .QueryGetData(&directories::descriptor_format().unwrap())
            .ok()
            .unwrap()
    };
    use windows::Win32::{
        Foundation::{DV_E_LINDEX, DV_E_TYMED, S_OK},
        System::Com::TYMED_HGLOBAL,
    };
    for (index, expected) in [(1, S_OK), (100_002, S_OK), (100_003, DV_E_LINDEX)] {
        assert_eq!(
            unsafe { object.QueryGetData(&file_contents(index)) },
            expected
        );
    }
    let mut invalid_medium = file_contents(1);
    invalid_medium.tymed = TYMED_HGLOBAL.0 as u32;
    assert_eq!(unsafe { object.QueryGetData(&invalid_medium) }, DV_E_TYMED);
    drop(formats);
    assert!(
        !transfer.session.has_stream_table(),
        "the stream table was built during the gesture"
    );
    let stage = transfer.stage.path().to_owned();
    let names = descriptors(&object);
    assert_eq!(names.len(), 100_003); // Root, payload, empty folder, and generated files.
    assert_eq!(names.last().unwrap().0, r"sce_sys\texture-099999");
    assert!(fs::read_dir(&stage).unwrap().next().is_none());
    drop(object);
    assert!(matches!(
        transfer.run(&SilentProgress).unwrap(),
        Outcome::DragDismissed
    ));
    assert!(!stage.exists());
}

#[test]
fn cancelling_an_async_stream_cleans_up_and_allows_a_second_drop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{E_ABORT, S_OK};

    #[derive(Default)]
    struct Progress(AtomicBool);
    impl ExtractProgress for Progress {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let listing = listing(temp.path());
    enum Finish {
        AppCancel,
        ExplorerCancel,
        Complete,
    }
    for finish in [Finish::AppCancel, Finish::ExplorerCancel, Finish::Complete] {
        let (object, transfer) = prepare_offer(select(
            &listing,
            "sce_sys/payload.txt",
            ExtractionScope::Filesystem,
        ))
        .unwrap();
        let stage = transfer.stage.path().to_owned();
        let progress = Arc::new(Progress::default());
        let worker_progress = progress.clone();
        let worker = std::thread::spawn(move || transfer.run(&*worker_progress));
        let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
        unsafe {
            capability.SetAsyncMode(true).unwrap();
            capability.StartOperation(None).unwrap();
            assert!(capability.InOperation().unwrap().as_bool());
        }
        let format = FORMATETC {
            cfFormat: unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 0,
            tymed: TYMED_ISTREAM.0 as u32,
            ..Default::default()
        };
        let medium = directories::Medium(unsafe { object.GetData(&format).unwrap() });
        let stream = unsafe { medium.0.u.pstm.as_ref().unwrap() };
        let mut byte = 0u8;
        let mut count = 0;
        let read = |byte: &mut u8, count: &mut u32| unsafe {
            stream.Read(std::ptr::from_mut(byte).cast(), 1, Some(count))
        };
        assert_eq!(read(&mut byte, &mut count), S_OK);
        assert_eq!((byte, count), (b'g', 1));
        if matches!(finish, Finish::AppCancel) {
            progress.0.store(true, Ordering::Release);
            assert!(worker.join().unwrap().is_err());
            assert!(
                !stage.exists(),
                "close must be safe with a live Shell stream"
            );
            assert_eq!(read(&mut byte, &mut count), E_ABORT);
            assert_eq!(count, 0);
            unsafe { capability.EndOperation(E_ABORT, None, 0).unwrap() };
            drop((medium, capability, object));
        } else {
            let (result, effect) = if matches!(finish, Finish::ExplorerCancel) {
                (E_ABORT, 0)
            } else {
                let mut rest = [0u8; 3];
                assert_eq!(
                    unsafe { stream.Read(rest.as_mut_ptr().cast(), 3, Some(&mut count)) },
                    S_OK
                );
                assert_eq!(count, 3);
                assert_eq!(&rest, b"ame");
                (S_OK, DROPEFFECT_COPY.0)
            };
            unsafe { capability.EndOperation(result, None, effect).unwrap() };
            if matches!(finish, Finish::ExplorerCancel) {
                assert_eq!(read(&mut byte, &mut count), E_ABORT);
                assert!(worker.join().unwrap().is_err());
                assert!(!stage.exists());
                drop((medium, capability, object));
            } else {
                drop((medium, capability, object));
                worker.join().unwrap().unwrap();
            }
        }
        assert!(!stage.exists());
    }
}

#[test]
fn case_collisions_block_only_selections_containing_both_names() {
    let temp = tempfile::tempdir().unwrap();
    let mut listing = listing(temp.path());
    let contents = Arc::get_mut(&mut listing).unwrap();
    use ExtractionScope::{All, Filesystem, Metadata};
    for (path, bytes, scope) in [
        ("sce_sys/Menu", None, Filesystem),
        ("sce_sys/menu", None, Filesystem),
        ("mixed", None, All),
        ("mixed/Save", Some(0), Metadata),
        ("mixed/save", None, Filesystem),
        ("mixed/save/data", Some(1), Filesystem),
    ] {
        contents.items.push(ContentPath {
            path: path.into(),
            bytes,
            scope,
        });
    }
    contents.items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    contents.explorer_index = ExplorerIndex::index(&contents.items, &SilentProgress).unwrap();
    for (path, scope) in [("sce_sys", Filesystem), ("sce_sys", All), ("mixed", All)] {
        let error = prepare_offer(select(&listing, path, scope)).unwrap_err();
        assert!(error.to_string().contains("same File Explorer path"));
    }
    for (path, scope) in [
        ("sce_sys", Metadata),
        ("sce_sys/Menu", Filesystem),
        ("sce_sys/menu", Filesystem),
        ("mixed", Metadata),
        ("mixed", Filesystem),
    ] {
        select(&listing, path, scope).selection.validate().unwrap();
    }
}

#[test]
fn cancelling_before_descriptors_revokes_an_empty_folder_offer() {
    use windows::Win32::Foundation::E_ABORT;
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (object, transfer) = prepare_offer(select(
        &listing(temp.path()),
        "sce_sys/empty",
        ExtractionScope::Filesystem,
    ))
    .unwrap();
    let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
    unsafe {
        capability.SetAsyncMode(true).unwrap();
        capability.StartOperation(None).unwrap();
    }
    let stage = transfer.stage.path().to_owned();
    let progress = crate::worker::Progress::default();
    progress
        .cancelled
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(transfer.run(&progress).is_err());
    for format in [directories::descriptor_format().unwrap(), file_contents(0)] {
        assert_eq!(unsafe { object.QueryGetData(&format) }, E_ABORT);
        assert_eq!(
            unsafe { object.GetData(&format) }.err().unwrap().code(),
            E_ABORT
        );
    }
    assert!(!stage.exists());
    unsafe {
        capability.EndOperation(E_ABORT, None, 0).unwrap();
    }
}

#[test]
fn explorer_abort_stops_extraction_while_the_first_stream_is_pending() {
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };
    use windows::Win32::Foundation::E_ABORT;

    struct PauseAtFilesystem {
        started: Sender<()>,
        resume: Mutex<Receiver<()>>,
        bytes: Arc<AtomicU64>,
    }
    impl ExtractProgress for PauseAtFilesystem {
        fn bytes_processed(&self, count: u64) {
            self.bytes.fetch_add(count, Ordering::Relaxed);
        }
        fn phase(&self, phase: &str) {
            if phase == "Reading filesystem" {
                self.started.send(()).unwrap();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            }
        }
    }

    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (object, transfer) = prepare_offer(select(
        &listing(temp.path()),
        "sce_sys/payload.txt",
        ExtractionScope::Filesystem,
    ))
    .unwrap();
    let stage = transfer.stage.path().to_owned();
    let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
    unsafe {
        capability.SetAsyncMode(true).unwrap();
        capability.StartOperation(None).unwrap();
    }
    let (started, staging) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let bytes = Arc::new(AtomicU64::default());
    let observed = bytes.clone();
    let worker = std::thread::spawn(move || {
        transfer.run(&PauseAtFilesystem {
            started,
            resume: Mutex::new(paused),
            bytes: observed,
        })
    });
    let offer = AgileReference::new(&object).unwrap();
    let reader = std::thread::spawn(move || {
        let _ole = OleApartment::enter().unwrap();
        let object = offer.resolve().unwrap();
        unsafe { object.GetData(&file_contents(0)) }
            .map(directories::Medium)
            .err()
            .map(|err| err.code())
    });
    staging.recv_timeout(Duration::from_secs(20)).unwrap();
    unsafe {
        capability.EndOperation(E_ABORT, None, 0).unwrap();
    }
    resume.send(()).unwrap();
    assert_eq!(reader.join().unwrap(), Some(E_ABORT));
    let error = worker.join().unwrap().unwrap_err();
    assert_eq!(bytes.load(Ordering::Relaxed), 0);
    assert!(matches!(
        error.downcast_ref::<ExtractError>(),
        Some(ExtractError::Cancelled)
    ));
    assert!(!stage.exists());
}
