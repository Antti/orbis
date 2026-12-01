use super::*;
use crate::{common, operations};
use orbis_cli::SilentProgress;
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
    core::HSTRING,
};

// uroot/sce_sys contains the game file and an explicitly empty directory.
// Package metadata contributes param.sfo to the same folder in the combined view.
fn listing(root: &Path) -> PackageContents {
    use common::{BS, dirent, le32, le64};
    let name = "payload.txt";
    let mut image = common::pfs(name, b"game", false);
    image.resize(7 * BS, 0);
    le64(&mut image, 0x28, 7);
    le64(&mut image, 0x30, 5);
    for (inode, block) in [(3, 5), (4, 6)] {
        let dst = BS + inode * 168;
        image.copy_within(BS + 168..BS + 2 * 168, dst);
        le32(&mut image, dst + 100, block);
    }
    dirent(&mut image[2 * BS..], 3, 3, "uroot");
    dirent(&mut image[5 * BS..], 1, 3, "sce_sys");
    dirent(&mut image[3 * BS + 16 + name.len()..], 4, 3, "empty");
    let path = root.join("test.pkg");
    fs::write(&path, common::pkg(image)).unwrap();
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
    contents
}

fn select(contents: &PackageContents, path: &str, scope: ExtractionScope) -> Item {
    Item::from_row(
        contents,
        contents.items.iter().position(|e| e.path == path).unwrap(),
        scope,
    )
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
    for path in ["sce_sys", "sce_sys/empty", "sce_sys/payload.txt"] {
        let dest = tempfile::tempdir().unwrap();
        let (object, transfer) =
            prepare_offer(select(&listing, path, ExtractionScope::Filesystem)).unwrap();
        let folder: IShellItem = unsafe {
            SHCreateItemFromParsingName(&HSTRING::from(dest.path().as_os_str()), None).unwrap()
        };
        let target: IDropTarget = unsafe { folder.BindToHandler(None, &BHID_SFUIObject).unwrap() };
        std::thread::scope(|threads| {
            let object = object;
            let worker = threads.spawn(move || transfer.run(&SilentProgress));
            // Run the receiving copy synchronously so Drop returns after the
            // filesystem is populated, even on a headless Windows CI runner.
            let capability = object.cast::<IDataObjectAsyncCapability>().unwrap();
            let mut effect = DROPEFFECT_COPY;
            unsafe {
                capability.SetAsyncMode(false).unwrap();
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
            drop(capability);
            drop(object);
            drop(target);
            worker.join().unwrap().unwrap();
        });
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
