use super::{Failure, Operation, PackageSource, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope, ListedItem, PkgExtractor};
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

impl ContentPath {
    /// Shared folders follow the selected view. Other rows belong to one layer.
    pub fn scope_in(&self, view: ExtractionScope) -> Option<ExtractionScope> {
        match (self.scope, view) {
            (ExtractionScope::All, scope) | (scope, ExtractionScope::All) => Some(scope),
            (scope, view) => (scope == view).then_some(scope),
        }
    }

    pub fn visible_in(&self, view: ExtractionScope) -> bool {
        self.scope_in(view).is_some()
    }
}

#[derive(Debug)]
pub enum UnavailableLayer {
    Metadata(String),
    Filesystem(String),
}

#[derive(Debug)]
pub struct PackageContents {
    pub package: PackageSource,
    pub listing: Arc<ContentListing>,
    pub unavailable: Option<UnavailableLayer>,
    // Paths that require choosing one of the two package layers.
    requires_layer: BTreeSet<String>,
}

#[derive(Debug)]
pub struct ContentListing {
    pub items: Vec<ContentPath>,
    #[cfg(windows)]
    pub(crate) explorer_index: crate::drag::ExplorerIndex,
}

impl PackageContents {
    pub(super) fn read(package: PackageSource, progress: &impl ExtractProgress) -> Result<Self> {
        let mut pkg = package.open()?;
        let metadata = PkgExtractor::new(&pkg, progress, false)
            .list_entries()
            .map_err(|error| Failure::from_error(&error).details);
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        progress.phase("Reading game filesystem");
        let filesystem: Result<Vec<ListedItem>> = (|| {
            orbis_cli::prepare_filesystem(&mut pkg)?;
            Ok(PkgExtractor::new(&pkg, progress, false).list_files()?)
        })();
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        let filesystem = filesystem.map_err(|error| Failure::from_error(error.as_ref()).details);
        let (entries, files, unavailable) = match (metadata, filesystem) {
            (Ok(entries), Ok(files)) => (entries, files, None),
            (Err(error), Ok(files)) => (Vec::new(), files, Some(UnavailableLayer::Metadata(error))),
            (Ok(entries), Err(error)) => (
                entries,
                Vec::new(),
                Some(UnavailableLayer::Filesystem(error)),
            ),
            (Err(metadata), Err(filesystem)) => {
                return Err(
                    format!("Package metadata: {metadata}\nGame filesystem: {filesystem}").into(),
                );
            }
        };
        let mut directories = BTreeSet::new();
        let mut items = Vec::new();
        for entry in entries {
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
        let mut requires_layer = BTreeSet::new();
        Self::add_filesystem(&mut items, files, &mut requires_layer, progress)?;
        items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let listing = ContentListing {
            #[cfg(windows)]
            explorer_index: crate::drag::ExplorerIndex::index(&items, progress)?,
            items,
        };
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        Ok(Self {
            package,
            listing: Arc::new(listing),
            unavailable,
            requires_layer,
        })
    }

    fn add_filesystem(
        items: &mut Vec<ContentPath>,
        files: Vec<ListedItem>,
        requires_layer: &mut BTreeSet<String>,
        progress: &impl ExtractProgress,
    ) -> Result<()> {
        // Use the extractor's case-insensitive output namespace when comparing layers.
        let metadata: HashMap<_, _> = items
            .iter()
            .enumerate()
            .map(|(i, entry)| (orbis_cli::extract::extraction_path_key(&entry.path), i))
            .collect();
        for file in files {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            let Some(path) = file.path else { continue };
            if let Some(&index) = metadata.get(&orbis_cli::extract::extraction_path_key(&path)) {
                let entry = &mut items[index];
                if entry.path == path && entry.bytes.is_none() && file.is_directory {
                    entry.scope = ExtractionScope::All;
                    continue;
                }
                for name in [&entry.path, &path] {
                    requires_layer.insert(name.clone());
                    for (end, _) in name.match_indices('/') {
                        requires_layer.insert(name[..end].to_owned());
                    }
                }
            }
            items.push(ContentPath {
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
        let mut scope = None;
        for path in paths {
            if !self.selectable(view, path) {
                return None;
            }
            // In a single-layer view the path already has an unambiguous source.
            let source = if view == ExtractionScope::All {
                let rows = &self.listing.items;
                let index = rows.binary_search_by(|row| row.path.cmp(path)).ok()?;
                rows[index].scope_in(view)?
            } else {
                view
            };
            scope = Some(match scope {
                Some(previous) if previous != source => ExtractionScope::All,
                _ => source,
            });
        }
        Some(Operation::ExtractSelected {
            package: self.package.clone(),
            scope: scope?,
            paths: paths.iter().cloned().collect(),
            output,
        })
    }
}
