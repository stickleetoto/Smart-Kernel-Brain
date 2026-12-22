//! Scoped lexical retrieval with bounded file reads and a hard MCP result budget.
use super::project::scope;
use super::{allowed, symbols, Workspace};
use crate::{FileRef, SharedGenerationEngine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_CANDIDATES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRequest {
    pub query: String,
    pub scope: Option<String>,
    pub max_files: Option<usize>,
    pub max_bytes: Option<usize>,
    pub context_lines: Option<usize>,
    #[serde(default)]
    pub prefer_changed: bool,
}

struct Terms {
    phrase: String,
    words: BTreeSet<String>,
}

impl Terms {
    fn new(query: &str) -> Result<Self, &'static str> {
        if query.len() > 256 {
            return Err("INVALID_QUERY");
        }
        let phrase = query.trim().to_lowercase();
        let words: BTreeSet<_> = phrase
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        if words.is_empty() || words.len() > 12 {
            return Err("INVALID_QUERY");
        }
        Ok(Self { phrase, words })
    }

    fn score(&self, text: &str) -> usize {
        let folded = text.to_lowercase();
        let matches = self.words.iter().filter(|w| folded.contains(w.as_str())).count();
        matches * 10 + 15 * usize::from(folded.contains(&self.phrase))
    }
}

struct Candidate {
    reference: FileRef,
    path: String,
    path_score: usize,
    changed: bool,
}

struct Selection {
    generation: u64,
    files: Vec<Candidate>,
    limited: bool,
}

impl Workspace {
    fn select(
        &self,
        engine: &SharedGenerationEngine,
        request: &ContextRequest,
        terms: &Terms,
    ) -> Result<Selection, &'static str> {
        let prefix = scope(request.scope.as_deref())?;
        let mut limited = false;
        let mut changed = BTreeSet::new();
        if request.prefer_changed {
            let (changes, more) = self.change_list(&prefix, 1024)?;
            limited = more;
            changed.extend(changes.into_iter().map(|entry| entry.path));
        }
        let mut files = BTreeMap::new();
        let generation = self.inventory(engine, &prefix, |reference, path| {
            if !allowed(Path::new(path)) {
                return;
            }
            let local = &path[prefix.len()..];
            let name = local.rsplit('/').next().unwrap_or(local);
            let path_score = terms.score(name) * 2 + terms.score(local);
            let changed = changed.contains(path);
            let priority = path_score + usize::from(changed) * 20;
            let key = (Reverse(priority), path.to_owned());
            files.insert(key, (reference, path_score, changed));
            if files.len() > MAX_CANDIDATES {
                files.pop_last();
                limited = true;
            }
        })?;
        let files = files
            .into_iter()
            .map(|((_, path), (reference, path_score, changed))| Candidate {
                reference,
                path,
                path_score,
                changed,
            })
            .collect();
        Ok(Selection {
            generation,
            files,
            limited,
        })
    }
}
