use crate::{FileRef, GenerationEngine};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use skb::FileIndex;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

const DEFAULT_LIMIT: usize = 32;
const MAX_LIMIT: usize = 4096;
const FUZZY_MIN_SCORE: u16 = 700;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Exact,
    Prefix,
    Fuzzy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchKind {
    Exact,
    Prefix,
    Substring,
    Fuzzy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MetadataFilter {
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
    pub modified_after_unix_secs: Option<u64>,
    pub modified_before_unix_secs: Option<u64>,
}

impl MetadataFilter {
    pub fn is_active(&self) -> bool {
        self.min_size_bytes.is_some()
            || self.max_size_bytes.is_some()
            || self.modified_after_unix_secs.is_some()
            || self.modified_before_unix_secs.is_some()
    }

    fn matches(&self, metadata: &FileMetadataV2) -> bool {
        if let Some(minimum) = self.min_size_bytes {
            if metadata.size_bytes < minimum {
                return false;
            }
        }
        if let Some(maximum) = self.max_size_bytes {
            if metadata.size_bytes > maximum {
                return false;
            }
        }
        if let Some(after) = self.modified_after_unix_secs {
            if !metadata
                .modified_unix_secs
                .map(|modified| modified > after)
                .unwrap_or(false)
            {
                return false;
            }
        }
        if let Some(before) = self.modified_before_unix_secs {
            if !metadata
                .modified_unix_secs
                .map(|modified| modified < before)
                .unwrap_or(false)
            {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMetadataV2 {
    pub size_bytes: u64,
    pub modified_unix_secs: Option<u64>,
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub term: String,
    pub mode: SearchMode,
    #[serde(default)]
    pub extensions: Vec<String>,
    pub path_contains: Option<String>,
    pub scope: Option<String>,
    #[serde(default)]
    pub metadata: MetadataFilter,
    #[serde(default)]
    pub include_metadata: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

impl SearchQuery {
    pub fn exact(term: impl Into<String>) -> Self {
        Self::new(term, SearchMode::Exact)
    }

    pub fn prefix(term: impl Into<String>) -> Self {
        Self::new(term, SearchMode::Prefix)
    }

    pub fn fuzzy(term: impl Into<String>) -> Self {
        Self::new(term, SearchMode::Fuzzy)
    }

    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_LIMIT)
    }

    fn new(term: impl Into<String>, mode: SearchMode) -> Self {
        Self {
            term: term.into(),
            mode,
            extensions: Vec::new(),
            path_contains: None,
            scope: None,
            metadata: MetadataFilter::default(),
            include_metadata: false,
            limit: DEFAULT_LIMIT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHitV2 {
    pub reference: FileRef,
    pub name: String,
    pub path: String,
    pub score: u16,
    pub match_kind: SearchMatchKind,
    pub metadata: Option<FileMetadataV2>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub generation: u64,
    pub hits: Vec<SearchHitV2>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RankedCandidate {
    score: u16,
    file_id: u32,
    match_kind: SearchMatchKind,
}

impl Ord for RankedCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.file_id.cmp(&self.file_id))
    }
}

impl PartialOrd for RankedCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl GenerationEngine {
    // IDs only: no second permanent copy of the filename pool. The first
    // prefix search in each generation pays for sorting, exact hits never do.
    fn prefix_order(&self) -> &[u32] {
        self.prefix_order.get_or_init(|| {
            let index = self.active_index();
            let mut ids: Vec<u32> = (0..index.entry_count() as u32).collect();
            ids.sort_unstable_by(|&a, &b| folded_cmp(index.entry_name(a), index.entry_name(b)));
            ids
        })
    }

    // Complete sparse auto-prefix results without scoring edit distance for
    // the whole workspace. Explicit prefix searches keep their strict meaning.
    pub(crate) fn fill_substrings(&self, query: &SearchQuery, result: &mut SearchResponse) {
        let term = query.term.to_lowercase();
        if term.chars().count() < 3 {
            return;
        }
        let base = self.active_index();
        let postings = (normalize_fuzzy_text(&term) == term)
            .then(|| {
                self.trigrams
                    .get_or_init(|| crate::trigram::Trigrams::build(base))
            })
            .and_then(Option::as_ref)
            .and_then(|index| index.rarest(&term));
        let extensions = normalize_extensions(&query.extensions);
        let path = query.path_contains.as_deref().map(normalize_path_text);
        let scope = query.scope.as_deref().map(normalize_scope_text);
        let mut consider = |id| {
            if !self.visible(id) {
                return false;
            }
            let name = self.name(id).to_lowercase();
            if name.starts_with(&term) || !name.contains(&term) {
                return false;
            }
            if !candidate_matches(
                self,
                id,
                &extensions,
                path.as_deref(),
                scope.as_deref(),
                &query.metadata,
            ) {
                return false;
            }
            if result.hits.len() == query.effective_limit() {
                result.truncated = true;
                return true;
            }
            result.hits.push(materialize_hit(
                self,
                id,
                899,
                SearchMatchKind::Substring,
                query.include_metadata,
            ));
            false
        };
        if let Some(ids) = postings {
            ids.iter()
                .copied()
                .chain(self.added_ids())
                .any(&mut consider);
        } else {
            (0..self.added_ids().end).any(consider);
        }
    }

    pub fn search(&self, query: &SearchQuery) -> SearchResponse {
        search_index(self, query)
    }
}

fn folded_cmp(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        left.bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
    } else {
        left.to_lowercase().cmp(&right.to_lowercase())
    }
}

fn default_limit() -> usize {
    DEFAULT_LIMIT
}

fn search_index(engine: &GenerationEngine, query: &SearchQuery) -> SearchResponse {
    let limit = query.effective_limit();
    if query.term.trim().is_empty() {
        return SearchResponse {
            generation: engine.generation(),
            hits: Vec::new(),
            truncated: false,
        };
    }

    let extension_filters = normalize_extensions(&query.extensions);
    let path_filter = query.path_contains.as_deref().map(normalize_path_text);
    let scope_filter = query.scope.as_deref().map(normalize_scope_text);
    let term_folded = query.term.to_lowercase();

    match query.mode {
        SearchMode::Exact => search_exact(
            engine,
            query,
            limit,
            &extension_filters,
            path_filter.as_deref(),
            scope_filter.as_deref(),
        ),
        SearchMode::Prefix => search_prefix(
            engine,
            &term_folded,
            limit,
            &extension_filters,
            path_filter.as_deref(),
            scope_filter.as_deref(),
            &query.metadata,
            query.include_metadata,
        ),
        SearchMode::Fuzzy => search_fuzzy(
            engine,
            &query.term,
            limit,
            &extension_filters,
            path_filter.as_deref(),
            scope_filter.as_deref(),
            &query.metadata,
            query.include_metadata,
        ),
    }
}

fn search_exact(
    engine: &GenerationEngine,
    query: &SearchQuery,
    limit: usize,
    extension_filters: &[String],
    path_filter: Option<&str>,
    scope_filter: Option<&str>,
) -> SearchResponse {
    let mut hits = Vec::with_capacity(limit.min(64));
    let mut truncated = false;

    for file_id in engine.exact_ids(&query.term) {
        if !candidate_matches(
            engine,
            file_id,
            extension_filters,
            path_filter,
            scope_filter,
            &query.metadata,
        ) {
            continue;
        }
        if hits.len() == limit {
            truncated = true;
            break;
        }
        hits.push(materialize_hit(
            engine,
            file_id,
            1000,
            SearchMatchKind::Exact,
            query.include_metadata,
        ));
    }

    SearchResponse {
        generation: engine.generation(),
        hits,
        truncated,
    }
}

#[allow(clippy::too_many_arguments)]
fn search_prefix(
    engine: &GenerationEngine,
    term_folded: &str,
    limit: usize,
    extension_filters: &[String],
    path_filter: Option<&str>,
    scope_filter: Option<&str>,
    metadata_filter: &MetadataFilter,
    include_metadata: bool,
) -> SearchResponse {
    let index = engine.active_index();
    let mut ranked = BinaryHeap::with_capacity(limit.saturating_add(1));
    let mut matching = 0usize;

    let order = engine.prefix_order();
    let start =
        order.partition_point(|&id| index.entry_name(id).to_lowercase().as_str() < term_folded);
    let matches = order[start..]
        .iter()
        .copied()
        .take_while(|&id| index.entry_name(id).to_lowercase().starts_with(term_folded));
    for file_id in matches.chain(engine.added_ids()) {
        if !engine.visible(file_id) {
            continue;
        }
        let name_folded = engine.name(file_id).to_lowercase();
        if !name_folded.starts_with(term_folded) {
            continue;
        }
        if !candidate_matches(
            engine,
            file_id,
            extension_filters,
            path_filter,
            scope_filter,
            metadata_filter,
        ) {
            continue;
        }

        matching = matching.saturating_add(1);
        let score = prefix_score(term_folded, &name_folded);
        push_ranked(
            &mut ranked,
            limit,
            RankedCandidate {
                score,
                file_id,
                match_kind: SearchMatchKind::Prefix,
            },
        );
    }

    finalize_ranked(engine, ranked, matching > limit, include_metadata)
}

#[allow(clippy::too_many_arguments)]
fn search_fuzzy(
    engine: &GenerationEngine,
    term: &str,
    limit: usize,
    extension_filters: &[String],
    path_filter: Option<&str>,
    scope_filter: Option<&str>,
    metadata_filter: &MetadataFilter,
    include_metadata: bool,
) -> SearchResponse {
    let query_normalized = normalize_fuzzy_text(term);
    if query_normalized.is_empty() {
        return SearchResponse {
            generation: engine.generation(),
            hits: Vec::new(),
            truncated: false,
        };
    }

    let mut ranked = BinaryHeap::with_capacity(limit.saturating_add(1));
    let mut matching = 0usize;

    let prepared = FuzzyTerm::new(&query_normalized);
    let base = engine.active_index();
    let shortlist = if query_normalized.len() >= 3 && prepared.folded == query_normalized {
        engine
            .trigrams
            .get_or_init(|| crate::trigram::Trigrams::build(base))
            .as_ref()
            .and_then(|index| index.rarest(&query_normalized))
            .filter(|ids| !ids.is_empty() && ids.len() < base.entry_count() / 2)
    } else {
        None
    };

    // Substrings score at least 925. All token/edit-only matches score at
    // most 920. Every substring contains the rarest normalized trigram.
    // Include live additions independently of the frozen base postings.
    let mut strong = 0usize;
    let mut remaining = shortlist.unwrap_or_default().iter().copied().peekable();
    let tail = (0..base.entry_count() as u32).filter(|&id| {
        if remaining.peek() == Some(&id) {
            remaining.next();
            false
        } else {
            true
        }
    });
    let first = shortlist.unwrap_or_default().iter().copied();
    let priority = first.chain(engine.added_ids());
    let boundary = shortlist.unwrap_or_default().len() + engine.added_ids().len();
    for (position, file_id) in priority.chain(tail).enumerate() {
        // An extra verified hit also proves truncation. Otherwise we must
        // check the remaining IDs, including names with no shared trigram.
        if position == boundary && strong > limit {
            break;
        }
        if !engine.visible(file_id) {
            continue;
        }
        let Some((score, match_kind)) = fuzzy_score(&prepared, engine.name(file_id)) else {
            continue;
        };
        if score < FUZZY_MIN_SCORE {
            continue;
        }
        if !candidate_matches(
            engine,
            file_id,
            extension_filters,
            path_filter,
            scope_filter,
            metadata_filter,
        ) {
            continue;
        }

        strong += usize::from(score > 920);
        matching = matching.saturating_add(1);
        push_ranked(
            &mut ranked,
            limit,
            RankedCandidate {
                score,
                file_id,
                match_kind,
            },
        );
    }

    finalize_ranked(engine, ranked, matching > limit, include_metadata)
}

fn push_ranked(
    heap: &mut BinaryHeap<Reverse<RankedCandidate>>,
    limit: usize,
    candidate: RankedCandidate,
) {
    heap.push(Reverse(candidate));
    if heap.len() > limit {
        let _ = heap.pop();
    }
}

fn finalize_ranked(
    engine: &GenerationEngine,
    heap: BinaryHeap<Reverse<RankedCandidate>>,
    truncated: bool,
    include_metadata: bool,
) -> SearchResponse {
    let mut candidates: Vec<RankedCandidate> = heap.into_iter().map(|item| item.0).collect();
    candidates.sort_unstable_by(|left, right| right.cmp(left));
    let hits = candidates
        .into_iter()
        .map(|candidate| {
            materialize_hit(
                engine,
                candidate.file_id,
                candidate.score,
                candidate.match_kind,
                include_metadata,
            )
        })
        .collect();

    SearchResponse {
        generation: engine.generation(),
        hits,
        truncated,
    }
}

fn candidate_matches(
    engine: &GenerationEngine,
    file_id: u32,
    extensions: &[String],
    path_contains: Option<&str>,
    scope: Option<&str>,
    metadata_filter: &MetadataFilter,
) -> bool {
    let name = engine.name(file_id);
    if !extensions.is_empty() && !matches_extension(name, extensions) {
        return false;
    }

    if !engine.searchable(file_id) {
        return false;
    }
    if path_contains.is_none() && scope.is_none() && !metadata_filter.is_active() {
        return true;
    }

    let path = engine.path(file_id);
    let normalized_path = normalize_path_text(&path);

    if let Some(needle) = path_contains {
        if !normalized_path.contains(needle) {
            return false;
        }
    }

    if let Some(scope) = scope {
        let relative = relative_normalized_path(&engine.active_index().root, &path);
        if !path_is_in_scope(&relative, scope) {
            return false;
        }
    }

    if metadata_filter.is_active() {
        let Some(metadata) = read_file_metadata(&path) else {
            return false;
        };
        if !metadata_filter.matches(&metadata) {
            return false;
        }
    }

    true
}

fn materialize_hit(
    engine: &GenerationEngine,
    file_id: u32,
    score: u16,
    match_kind: SearchMatchKind,
    include_metadata: bool,
) -> SearchHitV2 {
    let path = engine.path(file_id);
    let metadata = if include_metadata {
        read_file_metadata(&path)
    } else {
        None
    };

    SearchHitV2 {
        reference: engine.file_ref(file_id),
        name: engine.name(file_id).to_owned(),
        path,
        score,
        match_kind,
        metadata,
    }
}

fn read_file_metadata(path: &str) -> Option<FileMetadataV2> {
    let metadata = fs::metadata(path).ok()?;
    let modified_unix_secs = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs());

    Some(FileMetadataV2 {
        size_bytes: metadata.len(),
        modified_unix_secs,
        readonly: metadata.permissions().readonly(),
    })
}

fn prefix_score(term: &str, name: &str) -> u16 {
    let extra = name.chars().count().saturating_sub(term.chars().count());
    950u16.saturating_sub(extra.min(50) as u16)
}

struct FuzzyTerm<'a> {
    normalized: &'a str,
    folded: String,
    compact: String,
    tokens: Vec<&'a str>,
}

impl<'a> FuzzyTerm<'a> {
    fn new(normalized: &'a str) -> Self {
        Self {
            normalized,
            folded: normalized.to_lowercase(),
            compact: normalized.replace(' ', ""),
            tokens: normalized.split_whitespace().collect(),
        }
    }
}

fn fuzzy_score(query: &FuzzyTerm<'_>, name: &str) -> Option<(u16, SearchMatchKind)> {
    let name_folded = name.to_lowercase();
    let query_normalized = query.normalized;
    let query_folded = query.folded.as_str();

    if name_folded == query_folded {
        return Some((1000, SearchMatchKind::Exact));
    }
    if name_folded.starts_with(query_folded) {
        return Some((970, SearchMatchKind::Prefix));
    }
    if name_folded.contains(query_folded) {
        return Some((930, SearchMatchKind::Substring));
    }

    let name_normalized = normalize_fuzzy_text(&name_folded);
    if name_normalized == query_normalized {
        return Some((995, SearchMatchKind::Exact));
    }
    if name_normalized.starts_with(query_normalized) {
        return Some((965, SearchMatchKind::Prefix));
    }
    if name_normalized.contains(query_normalized) {
        return Some((925, SearchMatchKind::Substring));
    }

    if name_normalized.is_empty() || query.tokens.is_empty() {
        return None;
    }

    let mut token_total = 0u32;
    for query_token in &query.tokens {
        let best = name_normalized
            .split(' ')
            .map(|name_token| token_similarity(query_token, name_token))
            .max()
            .unwrap_or(0);
        let required = if query_token.chars().count() <= 2 {
            90
        } else {
            55
        };
        if best < required {
            return None;
        }
        token_total = token_total.saturating_add(best as u32);
    }

    let token_average = (token_total / query.tokens.len() as u32) as u16;
    let token_score = 520u16.saturating_add(token_average.saturating_mul(4));

    // The whole-name contribution is capped at 480 + 100 * 4.
    if token_score >= 880 {
        return Some((token_score.min(920), SearchMatchKind::Fuzzy));
    }
    let name_compact = name_normalized.replace(' ', "");
    let whole_similarity = similarity_percent(&query.compact, &name_compact) as u16;
    let whole_score = 480u16.saturating_add(whole_similarity.saturating_mul(4));

    Some((
        token_score.max(whole_score).min(920),
        SearchMatchKind::Fuzzy,
    ))
}

fn token_similarity(query: &str, candidate: &str) -> u8 {
    if query == candidate {
        return 100;
    }
    if candidate.starts_with(query) {
        return 94;
    }
    if query.starts_with(candidate) && candidate.chars().count() >= 3 {
        return 88;
    }
    if query.chars().count() >= 3 && candidate.contains(query) {
        return 86;
    }
    // Even a perfect match of the shorter string cannot clear the minimum
    // token threshold when the length gap alone rules it out.
    let a = query.chars().count();
    let b = candidate.chars().count();
    if a.min(b) * 100 < a.max(b) * 55 {
        return 0;
    }
    similarity_percent(query, candidate)
}

fn similarity_percent(left: &str, right: &str) -> u8 {
    if left.is_ascii() && right.is_ascii() && left.len().max(right.len()) <= 64 {
        return short_ascii_similarity(left.as_bytes(), right.as_bytes());
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let longest = left_chars.len().max(right_chars.len());
    if longest == 0 {
        return 100;
    }

    let distance = levenshtein_chars(&left_chars, &right_chars);
    (((longest.saturating_sub(distance)) * 100) / longest) as u8
}

// One stack row for short ASCII tokens. Unicode uses scalar values below.
fn short_ascii_similarity(left: &[u8], right: &[u8]) -> u8 {
    let longest = left.len().max(right.len());
    if longest == 0 {
        return 100;
    }
    let mut row = [0u8; 65];
    for (j, cell) in row.iter_mut().take(right.len() + 1).enumerate() {
        *cell = j as u8;
    }
    for (i, &a) in left.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = (i + 1) as u8;
        for (j, &b) in right.iter().enumerate() {
            let previous = row[j + 1];
            let substitution = diagonal + u8::from(a != b);
            row[j + 1] = substitution.min(previous.min(row[j]) + 1);
            diagonal = previous;
        }
    }
    ((longest - usize::from(row[right.len()])) * 100 / longest) as u8
}

fn levenshtein_chars(left: &[char], right: &[char]) -> usize {
    if left.is_empty() {
        return right.len();
    }
    if right.is_empty() {
        return left.len();
    }

    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];

    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right.iter().enumerate() {
            let substitution = previous[right_index] + usize::from(left_char != right_char);
            let insertion = current[right_index] + 1;
            let deletion = previous[right_index + 1] + 1;
            current[right_index + 1] = substitution.min(insertion).min(deletion);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[right.len()]
}

pub(crate) fn normalize_fuzzy_text(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut previous_separator = true;

    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            normalized.push(character);
            previous_separator = false;
        } else if !previous_separator {
            normalized.push(' ');
            previous_separator = true;
        }
    }

    if normalized.ends_with(' ') {
        normalized.pop();
    }
    normalized
}

fn normalize_extensions(extensions: &[String]) -> Vec<String> {
    extensions
        .iter()
        .map(|extension| extension.trim().trim_start_matches('.').to_lowercase())
        .filter(|extension| !extension.is_empty())
        .collect()
}

fn matches_extension(name: &str, extensions: &[String]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            extensions
                .iter()
                .any(|expected| extension.eq_ignore_ascii_case(expected))
        })
        .unwrap_or(false)
}

fn normalize_path_text(value: &str) -> String {
    value.replace('\\', "/").to_lowercase()
}

fn normalize_scope_text(value: &str) -> String {
    let normalized = normalize_path_text(value);
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty()
        || normalized.starts_with('/')
        || trimmed.contains(':')
        || trimmed.split('/').any(|p| matches!(p, "" | ".." | "."))
    {
        return String::from("\0");
    }
    trimmed.to_owned()
}

fn relative_normalized_path(root: &str, path: &str) -> String {
    let root_path = Path::new(root);
    let file_path = Path::new(path);
    file_path
        .strip_prefix(root_path)
        .map(|relative| normalize_path_text(&relative.to_string_lossy()))
        .unwrap_or_else(|_| normalize_path_text(path))
        .trim_matches('/')
        .to_owned()
}

fn path_is_in_scope(relative_path: &str, scope: &str) -> bool {
    if scope.is_empty() {
        return true;
    }
    relative_path == scope
        || relative_path
            .strip_prefix(scope)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skb::state::UsageState;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("skb-v2-search-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn engine_from_root(root: &Path) -> GenerationEngine {
        let (index, _) = FileIndex::scan(root).unwrap();
        GenerationEngine::new(
            index,
            UsageState::default(),
            root.join(".skb-v2-search-state.json"),
        )
    }

    #[test]
    fn similarity_fast_path_matches_scalar_distance_at_boundaries() {
        let samples = ["", "a", "b", "kitten", "sitting", "한글", "a한", "😀"];
        let boundary = ["a".repeat(63), "b".repeat(64), "a".repeat(65)];
        let mut words = samples.to_vec();
        words.extend(boundary.iter().map(String::as_str));
        for &left in &words {
            for &right in &words {
                let a: Vec<_> = left.chars().collect();
                let b: Vec<_> = right.chars().collect();
                let longest = a.len().max(b.len()).max(1);
                let expected = (longest - levenshtein_chars(&a, &b)) * 100 / longest;
                assert_eq!(similarity_percent(left, right), expected as u8);
            }
        }
    }

    #[test]
    fn trigram_ranking_matches_exhaustive_search_after_file_changes() {
        let root = temp_root("postings").canonicalize().unwrap();
        for n in 0..80 {
            fs::write(root.join(format!("plain{n}.txt")), b"").unwrap();
        }
        for name in ["MY_Config.rs", "config.rs", "Config中文.rs", "config-2.py"] {
            fs::write(root.join(name), b"").unwrap();
        }
        let mut indexed = engine_from_root(&root);
        let mut exhaustive = engine_from_root(&root);
        exhaustive.session = indexed.session;
        assert!(exhaustive.trigrams.set(None).is_ok());
        for stage in 0..2 {
            for term in ["config", "config rs", "confg", "中文", "x", "___", "zzzz"] {
                for limit in [1, 2, 4, 50] {
                    let mut query = SearchQuery::fuzzy(term);
                    query.limit = limit;
                    if limit == 2 {
                        query.extensions = vec!["rs".into()];
                    }
                    assert_eq!(indexed.search(&query), exhaustive.search(&query));
                }
            }
            if stage == 0 {
                let paths = [root.join("config.rs"), root.join("added_config.rs")];
                fs::rename(&paths[0], &paths[1]).unwrap();
                indexed.apply_paths(&paths).unwrap().unwrap();
                exhaustive.apply_paths(&paths).unwrap().unwrap();
            }
        }
        assert!(indexed.trigrams.get().unwrap().is_some());
        let (next, _) = FileIndex::scan(&root).unwrap();
        indexed.replace_index(next).unwrap();
        assert!(indexed.trigrams.get().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replacing_the_base_resets_cached_directory_exclusions() {
        let root = temp_root("exclusion-reset");
        fs::create_dir(root.join("target")).unwrap();
        let hidden = root.join("target/example.rs");
        let visible = root.join("example.rs");
        fs::write(&hidden, b"").unwrap();
        let mut engine = engine_from_root(&root);
        let query = SearchQuery::prefix("example");
        assert!(engine.search(&query).hits.is_empty());
        assert!(engine.find_first_ref("example.rs").is_none());
        fs::rename(&hidden, &visible).unwrap();
        let index = FileIndex::scan(&root).unwrap().0;
        engine.replace_index(index).unwrap();
        assert_eq!(engine.search(&query).hits.len(), 1);
        fs::rename(&visible, &hidden).unwrap();
        let index = FileIndex::scan(&root).unwrap().0;
        engine.replace_index(index).unwrap();
        assert!(engine.search(&query).hits.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_search_uses_generation_safe_refs() {
        let root = temp_root("exact");
        fs::write(root.join("README.md"), b"readme").unwrap();
        let engine = engine_from_root(&root);

        let response = engine.search(&SearchQuery::exact("readme.md"));
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].reference.generation, engine.generation());
        assert_eq!(response.hits[0].name, "README.md");
        assert_eq!(response.hits[0].score, 1000);
        assert_eq!(response.hits[0].match_kind, SearchMatchKind::Exact);
        assert!(response.hits[0].metadata.is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prefix_range_matches_full_scan_and_is_invalidated_on_reload() {
        let root = temp_root("prefix-order");
        let names = [
            "Alpha",
            "alphabet",
            "ALP.rs",
            "z",
            "한글.rs",
            "한글.txt",
            "Été",
        ];
        for name in names {
            fs::write(root.join(name), b"").unwrap();
        }
        let mut engine = engine_from_root(&root);
        engine.search(&SearchQuery::exact("Alpha"));
        assert!(engine.prefix_order.get().is_none());
        for term in ["ALP", "한", "é", "zzz", "a", "z"] {
            let query = SearchQuery::prefix(term);
            let index = engine.active_index();
            let expected: Vec<_> = (0..index.entry_count() as u32)
                .filter(|&id| {
                    let folded = index.entry_name(id).to_lowercase();
                    folded.starts_with(&term.to_lowercase())
                })
                .collect();
            let mut actual: Vec<_> = engine
                .search(&query)
                .hits
                .iter()
                .map(|hit| hit.reference.file_id)
                .collect();
            actual.sort_unstable();
            assert_eq!(actual, expected);
        }

        let mut query = SearchQuery::prefix("ALP");
        query.limit = 1;
        let result = engine.search(&query);
        assert!(result.truncated);
        assert_eq!(result.hits[0].name, "Alpha");
        fs::rename(root.join("Alpha"), root.join("NewName")).unwrap();
        engine
            .replace_index(FileIndex::scan(&root).unwrap().0)
            .unwrap();
        assert!(engine.prefix_order.get().is_none());
        let next = engine.search(&SearchQuery::prefix("new"));
        assert_eq!(next.hits[0].name, "NewName");
        assert_eq!(next.hits[0].reference.generation, engine.generation());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prefix_sort_keeps_rank_ties_in_file_id_order() {
        let root = temp_root("prefix-ties");
        for name in ["PreZ", "PreA", "PreB"] {
            fs::write(root.join(name), b"").unwrap();
        }
        let engine = engine_from_root(&root);
        let mut query = SearchQuery::prefix("pre");
        query.limit = 2;
        let result = engine.search(&query);
        assert!(result.truncated);
        assert_eq!(result.hits.len(), 2);
        assert_eq!(result.hits[0].reference.file_id, 0);
        assert_eq!(result.hits[1].reference.file_id, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prefix_search_combines_extension_and_path_filters() {
        let root = temp_root("prefix-filter");
        fs::create_dir_all(root.join("src/core")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("src/core/restore.rs"), b"").unwrap();
        fs::write(root.join("src/core/restore.md"), b"").unwrap();
        fs::write(root.join("docs/restore.rs"), b"").unwrap();
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::prefix("rest");
        query.extensions = vec!["rs".to_string()];
        query.path_contains = Some("src".to_string());
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].name, "restore.rs");
        assert!(normalize_path_text(&response.hits[0].path).contains("src/core"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scope_is_anchored_for_all_modes() {
        let root = temp_root("anchored");
        for parent in ["a/src", "a/src2", "backup/a/src"] {
            let dir = root.join(parent);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("config.rs"), b"").unwrap();
        }
        let engine = engine_from_root(&root);
        for mut query in [
            SearchQuery::exact("config.rs"),
            SearchQuery::prefix("conf"),
            SearchQuery::fuzzy("conf"),
        ] {
            query.scope = Some(r"a\src/".into());
            assert_eq!(engine.search(&query).hits.len(), 1);
            for invalid in ["", "/", "/a/src", "../a/src", "C:/", "a//src"] {
                query.scope = Some(invalid.into());
                assert!(engine.search(&query).hits.is_empty());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scope_limits_results_to_relative_subtree() {
        let root = temp_root("scope");
        fs::create_dir_all(root.join("projects/bio/src")).unwrap();
        fs::create_dir_all(root.join("projects/wayline/src")).unwrap();
        fs::write(root.join("projects/bio/src/config.rs"), b"").unwrap();
        fs::write(root.join("projects/wayline/src/config.rs"), b"").unwrap();
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::exact("config.rs");
        query.scope = Some("projects/bio".to_string());
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 1);
        assert!(normalize_path_text(&response.hits[0].path).contains("projects/bio"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn result_limit_sets_truncated_flag() {
        let root = temp_root("limit");
        for index in 0..5 {
            fs::write(root.join(format!("config-{index}.toml")), b"").unwrap();
        }
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::prefix("config-");
        query.limit = 2;
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 2);
        assert!(response.truncated);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_terms_never_expand_to_every_file() {
        let root = temp_root("empty");
        fs::write(root.join("one.rs"), b"").unwrap();
        fs::write(root.join("two.rs"), b"").unwrap();
        let engine = engine_from_root(&root);

        assert!(engine.search(&SearchQuery::prefix("  ")).hits.is_empty());
        assert!(engine.search(&SearchQuery::fuzzy("  ")).hits.is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fuzzy_search_ranks_multi_token_intent() {
        let root = temp_root("fuzzy-ranking");
        fs::write(root.join("restore_config.rs"), b"").unwrap();
        fs::write(root.join("restore_cache.rs"), b"").unwrap();
        fs::write(root.join("report_config.rs"), b"").unwrap();
        fs::write(root.join("unrelated.txt"), b"").unwrap();
        let engine = engine_from_root(&root);

        let response = engine.search(&SearchQuery::fuzzy("restor conf"));

        assert!(!response.hits.is_empty());
        assert_eq!(response.hits[0].name, "restore_config.rs");
        assert_eq!(response.hits[0].match_kind, SearchMatchKind::Fuzzy);
        assert!(response.hits[0].score >= FUZZY_MIN_SCORE);
        assert!(response.hits.iter().all(|hit| hit.name != "unrelated.txt"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fuzzy_search_tolerates_small_typo() {
        let root = temp_root("fuzzy-typo");
        fs::write(root.join("restore.rs"), b"").unwrap();
        fs::write(root.join("resource.rs"), b"").unwrap();
        let engine = engine_from_root(&root);

        let response = engine.search(&SearchQuery::fuzzy("restor"));

        assert!(!response.hits.is_empty());
        assert_eq!(response.hits[0].name, "restore.rs");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fuzzy_search_respects_extension_and_scope_filters() {
        let root = temp_root("fuzzy-filters");
        fs::create_dir_all(root.join("bio/src")).unwrap();
        fs::create_dir_all(root.join("wayline/src")).unwrap();
        fs::write(root.join("bio/src/restore_config.rs"), b"").unwrap();
        fs::write(root.join("bio/src/restore_config.md"), b"").unwrap();
        fs::write(root.join("wayline/src/restore_config.rs"), b"").unwrap();
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::fuzzy("restor conf");
        query.extensions = vec!["rs".to_string()];
        query.scope = Some("bio".to_string());
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].name, "restore_config.rs");
        assert!(normalize_path_text(&response.hits[0].path).contains("/bio/src/"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fuzzy_top_k_is_bounded_and_reports_truncation() {
        let root = temp_root("fuzzy-limit");
        for index in 0..8 {
            fs::write(root.join(format!("config_restore_{index}.rs")), b"").unwrap();
        }
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::fuzzy("config restore");
        query.limit = 3;
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 3);
        assert!(response.truncated);
        assert!(response
            .hits
            .windows(2)
            .all(|pair| pair[0].score >= pair[1].score));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_size_filter_is_opt_in_and_projects_metadata() {
        let root = temp_root("metadata-size");
        fs::write(root.join("artifact-small.bin"), vec![0u8; 4]).unwrap();
        fs::write(root.join("artifact-large.bin"), vec![0u8; 32]).unwrap();
        let engine = engine_from_root(&root);

        let mut query = SearchQuery::prefix("artifact-");
        query.metadata.min_size_bytes = Some(16);
        query.include_metadata = true;
        let response = engine.search(&query);

        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].name, "artifact-large.bin");
        assert_eq!(response.hits[0].metadata.as_ref().unwrap().size_bytes, 32);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_future_modified_filter_rejects_existing_file() {
        let root = temp_root("metadata-time");
        fs::write(root.join("recent.txt"), b"recent").unwrap();
        let engine = engine_from_root(&root);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut query = SearchQuery::exact("recent.txt");
        query.metadata.modified_after_unix_secs = Some(now.saturating_add(3600));
        let response = engine.search(&query);

        assert!(response.hits.is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn levenshtein_similarity_handles_unicode_without_panicking() {
        assert_eq!(similarity_percent("복구", "복구"), 100);
        assert!(similarity_percent("복구", "복귀") >= 50);
    }
}
