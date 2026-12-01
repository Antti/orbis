//! A native drag offers one browser row, with the same layer and recursion rules as extraction.
#[cfg(test)]
mod fixtures;

use crate::operations::{
    self, ContentListing, ContentPath, PackageContents, PackageSource, Result,
};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use std::{path::Path, sync::Arc};

#[cfg(target_os = "macos")]
mod finder;
#[cfg(target_os = "macos")]
pub use finder::{Transfer, begin};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LinuxDrag, Transfer};
#[cfg(target_os = "linux")]
pub const HINT: &str = "Drag to your file manager to extract";

#[cfg(windows)]
mod explorer;
#[cfg(windows)]
pub(crate) use explorer::ExplorerIndex;
#[cfg(windows)]
pub use explorer::{Transfer, begin};

#[cfg(target_os = "macos")]
pub const HINT: &str = "Drag to Finder to extract";
#[cfg(windows)]
pub const HINT: &str = "Drag to File Explorer to extract";

#[derive(Debug)]
pub struct Item {
    package: PackageSource,
    pub selection: Selection,
}

/// The same row and resolved layer drive both the native offer and extraction.
#[derive(Clone, Debug)]
pub struct Selection {
    listing: Arc<ContentListing>,
    index: usize,
    pub scope: ExtractionScope,
}

impl Selection {
    pub fn root(&self) -> &ContentPath {
        &self.listing.items[self.index]
    }
}

impl Item {
    pub fn from_row(
        contents: &PackageContents,
        index: usize,
        view: ExtractionScope,
    ) -> Option<Self> {
        let scope = contents.listing.items.get(index)?.scope_in(view)?;
        Some(Self {
            package: contents.package.clone(),
            selection: Selection {
                listing: contents.listing.clone(),
                index,
                scope,
            },
        })
    }

    fn extract(&self, root: &Path, progress: &impl ExtractProgress) -> Result<()> {
        let mut pkg = self.package.open()?;
        let report = operations::extract_paths(
            &mut pkg,
            root,
            false,
            self.selection.scope,
            std::slice::from_ref(&self.selection.root().path),
            progress,
        )?;
        if !report.skipped.is_empty() {
            return Err(ExtractError::Incomplete {
                skipped: report.skipped.len(),
            }
            .into());
        }
        if progress.is_cancelled() {
            return Err(ExtractError::Cancelled.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExtractionScope::{All, Filesystem, Metadata};

    #[test]
    fn dragging_and_extracting_a_row_use_the_same_layer() {
        let temp = tempfile::tempdir().unwrap();
        let contents = fixtures::listing(temp.path());
        for (path, view, expected) in [
            ("sce_sys", All, All),
            ("sce_sys", Metadata, Metadata),
            ("sce_sys", Filesystem, Filesystem),
            ("sce_sys/param.sfo", All, Metadata),
            ("sce_sys/payload.txt", All, Filesystem),
        ] {
            let item = fixtures::select(&contents, path, view);
            let paths = [path.to_owned()].into();
            let Some(operations::Operation::ExtractSelected { scope, .. }) =
                contents.extract_selected(view, &paths, temp.path().join("out"))
            else {
                panic!("expected an extraction for {path} in {view:?}");
            };
            assert_eq!(item.selection.root().path, path);
            assert_eq!(item.selection.scope, expected);
            assert_eq!(scope, expected);
        }
    }
}
