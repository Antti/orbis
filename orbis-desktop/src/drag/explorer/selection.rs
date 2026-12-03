use super::Entry;
use crate::operations::{ContentPath, PackageContents, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use std::{collections::HashMap, io, sync::Arc};
use virtual_file_transfer::{FactorySource, SourceReader, VirtualFile};

// Only keep failures. Index on the browse worker so starting any drag takes a lookup,
// even when a single incompatible descendant is at the end of a large folder.
#[derive(Default, Debug)]
pub(crate) struct InvalidDragNames {
    metadata: HashMap<String, Arc<str>>,
    filesystem: HashMap<String, Arc<str>>,
}

impl InvalidDragNames {
    pub(crate) fn index(rows: &[ContentPath], progress: &impl ExtractProgress) -> Result<Self> {
        let mut invalid = Self::default();
        for row in rows {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            let Some(mut error) = name_error(&row.path) else {
                continue;
            };
            // Files are staged under their original package path. An invalid staging
            // component still affects a file dragged from below that component.
            let staging_error = row
                .bytes
                .and_then(|_| row.path.split('/').find_map(name_error));
            let mut start = 0;
            loop {
                let relative = &row.path[start..];
                let end = relative.find('/').map(|offset| start + offset);
                let root = &row.path[..end.unwrap_or(row.path.len())];
                let reason = staging_error.as_ref().unwrap_or(&error);
                let message: Arc<str> =
                    format!("Cannot drag {} to File Explorer: {reason}", row.path).into();
                if row.scope != ExtractionScope::Filesystem {
                    invalid
                        .metadata
                        .entry(root.into())
                        .or_insert_with(|| message.clone());
                }
                if row.scope != ExtractionScope::Metadata {
                    invalid.filesystem.entry(root.into()).or_insert(message);
                }
                let Some(end) = end else { break };
                start = end + 1;
                if staging_error.is_none() {
                    // Selecting a deeper row can bring the advertised path under the limit.
                    let Some(next) = name_error(&row.path[start..]) else {
                        break;
                    };
                    error = next;
                }
            }
        }
        Ok(invalid)
    }

    fn check(&self, path: &str, scope: ExtractionScope) -> Result<()> {
        let error = match scope {
            ExtractionScope::Metadata => self.metadata.get(path),
            ExtractionScope::Filesystem => self.filesystem.get(path),
            ExtractionScope::All => self
                .metadata
                .get(path)
                .or_else(|| self.filesystem.get(path)),
        };
        match error {
            Some(message) => Err(message.to_string().into()),
            None => Ok(()),
        }
    }
}

// VirtualFile validates Windows components and the UTF-16 descriptor limit at construction.
fn name_error(path: &str) -> Option<virtual_file_transfer::Error> {
    let empty = FactorySource::new(|| Ok(SourceReader::seekable(io::Cursor::new([]))));
    VirtualFile::new(path, Box::new(empty)).err()
}

#[derive(Clone, Debug)]
pub(in crate::drag) struct Selection {
    pub(in crate::drag) contents: Arc<PackageContents>,
    pub(in crate::drag) index: usize,
    pub(in crate::drag) scope: ExtractionScope,
}

impl Selection {
    pub(super) fn validate(&self) -> Result<()> {
        self.contents
            .invalid_drag_names
            .check(&self.contents.items[self.index].path, self.scope)
    }

    pub(super) fn entries(&self) -> Vec<Entry> {
        let contents = &self.contents;
        let scope = self.scope;
        let row = &contents.items[self.index];
        let start = row.path.rfind('/').map_or(0, |i| i + 1);
        let entry = |row: &crate::operations::ContentPath| Entry {
            name: row.path[start..].replace('/', "\\").into(),
            bytes: row.bytes,
        };
        let mut entries = vec![entry(row)];
        if row.bytes.is_none() {
            let prefix = format!("{}/", row.path);
            let first = contents.items.partition_point(|r| r.path < prefix);
            entries.extend(
                contents.items[first..]
                    .iter()
                    .take_while(|r| r.path.starts_with(&prefix))
                    .filter(|r| {
                        scope == ExtractionScope::All
                            || r.scope == ExtractionScope::All
                            || r.scope == scope
                    })
                    .map(entry),
            );
        }
        entries
    }
}
