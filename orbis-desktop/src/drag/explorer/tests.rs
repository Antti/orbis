use super::*;
use crate::{
    drag::fixtures::{listing, select},
    operations::{self, ContentPath},
};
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

fn file_contents(index: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) } as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed: TYMED_ISTREAM.0 as u32,
        ..Default::default()
    }
}

fn prepare_offer(item: Item) -> Result<(IDataObject, Transfer)> {
    super::prepare_offer(item, sync_progress::SourceUi::current())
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
            let index = names
                .iter()
                .position(|entry| entry.0 == r"sce_sys\param.sfo")
                .unwrap();
            let fmt = file_contents(index as i32);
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

#[test]
fn reopening_a_nested_file_stages_it_once_under_its_package_path() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Extractions(AtomicUsize);
    impl ExtractProgress for Extractions {
        fn bytes_total(&self, _: u64) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = "sce_sys/payload.txt";
    let item = select(&listing(temp.path()), path, ExtractionScope::All);
    let (object, transfer) = prepare_offer(item).unwrap();
    let stage = transfer.stage.path().to_owned();
    assert_eq!(descriptors(&object), [("payload.txt".into(), false)]);
    let extractions = Extractions::default();
    std::thread::scope(|threads| {
        let worker = threads.spawn(|| transfer.run(&extractions));
        for _ in 0..2 {
            let _stream =
                directories::Medium(unsafe { object.GetData(&file_contents(0)).unwrap() });
            assert_eq!(fs::read(stage.join(path)).unwrap(), b"game");
        }
        drop(object);
        worker.join().unwrap().unwrap();
    });
    assert_eq!(extractions.0.load(Ordering::Relaxed), 1);
    assert!(!stage.exists());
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
        let mut worker = None;
        run_drag(
            object,
            transfer,
            |op| {
                worker = Some(std::thread::spawn(move || {
                    operations::run(op, &SilentProgress)
                }));
                Ok(())
            },
            |object| unsafe {
                object
                    .cast::<IDataObjectAsyncCapability>()?
                    .SetAsyncMode(asynchronous)?;
                let mut effect = DROPEFFECT_COPY;
                target.DragEnter(
                    object,
                    MK_LBUTTON | MK_CONTROL,
                    POINTL::default(),
                    &mut effect,
                )?;
                assert_eq!(effect, DROPEFFECT_COPY);
                target.Drop(object, MK_CONTROL, POINTL::default(), &mut effect)
            },
        )
        .unwrap();
        let worker = worker.unwrap();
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
    let contents = Arc::get_mut(&mut listing.listing).unwrap();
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
    let contents = Arc::get_mut(&mut listing.listing).unwrap();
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
    assert!(
        !transfer.session.has_stream_table(),
        "descriptors must not allocate file streams"
    );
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
fn async_completion_releases_staging_while_explorer_retains_the_offer_and_stream() {
    use crate::operations::Failure;
    use windows::Win32::Foundation::{E_ABORT, ERROR_CANCELLED, ERROR_DISK_FULL, S_OK};

    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    // None simulates the user pressing Cancel in Orbis rather than in Explorer.
    for (result, effect) in [
        (None, 0),
        (Some(E_ABORT), 0),
        (Some(ERROR_CANCELLED.to_hresult()), 0),
        (
            Some(windows::Win32::UI::Shell::COPYENGINE_E_USER_CANCELLED),
            0,
        ),
        (Some(S_OK), 0),
        (Some(ERROR_DISK_FULL.to_hresult()), 0),
        (Some(S_OK), DROPEFFECT_COPY.0),
    ] {
        let listing = listing(temp.path());
        let listing_ref = Arc::downgrade(&listing.listing);
        let (object, transfer) = prepare_offer(select(
            &listing,
            "sce_sys/payload.txt",
            ExtractionScope::Filesystem,
        ))
        .unwrap();
        drop(listing);
        let session = transfer.session.clone();
        let files_ref = Arc::downgrade(&session.files().unwrap());
        let stage = transfer.stage.path().to_owned();
        let progress = Arc::new(crate::worker::Progress::default());
        let worker_progress = progress.clone();
        let worker = std::thread::spawn(move || transfer.run(&*worker_progress));
        let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
        unsafe {
            capability.SetAsyncMode(true).unwrap();
            capability.StartOperation(None).unwrap();
        }
        let medium = directories::Medium(unsafe { object.GetData(&file_contents(0)).unwrap() });
        let stream = unsafe { medium.0.u.pstm.as_ref().unwrap() };
        let mut bytes = [0u8; 4];
        let mut count = 0;
        assert_eq!(
            unsafe { stream.Read(bytes.as_mut_ptr().cast(), 4, Some(&mut count)) },
            S_OK
        );
        assert_eq!((count, &bytes), (4, b"game"));

        if let Some(hr) = result {
            unsafe { capability.EndOperation(hr, None, effect).unwrap() };
        } else {
            progress
                .cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !worker.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker waited for Shell to release its references"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let outcome = worker.join().unwrap();
        if effect == DROPEFFECT_COPY.0 {
            assert!(matches!(outcome.unwrap(), Outcome::DragDismissed));
        } else if result == Some(ERROR_DISK_FULL.to_hresult()) {
            let error = outcome.unwrap_err();
            assert!(!Failure::from_error(error.as_ref()).cancelled);
            assert_eq!(
                error.downcast_ref::<windows::core::Error>().unwrap().code(),
                ERROR_DISK_FULL.to_hresult()
            );
        } else {
            assert!(Failure::from_error(outcome.unwrap_err().as_ref()).cancelled);
        }
        assert!(!stage.exists());
        assert!(
            files_ref.upgrade().is_none(),
            "the finished session retained the stream table"
        );
        assert!(
            listing_ref.upgrade().is_none(),
            "the Shell retained the listing"
        );
        assert_eq!(
            unsafe { stream.Read(bytes.as_mut_ptr().cast(), 1, Some(&mut count)) },
            E_ABORT
        );
        assert_eq!(count, 0);
        if result.is_none() {
            unsafe { capability.EndOperation(E_ABORT, None, 0).unwrap() };
        }
        drop((medium, capability, object));
    }
}

#[test]
fn case_collisions_block_only_selections_containing_both_names() {
    let temp = tempfile::tempdir().unwrap();
    let mut listing = listing(temp.path());
    let contents = Arc::get_mut(&mut listing.listing).unwrap();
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
    let contents = listing(temp.path());
    let file = contents.package.file_ref();
    let (object, transfer) = prepare_offer(select(
        &contents,
        "sce_sys/empty",
        ExtractionScope::Filesystem,
    ))
    .unwrap();
    drop(contents);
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
    assert!(
        file.upgrade().is_none(),
        "Shell retained the package after cancellation"
    );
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

#[test]
fn replaced_package_fails_directory_requests_and_file_staging() {
    use windows::Win32::Foundation::E_FAIL;
    let _ole = OleApartment::enter().unwrap();
    for (selected, format) in [
        ("sce_sys/empty", directories::descriptor_format().unwrap()),
        ("sce_sys/empty", file_contents(0)),
        ("sce_sys/payload.txt", file_contents(0)),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let contents = listing(temp.path());
        let (object, transfer) =
            prepare_offer(select(&contents, selected, ExtractionScope::Filesystem)).unwrap();
        let stage = transfer.stage.path().to_owned();
        assert_eq!(descriptors(&object).len(), 1);
        let path = temp.path().join("test.pkg");
        fs::rename(&path, temp.path().join("original.pkg")).unwrap();
        fs::write(&path, crate::drag::fixtures::pkg_with_empty_folder()).unwrap();
        let worker = std::thread::spawn(move || transfer.run(&SilentProgress));
        let error = unsafe { object.GetData(&format) }.err().unwrap();
        assert_eq!(error.code(), E_FAIL);
        let worker_error = worker.join().unwrap().unwrap_err();
        assert!(!stage.exists());
        assert!(
            worker_error.to_string().contains("selected PKG changed"),
            "{worker_error}"
        );
    }
}

#[test]
fn async_target_requesting_a_stream_on_the_source_thread_can_cancel_staging() {
    struct Cancel;
    impl sync_progress::ProgressWindow for Cancel {
        fn update(&self, _: u64, _: u64) -> windows::core::Result<bool> {
            Ok(true)
        }
    }
    let (error, worker_error) = request_blocking_stream(|| Ok(Box::new(Cancel)));
    assert_eq!(error.code(), windows::Win32::Foundation::E_ABORT);
    assert!(operations::Failure::from_error(worker_error.as_ref()).cancelled);
}

#[test]
fn unavailable_progress_window_fails_the_blocked_stream_and_cleans_staging() {
    use windows::Win32::Foundation::E_OUTOFMEMORY;
    let (error, worker_error) = request_blocking_stream(|| Err(E_OUTOFMEMORY.into()));
    assert_eq!(error.code(), E_OUTOFMEMORY);
    assert_eq!(
        worker_error
            .downcast::<windows::core::Error>()
            .unwrap()
            .code(),
        E_OUTOFMEMORY
    );
}

fn request_blocking_stream(
    open: sync_progress::OpenProgress,
) -> (
    windows::core::Error,
    Box<dyn std::error::Error + Send + Sync>,
) {
    use std::time::Instant;
    use windows::Win32::Foundation::E_ABORT;
    struct SlowExtraction(Arc<Session>);
    impl ExtractProgress for SlowExtraction {
        fn phase(&self, name: &str) {
            if name == "Reading filesystem" {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !self.0.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let item = select(
        &listing(temp.path()),
        "sce_sys/payload.txt",
        ExtractionScope::Filesystem,
    );
    let (object, transfer) =
        super::prepare_offer(item, sync_progress::SourceUi::with_progress(open)).unwrap();
    let stage = transfer.stage.path().to_owned();
    let session = transfer.session.clone();
    let worker = std::thread::spawn(move || transfer.run(&SlowExtraction(session)));
    let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
    unsafe {
        capability.SetAsyncMode(true).unwrap();
        capability.StartOperation(None).unwrap();
    }
    let result = unsafe { object.GetData(&file_contents(0)) }.map(directories::Medium);
    let error = result.err();
    unsafe { capability.EndOperation(E_ABORT, None, 0).unwrap() };
    drop(object);
    let outcome = worker.join().unwrap();
    assert!(!stage.exists());
    (
        error.expect("the pending stream should fail"),
        outcome.unwrap_err(),
    )
}

#[test]
fn failed_worker_start_leaves_the_offer_unpublished_and_releases_the_stage() {
    let _ole = OleApartment::enter().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (offer, transfer) = prepare_offer(select(
        &listing(temp.path()),
        "sce_sys",
        ExtractionScope::All,
    ))
    .unwrap();
    let path = transfer.stage.path().to_owned();
    let error = run_drag(
        offer,
        transfer,
        |_| Err("worker failed to start".into()),
        |_| panic!("entered native drag loop"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "worker failed to start");
    assert!(!path.exists());
}

#[test]
fn descriptor_table_preserves_directory_attributes_and_64_bit_file_sizes() {
    use windows::Win32::UI::Shell::FD_FILESIZE;
    let bytes = (5u64 << 32) + 7;
    let entries = [
        ("data", None),
        ("data/😀", Some(bytes)),
        ("data/empty.txt", Some(0)),
    ];
    directories::descriptors(entries.len(), entries.into_iter())
        .unwrap()
        .with_descriptors(|rows| {
            assert_eq!(rows.len(), 3);
            for (row, (path, size)) in rows.iter().zip(entries) {
                let name = row.cFileName;
                let end = name.iter().position(|&unit| unit == 0).unwrap();
                assert_eq!(
                    String::from_utf16(&name[..end]).unwrap(),
                    path.replace('/', "\\")
                );
                assert_eq!(
                    row.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
                    size.is_none()
                );
                assert_eq!(row.dwFlags & FD_FILESIZE.0 as u32 != 0, size.is_some());
                assert_eq!(
                    (u64::from(row.nFileSizeHigh) << 32) | u64::from(row.nFileSizeLow),
                    size.unwrap_or(0)
                );
            }
            Ok(())
        })
        .unwrap();
}
