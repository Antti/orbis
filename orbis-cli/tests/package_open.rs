use orbis_cli::{OpenPkgError, SelectedPackageError, SelectedPackageFile, inspect_pkg, open_pkg};

#[test]
fn callers_can_exhaustively_match_package_open_errors() {
    let directory = tempfile::tempdir().unwrap();
    for open in [open_pkg, inspect_pkg] {
        let error = unsafe { open(directory.path()) }.unwrap_err();
        match error {
            OpenPkgError::NotFile => {}
            OpenPkgError::Metadata { .. }
            | OpenPkgError::OpenFile { .. }
            | OpenPkgError::MmapFile { .. }
            | OpenPkgError::ParsePkg { .. } => panic!("expected NotFile, got {error}"),
        }
    }
}

#[test]
fn selected_package_distinguishes_open_errors_from_file_changes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("game.pkg");
    std::fs::write(&path, b"invalid PKG").unwrap();
    let selected = SelectedPackageFile::open(&path).unwrap();
    assert!(matches!(
        unsafe { selected.inspect() },
        Err(SelectedPackageError::Open {
            source: OpenPkgError::ParsePkg { .. }
        })
    ));

    std::fs::write(&path, b"changed").unwrap();
    assert!(matches!(
        unsafe { selected.inspect() },
        Err(SelectedPackageError::PackageChanged)
    ));
}
