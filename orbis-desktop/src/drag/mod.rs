//! A native drag offers one browser row, with the same layer and recursion rules as extraction.
#[cfg(test)]
mod fixtures;

use crate::operations::{self, PackageContents, PackageSource, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use std::path::Path;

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
pub(crate) use explorer::InvalidDragNames;
#[cfg(windows)]
pub use explorer::{Transfer, begin};

#[cfg(target_os = "macos")]
pub const HINT: &str = "Drag to Finder to extract";
#[cfg(windows)]
pub const HINT: &str = "Drag to File Explorer to extract";

#[derive(Debug)]
pub struct Item {
    pub package: PackageSource,
    pub path: String,
    #[cfg(target_os = "macos")]
    pub directory: bool,
    pub scope: ExtractionScope,
    #[cfg(windows)]
    selection: explorer::Selection,
}

impl Item {
    pub fn from_row(
        contents: &std::sync::Arc<PackageContents>,
        index: usize,
        view: ExtractionScope,
    ) -> Self {
        let row = &contents.items[index];
        let scope = if view == ExtractionScope::All {
            row.scope
        } else {
            view
        };
        Self {
            path: row.path.clone(),
            scope,
            package: contents.package.clone(),
            #[cfg(target_os = "macos")]
            directory: row.bytes.is_none(),
            #[cfg(windows)]
            selection: explorer::Selection {
                contents: contents.clone(),
                index,
                scope,
            },
        }
    }

    fn extract(&self, root: &Path, progress: &impl ExtractProgress) -> Result<()> {
        let mut pkg = self.package.open()?;
        let report = operations::extract_paths(
            &mut pkg,
            root,
            false,
            self.scope,
            std::slice::from_ref(&self.path),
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
