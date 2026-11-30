use super::{Failure, Operation, PackageSource, Result};
use orbis_cli::{ExtractError, ExtractOptions, ExtractProgress, ListedItem, PkgExtractor};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Debug)]
pub struct ContentPath {
    pub path: String,
    /// Directories have no individual file size.
    pub bytes: Option<u64>,
}

#[derive(Debug)]
pub struct PackageContents {
    pub source: PackageSource,
    pub items: Vec<ContentPath>,
    pub filesystem_error: Option<String>,
    metadata_paths: BTreeSet<String>,
}

impl PackageContents {
    pub(super) fn read(source: PackageSource, progress: &impl ExtractProgress) -> Result<Self> {
        let mut pkg = source.open()?;
        let mut directories = BTreeSet::new();
        let mut paths = Vec::new();
        for entry in PkgExtractor::new(&pkg, progress, false).list_entries()? {
            let Some(path) = entry.path else { continue };
            // The metadata table has no entries for parent directories.
            for (end, _) in path.match_indices('/') {
                directories.insert(path[..end].to_owned());
            }
            paths.push(ContentPath {
                path,
                bytes: Some(entry.size),
            });
        }
        let mut metadata_paths = directories.clone();
        metadata_paths.extend(paths.iter().map(|item| item.path.clone()));

        progress.phase("Reading game filesystem");
        let filesystem: Result<Vec<ListedItem>> = (|| {
            orbis_cli::prepare_filesystem(&mut pkg)?;
            Ok(PkgExtractor::new(&pkg, progress, false).list_files()?)
        })();
        let filesystem_error = match filesystem {
            Ok(files) => {
                for file in files {
                    if progress.is_cancelled() {
                        return Err(ExtractError::Cancelled.into());
                    }
                    let Some(path) = file.path else { continue };
                    // A folder present in both lists also needs its filesystem children.
                    metadata_paths.remove(&path);
                    if file.is_directory {
                        directories.insert(path);
                    } else {
                        paths.push(ContentPath {
                            path,
                            bytes: Some(file.size),
                        });
                    }
                }
                None
            }
            Err(error) => Some(Failure::from_error(error.as_ref()).details),
        };
        paths.extend(
            directories
                .into_iter()
                .map(|path| ContentPath { path, bytes: None }),
        );
        paths.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        Ok(Self {
            source,
            items: paths,
            filesystem_error,
            metadata_paths,
        })
    }

    pub fn extract_selected(&self, paths: &BTreeSet<String>, output: PathBuf) -> Option<Operation> {
        // An empty path list means "everything" to the extractor.
        if paths.is_empty() {
            return None;
        }
        Some(Operation::Extract {
            source: self.source.clone(),
            options: ExtractOptions {
                metadata_only: paths.is_subset(&self.metadata_paths),
                paths: paths.iter().cloned().collect(),
            },
            output,
            resume: true,
        })
    }
}
