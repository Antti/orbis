use super::{Failure, Operation, PackageSource, Passcode, Result, unlock};
use orbis_cli::{
    ExtractError, ExtractProgress, ExtractionScope, ListedItem, PkgExtractor, SelectedPackageFile,
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};

#[derive(Debug)]
pub struct ContentPath {
    pub path: String,
    /// Directories have no individual file size.
    pub bytes: Option<u64>,
    /// Shared directories belong to both source views.
    pub scope: ExtractionScope,
}

#[derive(Debug)]
pub struct BrowsedPackage {
    pub file: SelectedPackageFile,
    passcode: Option<Arc<Passcode>>,
}

impl BrowsedPackage {
    pub(super) fn open(&self) -> Result<orbis_cli::MappedPackage> {
        // As during package inspection, the input must stay unchanged during this operation.
        unlock(unsafe { self.file.inspect()? }, self.passcode.as_deref())
    }
}

#[derive(Debug)]
pub struct PackageContents {
    pub package: Arc<BrowsedPackage>,
    pub items: Vec<ContentPath>,
    pub filesystem_error: Option<String>,
    // Paths (including parent folders) that would request conflicting outputs in the combined view.
    requires_layer: BTreeSet<String>,
}

impl PackageContents {
    pub(super) fn read(source: PackageSource, progress: &impl ExtractProgress) -> Result<Self> {
        let package = Arc::new(BrowsedPackage {
            file: SelectedPackageFile::open(&source.path)?,
            passcode: source.passcode,
        });
        let mut pkg = package.open()?;
        let mut directories = BTreeSet::new();
        let mut items = Vec::new();
        for entry in PkgExtractor::new(&pkg, progress, false).list_entries()? {
            let Some(path) = entry.path else { continue };
            // The metadata table has no entries for parent directories.
            for (end, _) in path.match_indices('/') {
                directories.insert(path[..end].to_owned());
            }
            items.push(ContentPath {
                path,
                bytes: Some(entry.size),
                scope: ExtractionScope::Metadata,
            });
        }
        items.extend(directories.into_iter().map(|path| ContentPath {
            path,
            bytes: None,
            scope: ExtractionScope::Metadata,
        }));
        let mut listing = Self {
            package,
            items,
            filesystem_error: None,
            requires_layer: BTreeSet::new(),
        };
        progress.phase("Reading game filesystem");
        let filesystem: Result<Vec<ListedItem>> = (|| {
            orbis_cli::prepare_filesystem(&mut pkg)?;
            Ok(PkgExtractor::new(&pkg, progress, false).list_files()?)
        })();
        match filesystem {
            Ok(files) => listing.add_filesystem(files, progress)?,
            Err(error) => {
                listing.filesystem_error = Some(Failure::from_error(error.as_ref()).details)
            }
        }
        listing.items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        Ok(listing)
    }

    fn add_filesystem(
        &mut self,
        files: Vec<ListedItem>,
        progress: &impl ExtractProgress,
    ) -> Result<()> {
        // Use the extractor's case-insensitive output namespace when comparing layers.
        let metadata: HashMap<_, _> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.path.to_lowercase(), i))
            .collect();
        for file in files {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            let Some(path) = file.path else { continue };
            if let Some(&index) = metadata.get(&path.to_lowercase()) {
                let entry = &mut self.items[index];
                if entry.path == path && entry.bytes.is_none() && file.is_directory {
                    entry.scope = ExtractionScope::All;
                    continue;
                }
                for name in [&entry.path, &path] {
                    self.requires_layer.insert(name.clone());
                    for (end, _) in name.match_indices('/') {
                        self.requires_layer.insert(name[..end].to_owned());
                    }
                }
            }
            self.items.push(ContentPath {
                path,
                bytes: (!file.is_directory).then_some(file.size),
                scope: ExtractionScope::Filesystem,
            });
        }
        Ok(())
    }

    pub fn has_overlaps(&self) -> bool {
        !self.requires_layer.is_empty()
    }

    pub fn selectable(&self, scope: ExtractionScope, path: &str) -> bool {
        scope != ExtractionScope::All || !self.requires_layer.contains(path)
    }

    pub fn extract_selected(
        &self,
        view: ExtractionScope,
        paths: &BTreeSet<String>,
        output: PathBuf,
    ) -> Option<Operation> {
        // An empty path list means "everything" to the extractor.
        if paths.is_empty() || paths.iter().any(|p| !self.selectable(view, p)) {
            return None;
        }
        let scope = if view == ExtractionScope::All
            && paths.iter().all(|p| {
                self.items
                    .binary_search_by(|item| item.path.cmp(p))
                    .is_ok_and(|index| self.items[index].scope == ExtractionScope::Metadata)
            }) {
            ExtractionScope::Metadata
        } else {
            view
        };
        Some(Operation::ExtractSelected {
            package: self.package.clone(),
            scope,
            paths: paths.iter().cloned().collect(),
            output,
        })
    }
}
