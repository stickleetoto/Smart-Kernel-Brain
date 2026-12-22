pub mod content;
mod delta;
pub mod live;
pub mod planner;
pub mod search;
mod trigram;
pub mod watcher;

pub use live::{LiveIndexError, ReloadReport, SharedGenerationEngine};
pub use planner::{AutoPlanKind, AutoSearchPlan, AutoSearchRequest, AutoSearchResponse};
pub use search::{
    FileMetadataV2, MetadataFilter, SearchHitV2, SearchMatchKind, SearchMode, SearchQuery,
    SearchResponse,
};
pub use watcher::{LiveWatcher, WatcherConfig, WatcherError, WatcherStatus};

use serde::{Deserialize, Serialize};
use skb::state::UsageState;
use skb::{FileIndex, ResolvedFile, SearchEngine};
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::sync::OnceLock;
use uuid::Uuid;

pub const INITIAL_GENERATION: u64 = 1;

/// Stable v2 reference to one file inside one specific index generation.
///
/// A bare numeric file_id is intentionally insufficient once live reload exists:
/// the same numeric id may point at a different file after an index rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileRef {
    pub session: Uuid,
    pub generation: u64,
    pub file_id: u32,
}

/// Lowest-overhead v2 locator result. It preserves the v1 hot-cache signal while
/// attaching the generation required for safe deferred path resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanFileRefV2 {
    pub reference: FileRef,
    pub hot_cache_hit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    ForeignSession,
    StaleReference {
        active_generation: u64,
        reference_generation: u64,
    },
    MissingFile {
        file_id: u32,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignSession => write!(f, "STALE_REFERENCE: different engine session"),
            Self::StaleReference {
                active_generation,
                reference_generation,
            } => write!(
                f,
                "STALE_REFERENCE: active generation is {active_generation}, reference generation is {reference_generation}"
            ),
            Self::MissingFile { file_id } => {
                write!(f, "missing file_id {file_id} in active generation")
            }
        }
    }
}

impl Error for ResolveError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadError {
    RootChanged {
        active_root: String,
        candidate_root: String,
    },
    GenerationChangedDuringBuild {
        expected_generation: u64,
        active_generation: u64,
    },
    GenerationExhausted,
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootChanged {
                active_root,
                candidate_root,
            } => write!(
                f,
                "candidate index root changed from {active_root:?} to {candidate_root:?}"
            ),
            Self::GenerationChangedDuringBuild {
                expected_generation,
                active_generation,
            } => write!(
                f,
                "candidate was built from generation {expected_generation}, but active generation is now {active_generation}"
            ),
            Self::GenerationExhausted => write!(f, "index generation counter exhausted"),
        }
    }
}

impl Error for ReloadError {}

/// v2 correctness wrapper around the frozen v1 locator core.
///
/// The v1 SearchEngine remains untouched. This wrapper owns the active generation
/// and converts v1 numeric ids into generation-aware references. Replacing the
/// index constructs the candidate engine first and only then swaps it into place.
pub struct GenerationEngine {
    session: Uuid,
    generation: u64,
    engine: SearchEngine,
    delta: delta::Delta,
    trigrams: OnceLock<Option<trigram::Trigrams>>,
    prefix_order: OnceLock<Vec<u32>>,
    state_path: PathBuf,
}

impl GenerationEngine {
    pub fn new(index: FileIndex, state: UsageState, state_path: PathBuf) -> Self {
        Self {
            session: Uuid::new_v4(),
            generation: INITIAL_GENERATION,
            delta: delta::Delta::default(),
            trigrams: OnceLock::new(),
            prefix_order: OnceLock::new(),
            engine: SearchEngine::new(index, state, state_path.clone()),
            state_path,
        }
    }

    pub fn session(&self) -> Uuid {
        self.session
    }

    fn file_ref(&self, file_id: u32) -> FileRef {
        FileRef {
            session: self.session,
            generation: self.generation,
            file_id,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Compact base only. Use search and resolve to include live changes.
    pub fn active_index(&self) -> &FileIndex {
        &self.engine.index
    }

    pub fn find_first_ref(&self, filename: &str) -> Option<LeanFileRefV2> {
        if let Some(hit) = self.engine.find_first_ref(filename) {
            if self.searchable(hit.file_id) {
                return Some(LeanFileRefV2 {
                    reference: self.file_ref(hit.file_id),
                    hot_cache_hit: hit.hot_cache_hit,
                });
            }
        }
        let id = self.exact_ids(filename).into_iter().next()?;
        Some(LeanFileRefV2 {
            reference: self.file_ref(id),
            hot_cache_hit: false,
        })
    }

    pub fn resolve(&self, reference: FileRef) -> Result<ResolvedFile, ResolveError> {
        if reference.session != self.session {
            return Err(ResolveError::ForeignSession);
        }
        if reference.generation != self.generation {
            return Err(ResolveError::StaleReference {
                active_generation: self.generation,
                reference_generation: reference.generation,
            });
        }

        self.resolve_visible(reference.file_id)
            .ok_or(ResolveError::MissingFile {
                file_id: reference.file_id,
            })
    }

    /// Resolve in input order. Each stale/missing reference is reported explicitly
    /// instead of being silently dropped.
    pub fn resolve_many(&self, references: &[FileRef]) -> Vec<Result<ResolvedFile, ResolveError>> {
        references
            .iter()
            .copied()
            .map(|reference| self.resolve(reference))
            .collect()
    }

    /// Validate and activate a fully-built candidate index.
    ///
    /// The candidate must represent the same root. Generation advances only after
    /// all validation and candidate SearchEngine construction have succeeded.
    pub fn replace_index(&mut self, candidate: FileIndex) -> Result<u64, ReloadError> {
        if candidate.root != self.engine.index.root {
            return Err(ReloadError::RootChanged {
                active_root: self.engine.index.root.clone(),
                candidate_root: candidate.root,
            });
        }

        let next_generation = self
            .generation
            .checked_add(1)
            .ok_or(ReloadError::GenerationExhausted)?;

        let replacement = SearchEngine::new(
            candidate,
            self.engine.state.clone(),
            self.state_path.clone(),
        );

        self.engine = replacement;
        self.delta = delta::Delta::default();
        self.trigrams = OnceLock::new();
        self.prefix_order = OnceLock::new();
        self.generation = next_generation;
        Ok(self.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with(count: usize, suffix: &str) -> GenerationEngine {
        let index = FileIndex::synthetic(count);
        let state_path = std::env::temp_dir().join(format!("skb-v2-generation-{suffix}.json"));
        GenerationEngine::new(index, UsageState::default(), state_path)
    }

    #[test]
    fn references_do_not_survive_engine_restart() {
        let first = engine_with(32, "restart");
        let next = engine_with(32, "restart");
        let old = first.find_first_ref("file_00000007.dat").unwrap().reference;
        let encoded = serde_json::to_string(&old).unwrap();
        let decoded: FileRef = serde_json::from_str(&encoded).unwrap();
        assert_eq!(old, decoded);
        assert_eq!(old.generation, next.generation());
        assert_eq!(next.resolve(old).unwrap_err(), ResolveError::ForeignSession);
        assert!(serde_json::from_str::<FileRef>(r#"{"generation":1,"file_id":7}"#).is_err());

        for query in [
            SearchQuery::exact("file_00000007.dat"),
            SearchQuery::prefix("file_"),
            SearchQuery::fuzzy("file 00000007"),
        ] {
            let hit = first.search(&query).hits[0].reference;
            assert!(first.resolve(hit).is_ok());
            assert_eq!(next.resolve(hit).unwrap_err(), ResolveError::ForeignSession);
        }
    }

    #[test]
    fn same_generation_reference_resolves() {
        let engine = engine_with(32, "same-generation");
        let hit = engine.find_first_ref("FILE_00000007.DAT").unwrap();

        assert_eq!(hit.reference.generation, INITIAL_GENERATION);
        assert_eq!(hit.reference.file_id, 7);

        let resolved = engine.resolve(hit.reference).unwrap();
        assert_eq!(resolved.file_id, 7);
        assert_eq!(resolved.name, "file_00000007.dat");
    }

    #[test]
    fn old_reference_becomes_stale_after_successful_reload() {
        let mut engine = engine_with(32, "stale-after-reload");
        let old = engine
            .find_first_ref("FILE_00000007.DAT")
            .unwrap()
            .reference;

        let next = engine.replace_index(FileIndex::synthetic(64)).unwrap();
        assert_eq!(next, INITIAL_GENERATION + 1);

        let error = engine.resolve(old).unwrap_err();
        assert_eq!(
            error,
            ResolveError::StaleReference {
                active_generation: INITIAL_GENERATION + 1,
                reference_generation: INITIAL_GENERATION,
            }
        );
    }

    #[test]
    fn stale_reference_never_resolves_reused_numeric_id() {
        let mut engine = engine_with(32, "reused-id");
        let old = engine
            .find_first_ref("FILE_00000007.DAT")
            .unwrap()
            .reference;

        let next = engine.replace_index(FileIndex::synthetic(8)).unwrap();
        assert_eq!(next, INITIAL_GENERATION + 1);

        assert_eq!(
            engine.resolve(old).unwrap_err(),
            ResolveError::StaleReference {
                active_generation: INITIAL_GENERATION + 1,
                reference_generation: INITIAL_GENERATION,
            }
        );
    }

    #[test]
    fn rejected_candidate_leaves_generation_and_index_untouched() {
        let mut engine = engine_with(32, "rejected-candidate");
        let before_generation = engine.generation();
        let before_root = engine.active_index().root.clone();

        let mut candidate = FileIndex::synthetic(64);
        candidate.root.push_str("-different-root");
        let error = engine.replace_index(candidate).unwrap_err();

        assert!(matches!(error, ReloadError::RootChanged { .. }));
        assert_eq!(engine.generation(), before_generation);
        assert_eq!(engine.active_index().root, before_root);
    }

    #[test]
    fn batch_resolution_preserves_errors_in_input_order() {
        let mut engine = engine_with(32, "batch");
        let current = engine
            .find_first_ref("FILE_00000007.DAT")
            .unwrap()
            .reference;
        let stale = current;
        engine.replace_index(FileIndex::synthetic(64)).unwrap();
        let fresh = engine
            .find_first_ref("FILE_00000007.DAT")
            .unwrap()
            .reference;

        let results = engine.resolve_many(&[stale, fresh]);
        assert!(matches!(
            &results[0],
            Err(ResolveError::StaleReference { .. })
        ));
        assert!(results[1].is_ok());
    }
}
