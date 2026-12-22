//! A small overlay keeps v1 file IDs stable until the next full scan.
use crate::{GenerationEngine, ReloadError};
use skb::hash::filename_eq;
use skb::ResolvedFile;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

const MAX_DELTA: usize = 4096;

// Match complete components below the workspace, never the root's own name.
pub(crate) fn excluded(relative: &Path) -> bool {
    relative.iter().any(|part| {
        [
            ".git",
            "node_modules",
            "target",
            "dist",
            "__pycache__",
            ".venv",
        ]
        .iter()
        .any(|name| part.eq_ignore_ascii_case(std::ffi::OsStr::new(name)))
    })
}

#[derive(Default)]
pub(crate) struct Delta {
    added: Vec<ResolvedFile>,
    removed: HashSet<u32>,
    // One byte per immutable base path. A full replacement drops the cache.
    inclusion: OnceLock<Vec<AtomicU8>>,
}

impl GenerationEngine {
    pub(crate) fn added_ids(&self) -> std::ops::Range<u32> {
        let start = self.active_index().entry_count() as u32;
        start..start + self.delta.added.len() as u32
    }

    pub(crate) fn visible(&self, id: u32) -> bool {
        !self.delta.removed.contains(&id)
    }

    pub(crate) fn name(&self, id: u32) -> &str {
        let base = self.active_index();
        if (id as usize) < base.entry_count() {
            base.entry_name(id)
        } else {
            &self.delta.added[id as usize - base.entry_count()].name
        }
    }

    pub(crate) fn path(&self, id: u32) -> String {
        let base = self.active_index();
        if (id as usize) < base.entry_count() {
            base.entry_path(id)
        } else {
            self.delta.added[id as usize - base.entry_count()]
                .path
                .clone()
        }
    }

    pub(crate) fn searchable(&self, id: u32) -> bool {
        if !self.visible(id) {
            return false;
        }
        let base = self.active_index();
        let init = || (0..base.entry_count()).map(|_| AtomicU8::new(0)).collect();
        let flags = self.delta.inclusion.get_or_init(init);
        let Some(flag) = flags.get(id as usize) else {
            // Added paths are filtered before insertion.
            return true;
        };
        // Concurrent readers can independently compute the same immutable
        // answer. The flag publishes no other state.
        match flag.load(Ordering::Relaxed) {
            0 => {
                let hidden = Path::new(&base.entry_path(id))
                    .strip_prefix(&base.root)
                    .is_ok_and(excluded);
                flag.store(if hidden { 2 } else { 1 }, Ordering::Relaxed);
                !hidden
            }
            value => value == 1,
        }
    }

    pub(crate) fn exact_ids(&self, term: &str) -> Vec<u32> {
        let mut ids = self.active_index().exact_candidates(term);
        ids.extend(
            self.added_ids()
                .filter(|&id| filename_eq(self.name(id), term)),
        );
        ids.retain(|&id| self.searchable(id));
        ids
    }

    pub(crate) fn resolve_visible(&self, id: u32) -> Option<ResolvedFile> {
        if id >= self.added_ids().end || !self.searchable(id) {
            return None;
        }
        Some(ResolvedFile {
            file_id: id,
            name: self.name(id).to_owned(),
            path: self.path(id),
        })
    }

    // Validate the entire batch before publication. None asks the watcher to
    // reconcile the full root (directories, unknown deletions, links or overflow).
    pub(crate) fn apply_paths(&mut self, paths: &[PathBuf]) -> Result<Option<u64>, ReloadError> {
        let base = self.active_index();
        let root = Path::new(&base.root);
        let size = self.delta.added.len() + self.delta.removed.len();
        if paths.is_empty()
            || size + paths.len() > MAX_DELTA
            || base.entry_count() + MAX_DELTA > u32::MAX as usize
        {
            return Ok(None);
        }
        let mut inserts = Vec::new();
        let mut deletes = Vec::new();
        for path in paths.iter().collect::<HashSet<_>>() {
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                return Ok(None);
            };
            if !path.starts_with(root) || path.to_str().is_none() || path == root {
                return Ok(None);
            }
            if path.strip_prefix(root).is_ok_and(excluded) {
                continue;
            }
            let existing = self
                .exact_ids(name)
                .into_iter()
                .find(|&id| Path::new(&self.path(id)) == path);
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_file() && path.canonicalize().as_ref().ok() == Some(path) => {
                    if existing.is_none() {
                        inserts.push((name.to_owned(), path.to_string_lossy().into_owned()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let Some(id) = existing else {
                        return Ok(None);
                    };
                    deletes.push(id);
                }
                _ => return Ok(None),
            }
        }
        if inserts.is_empty() && deletes.is_empty() {
            return Ok(Some(self.generation()));
        }
        let next = self
            .generation()
            .checked_add(1)
            .ok_or(ReloadError::GenerationExhausted)?;
        inserts.sort_unstable();
        self.delta.removed.extend(deletes);
        for (name, path) in inserts {
            self.delta.added.push(ResolvedFile {
                file_id: self.added_ids().end,
                name,
                path,
            });
        }
        self.generation = next;
        Ok(Some(next))
    }
}
