use super::Entry;
use crate::operations::{ContentPath, PackageContents, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope};
use std::{cmp::Ordering, collections::HashMap, io, ops::Range, sync::Arc};
use virtual_file_transfer::{FactorySource, SourceReader, VirtualFile};
use windows::Win32::Globalization::{CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal};

// Build this on the browse worker. Starting a drag and probing its formats only
// need lookups in the immutable package listing.
#[derive(Default, Debug)]
pub(crate) struct ExplorerIndex {
    combined: HashMap<String, Arc<str>>,
    metadata_only: Vec<usize>,
    shared: Vec<usize>,
    metadata: HashMap<String, Arc<str>>,
    filesystem: HashMap<String, Arc<str>>,
}

impl ExplorerIndex {
    pub(crate) fn index(rows: &[ContentPath], progress: &impl ExtractProgress) -> Result<Self> {
        let mut invalid = Self::default();
        let mut siblings = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            match row.scope {
                ExtractionScope::Metadata => invalid.metadata_only.push(i),
                ExtractionScope::All => invalid.shared.push(i),
                ExtractionScope::Filesystem => {}
            }
            let (parent, name) = row.path.rsplit_once('/').unwrap_or(("", &row.path));
            siblings.push((parent, name.encode_utf16().collect::<Vec<_>>(), row));
            invalid.check_name(row);
        }
        // Directory rows are explicit, including parents synthesized for metadata.
        // Two names can alias only when their first differing components are siblings.
        siblings.sort_unstable_by(|a, b| {
            a.0.cmp(b.0)
                .then_with(|| compare_names(&a.1, &b.1))
                .then_with(|| a.2.path.cmp(&b.2.path))
        });
        for group in siblings.chunk_by(|a, b| a.0 == b.0 && compare_names(&a.1, &b.1).is_eq()) {
            if progress.is_cancelled() {
                return Err(ExtractError::Cancelled.into());
            }
            if group.len() < 2 {
                continue;
            }
            for (scope, errors) in [
                (ExtractionScope::All, &mut invalid.combined),
                (ExtractionScope::Metadata, &mut invalid.metadata),
                (ExtractionScope::Filesystem, &mut invalid.filesystem),
            ] {
                let mut rows = group
                    .iter()
                    .map(|entry| entry.2)
                    .filter(|r| includes(scope, r));
                let Some(mut first) = rows.next() else {
                    continue;
                };
                for second in rows {
                    mark_collision(errors, first, second);
                    first = second;
                }
            }
        }
        Ok(invalid)
    }

    fn check_name(&mut self, row: &ContentPath) {
        let Some(mut error) = name_error(&row.path) else {
            return;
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
                self.metadata
                    .entry(root.into())
                    .or_insert_with(|| message.clone());
            }
            if row.scope != ExtractionScope::Metadata {
                self.filesystem.entry(root.into()).or_insert(message);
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

    fn check(&self, path: &str, scope: ExtractionScope) -> Result<()> {
        let error = match scope {
            ExtractionScope::Metadata => self.metadata.get(path),
            ExtractionScope::Filesystem => self.filesystem.get(path),
            ExtractionScope::All => self
                .metadata
                .get(path)
                .or_else(|| self.filesystem.get(path))
                .or_else(|| self.combined.get(path)),
        };
        match error {
            Some(message) => Err(message.to_string().into()),
            None => Ok(()),
        }
    }
}

fn mark_collision(
    errors: &mut HashMap<String, Arc<str>>,
    first: &ContentPath,
    second: &ContentPath,
) {
    let reason: Arc<str> = format!(
        "{} and {} resolve to the same File Explorer path",
        first.path, second.path
    )
    .into();
    // A case-distinct child can still be dragged on its own. Only a
    // selection containing both rows is ambiguous.
    let mut root = if first.path == second.path {
        &first.path
    } else {
        first.path.rsplit_once('/').map_or("", |(parent, _)| parent)
    };
    while !root.is_empty() {
        errors
            .entry(root.to_owned())
            .or_insert_with(|| reason.clone());
        root = root.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

fn compare_names(left: &[u16], right: &[u16]) -> Ordering {
    match unsafe { CompareStringOrdinal(left, right, true) } {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_GREATER_THAN => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

fn includes(scope: ExtractionScope, row: &ContentPath) -> bool {
    scope == ExtractionScope::All || row.scope == ExtractionScope::All || row.scope == scope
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
            .explorer_index
            .check(&self.contents.items[self.index].path, self.scope)
    }

    fn descendants(&self) -> Range<usize> {
        let rows = &self.contents.items;
        let row = &rows[self.index];
        if row.bytes.is_some() {
            return 0..0;
        }
        let prefix = format!("{}/", row.path);
        let first = rows.partition_point(|r| r.path < prefix);
        let len = rows[first..].partition_point(|r| r.path.starts_with(&prefix));
        first..first + len
    }

    pub(super) fn count(&self) -> usize {
        let range = self.descendants();
        let index = &self.contents.explorer_index;
        let in_range = |positions: &[usize]| {
            positions.partition_point(|&i| i < range.end)
                - positions.partition_point(|&i| i < range.start)
        };
        1 + match self.scope {
            ExtractionScope::All => range.len(),
            ExtractionScope::Filesystem => range.len() - in_range(&index.metadata_only),
            ExtractionScope::Metadata => in_range(&index.metadata_only) + in_range(&index.shared),
        }
    }

    pub(super) fn entries(&self) -> Vec<Entry> {
        let rows = &self.contents.items;
        let root = &rows[self.index];
        let start = root.path.rfind('/').map_or(0, |i| i + 1);
        std::iter::once(root)
            .chain(
                rows[self.descendants()]
                    .iter()
                    .filter(|r| includes(self.scope, r)),
            )
            .map(|row| Entry {
                name: row.path[start..].replace('/', "\\").into(),
                bytes: row.bytes,
            })
            .collect()
    }
}
