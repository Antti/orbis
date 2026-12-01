use super::{ExtractError, check_cancelled, output::valid_name};
use crate::ExtractProgress;
use orbis_pfs::directory::DirEntry;
use orbis_pkg::Pkg;
use std::{collections::HashSet, path::PathBuf};

pub(super) struct Filesystem<'a> {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<FileWork<'a>>,
}

pub(super) fn open_outer_filesystem<'a, R: AsRef<[u8]>>(
    pkg: &'a Pkg<R>,
    progress: &impl ExtractProgress,
) -> Result<std::sync::Arc<orbis_pfs::Pfs<'a>>, ExtractError> {
    let pfs_image = pkg.get_pfs_image().ok_or(ExtractError::NoPfsImage)?;
    let key = (!pfs_image.ekpfs.is_empty()).then_some(pfs_image.ekpfs);
    orbis_pfs::open_slice_with_cancel(pfs_image.data, key, || progress.is_cancelled())
        .map_err(|source| ExtractError::OpenOuterPfsFailed { source })
}

pub(super) fn open_inner_filesystem<'a>(
    outer_pfs: &std::sync::Arc<orbis_pfs::Pfs<'a>>,
    progress: &impl ExtractProgress,
) -> Result<std::sync::Arc<orbis_pfs::Pfs<'a>>, ExtractError> {
    let cancelled = || progress.is_cancelled();
    let mut outer_root = outer_pfs
        .root()
        .open_with_cancel(cancelled)
        .map_err(|e| ExtractError::OpenOuterSuperRootFailed { source: e })?;

    // Open outer uroot directory.
    let mut outer_uroot = match outer_root.remove(b"uroot") {
        Some(DirEntry::Directory(d)) => d
            .open_with_cancel(cancelled)
            .map_err(|e| ExtractError::OpenOuterUrootFailed { source: e })?,
        _ => return Err(ExtractError::NoOuterUroot),
    };

    // Get inner PFS image (pfs_image.dat).
    let inner_file = match outer_uroot.remove(b"pfs_image.dat") {
        Some(DirEntry::File(f)) => f,
        _ => return Err(ExtractError::NoInnerImage),
    };

    // Convert the file handle to an Image adapter, then open the inner PFS.
    let is_compressed = inner_file.is_compressed();
    let file_image = inner_file.into_image();

    let inner = if is_compressed {
        let pfsc = orbis_pfs::pfsc::PfscImage::open_with_cancel(file_image, cancelled)
            .map_err(|source| ExtractError::CreateDecompressorFailed { source })?;
        orbis_pfs::open_image_with_cancel(pfsc, cancelled)
    } else {
        orbis_pfs::open_image_with_cancel(file_image, cancelled)
    };
    inner.map_err(|source| ExtractError::OpenInnerPfsFailed { source })
}

pub(super) fn read_filesystem<'a, R: AsRef<[u8]>>(
    pkg: &'a Pkg<R>,
    progress: &impl ExtractProgress,
) -> Result<Filesystem<'a>, ExtractError> {
    let outer = open_outer_filesystem(pkg, progress)?;
    let inner_pfs = open_inner_filesystem(&outer, progress)?;
    let mut inner_root = inner_pfs
        .root()
        .open_with_cancel(|| progress.is_cancelled())
        .map_err(|e| ExtractError::OpenInnerSuperRootFailed { source: e })?;

    // Get inner uroot.
    let inner_uroot = match inner_root.remove(b"uroot") {
        Some(DirEntry::Directory(d)) => d,
        _ => return Err(ExtractError::NoInnerUroot),
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    collect_pfs_items(inner_uroot, &mut dirs, &mut files, progress)?;
    dirs.sort();
    files.sort_by(|a, b| a.output_path.cmp(&b.output_path));
    Ok(Filesystem { dirs, files })
}

/// A file to be extracted, collected during the directory walk.
pub(super) struct FileWork<'a> {
    pub file: orbis_pfs::file::File<'a>,
    pub output_path: PathBuf,
    pub pfs_path: String,
}

/// Walks a PFS directory tree and collects all directories
/// and files into flat lists for later parallel extraction.
fn collect_pfs_items<'a>(
    dir: orbis_pfs::directory::Directory<'a>,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<FileWork<'a>>,
    progress: &impl ExtractProgress,
) -> Result<(), ExtractError> {
    let mut pending = vec![(dir, PathBuf::new(), String::from("/"))];
    let mut visited = HashSet::new();
    while let Some((dir, output, pfs_path)) = pending.pop() {
        check_cancelled(progress)?;
        if !visited.insert(dir.inode_number()) {
            return Err(ExtractError::RepeatedDirectory { path: pfs_path });
        }
        let items = dir
            .open_with_cancel(|| progress.is_cancelled())
            .map_err(|e| ExtractError::OpenPfsDirectoryFailed {
                path: pfs_path.to_string(),
                source: e,
            })?;

        for (name, item) in items {
            check_cancelled(progress)?;
            let name_str =
                std::str::from_utf8(&name).map_err(|_| ExtractError::UnsupportedFileName {
                    path: format!("{}{}", pfs_path, String::from_utf8_lossy(&name)),
                })?;
            if !valid_name(name_str) {
                return Err(ExtractError::UnsupportedFileName {
                    path: format!("{}{}", pfs_path, name_str),
                });
            }

            let item_output = output.join(name_str);
            let item_pfs_path = format!("{}{}", pfs_path, name_str);

            match item {
                DirEntry::Directory(subdir) => {
                    dirs.push(item_output.clone());
                    pending.push((subdir, item_output, format!("{item_pfs_path}/")));
                }
                DirEntry::File(file) => {
                    files.push(FileWork {
                        file,
                        output_path: item_output,
                        pfs_path: item_pfs_path,
                    });
                }
                _ => unreachable!(),
            }
        }
    }

    Ok(())
}
