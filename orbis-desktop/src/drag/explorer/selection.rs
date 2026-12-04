use crate::operations::{ContentListing, ContentPath, Result};
use orbis_cli::{ExtractError, ExtractProgress, ExtractionScope, extract::extraction_path_key};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    io,
    ops::{Bound, Range},
    sync::Arc,
};
use virtual_file_transfer::{FactorySource, SourceReader, VirtualFile};
use windows::Win32::Globalization::{CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal};

// Build this on the browse worker. Starting a drag and probing its formats only
// need lookups in the immutable package listing.
#[derive(Default, Debug)]
pub(crate) struct ExplorerIndex {
    combined: InvalidRoots,
    metadata_only: Vec<usize>,
    shared: Vec<usize>,
    metadata: InvalidRoots,
    filesystem: InvalidRoots,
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
            invalid.record_collisions(group.iter().map(|entry| entry.2));
        }
        drop(siblings);
        // For ASCII paths, ordinal comparison already covers every lowercase
        // collision. Unicode lowercase can expand a character or change its form.
        if rows
            .iter()
            .any(|row| row.bytes.is_some() && !row.path.is_ascii())
        {
            let mut files: Vec<_> = rows
                .iter()
                .filter(|row| row.bytes.is_some())
                .map(|row| (extraction_path_key(&row.path), row))
                .collect();
            files.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
            for group in files.chunk_by(|a, b| a.0 == b.0) {
                if progress.is_cancelled() {
                    return Err(ExtractError::Cancelled.into());
                }
                invalid.record_collisions(group.iter().map(|entry| entry.1));
            }
        }
        Ok(invalid)
    }

    fn record_collisions<'a>(
        &mut self,
        group: impl ExactSizeIterator<Item = &'a ContentPath> + Clone,
    ) {
        if group.len() < 2 {
            return;
        }
        for (scope, errors) in [
            (ExtractionScope::All, &mut self.combined),
            (ExtractionScope::Metadata, &mut self.metadata),
            (ExtractionScope::Filesystem, &mut self.filesystem),
        ] {
            let mut rows = group.clone().filter(|row| includes(scope, row));
            if let Some(mut first) = rows.next() {
                for second in rows {
                    mark_collision(errors, first, second);
                    first = second;
                }
            }
        }
    }

    fn check_name(&mut self, row: &ContentPath) {
        let Some((root, reason)) = invalid_root(row) else {
            return;
        };
        let message: Arc<str> =
            format!("Cannot drag {} to File Explorer: {reason}", row.path).into();
        if row.scope != ExtractionScope::Filesystem {
            self.metadata.insert(root, &message);
        }
        if row.scope != ExtractionScope::Metadata {
            self.filesystem.insert(root, &message);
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

fn mark_collision(errors: &mut InvalidRoots, first: &ContentPath, second: &ContentPath) {
    let reason: Arc<str> = format!(
        "{} and {} resolve to the same File Explorer path",
        first.path, second.path
    )
    .into();
    // A case-distinct child can still be dragged on its own. Only a
    // selection containing both rows is ambiguous.
    let root = if first.path == second.path {
        &first.path
    } else {
        // Lowercase-equivalent files can have differently spelled parents.
        let common = first
            .path
            .bytes()
            .zip(second.path.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        first.path.as_bytes()[..common]
            .iter()
            .rposition(|&b| b == b'/')
            .map_or("", |slash| &first.path[..slash])
    };
    if !root.is_empty() {
        errors.insert(root, &reason);
    }
}

// An invalid selection also invalidates every selection containing it. Store the
// deepest invalid root once and search the sorted keys for a descendant at drag time.
#[derive(Debug, Default)]
struct InvalidRoots(BTreeMap<String, Arc<str>>);

impl InvalidRoots {
    fn insert(&mut self, root: &str, message: &Arc<str>) {
        self.0
            .entry(root.to_owned())
            .or_insert_with(|| message.clone());
    }

    fn get(&self, path: &str) -> Option<&Arc<str>> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(path).or_else(|| {
            let prefix = format!("{path}/");
            let (root, message) = self
                .0
                .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
                .next()?;
            root.starts_with(&prefix).then_some(message)
        })
    }
}

fn invalid_root(row: &ContentPath) -> Option<(&str, String)> {
    let mut suffix_units = 0;
    let mut end = row.path.len();
    let mut invalid = None;
    for component in row.path.rsplit('/') {
        let units = component.encode_utf16().count();
        let component_error = if units > 255 {
            Some("a filename component exceeds 255 UTF-16 units".to_owned())
        } else {
            name_error(component).map(|error| error.to_string())
        };
        suffix_units += units;
        if let Some(reason) = component_error {
            // A file also needs all of its original staging ancestors.
            if row.bytes.is_some() {
                return Some((&row.path, reason));
            }
            if invalid.is_none() {
                invalid = Some((&row.path[..end], reason));
            }
        } else if suffix_units > 259 && invalid.is_none() {
            invalid = Some((
                &row.path[..end],
                "the virtual path exceeds 259 UTF-16 units".into(),
            ));
        }
        end = end.saturating_sub(component.len() + 1);
        suffix_units += 1; // separator before the next component
    }
    invalid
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
    pub(in crate::drag) listing: Arc<ContentListing>,
    pub(in crate::drag) index: usize,
    pub(in crate::drag) scope: ExtractionScope,
}

impl Selection {
    pub(super) fn validate(&self) -> Result<()> {
        self.listing
            .explorer_index
            .check(&self.listing.items[self.index].path, self.scope)
    }

    fn descendants(&self) -> Range<usize> {
        let rows = &self.listing.items;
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
        let index = &self.listing.explorer_index;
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

    pub(super) fn entries(&self) -> impl Iterator<Item = (&str, Option<u64>)> {
        let rows = &self.listing.items;
        let root = &rows[self.index];
        let start = root.path.rfind('/').map_or(0, |i| i + 1);
        std::iter::once(root)
            .chain(
                rows[self.descendants()]
                    .iter()
                    .filter(|r| includes(self.scope, r)),
            )
            .map(move |row| (&row.path[start..], row.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbis_cli::SilentProgress;

    #[test]
    fn component_lengths_are_measured_in_utf16_units_for_files_and_folders() {
        let limit = format!("{}a", "😀".repeat(127));
        let over = format!("{limit}a");
        for bytes in [None, Some(1)] {
            let row = |path: String| ContentPath {
                path,
                bytes,
                scope: ExtractionScope::Filesystem,
            };
            assert!(invalid_root(&row(limit.clone())).is_none());
            assert!(invalid_root(&row(over.clone())).unwrap().1.contains("255"));
            let path = format!("{over}/empty");
            let selected = row(path.clone());
            let (root, _) = invalid_root(&selected).unwrap();
            assert_eq!(root, if bytes.is_some() { &path } else { &over });
        }
    }

    #[test]
    fn lowercase_collisions_block_only_selections_extracting_both_files() {
        use ExtractionScope::{All, Filesystem, Metadata};
        let rows = [
            ("pack/İ.bin", Filesystem),
            ("pack/i\u{307}.bin", Filesystem),
            ("layers/İ.bin", Metadata),
            ("layers/i\u{307}.bin", Filesystem),
            ("tree/İ/data/file", Filesystem),
            ("tree/i\u{307}/data/file", Filesystem),
        ]
        .map(|(path, scope)| ContentPath {
            path: path.into(),
            bytes: Some(1),
            scope,
        });
        let index = ExplorerIndex::index(&rows, &SilentProgress).unwrap();
        for (path, scope) in [("pack", Filesystem), ("layers", All), ("tree", All)] {
            assert!(index.check(path, scope).is_err());
        }
        for (path, scope) in [
            ("pack/İ.bin", Filesystem),
            ("pack/i\u{307}.bin", Filesystem),
            ("layers", Metadata),
            ("layers", Filesystem),
            ("tree/İ", All),
            ("tree/i\u{307}", All),
        ] {
            index.check(path, scope).unwrap();
        }
    }

    #[test]
    fn deep_path_records_one_error_at_the_descriptor_length_boundary() {
        let path = vec!["a"; 500].join("/");
        let rows = [ContentPath {
            path,
            bytes: Some(0),
            scope: ExtractionScope::Filesystem,
        }];
        let index = ExplorerIndex::index(&rows, &SilentProgress).unwrap();
        assert_eq!(index.filesystem.0.len(), 1);
        // 130 single-unit names and 129 separators exactly fill the descriptor.
        let first_valid = vec!["a"; 371].join("/");
        let last_invalid = first_valid.strip_suffix("/a").unwrap();
        assert!(index.check(last_invalid, ExtractionScope::All).is_err());
        assert!(index.check(&first_valid, ExtractionScope::All).is_ok());
        assert!(index.check("a", ExtractionScope::All).is_err());
        assert!(index.check("aa", ExtractionScope::All).is_ok());
    }
}
