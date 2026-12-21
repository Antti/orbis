use super::Item;
use crate::{
    common,
    operations::{self, Operation, Outcome, PackageContents},
};
use orbis_cli::{ExtractionScope, SilentProgress};
use std::{fs, path::Path};

pub(super) fn listing(root: &Path) -> PackageContents {
    let path = root.join("test.pkg");
    fs::write(&path, pkg_with_empty_folder()).unwrap();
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

pub(super) fn select(contents: &PackageContents, path: &str, view: ExtractionScope) -> Item {
    let index = contents
        .listing
        .items
        .iter()
        .position(|row| row.path == path && row.visible_in(view))
        .unwrap();
    Item::from_row(contents, index, view).unwrap()
}

// uroot/sce_sys contains a regular file and an explicitly empty directory.
pub(super) fn pkg_with_empty_folder() -> Vec<u8> {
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
    common::pkg(image)
}
