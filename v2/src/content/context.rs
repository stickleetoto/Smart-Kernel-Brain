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

struct Passage {
    file: Candidate,
    score: usize,
    line: usize,
    first: usize,
    lines: Vec<String>,
    clipped: bool,
}

fn passage(
    file: Candidate,
    text: &str,
    terms: &Terms,
    radius: usize,
) -> Option<Passage> {
    let lines: Vec<_> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let mut best = 0;
    let mut anchor = 0;
    for (index, line) in lines.iter().enumerate() {
        let score = terms.score(line);
        if score > best {
            best = score;
            anchor = index;
        }
    }
    if best == 0 && file.path_score == 0 {
        return None;
    }
    // Prefer a declaration to an equally relevant use or comment.
    if best > 0 {
        let request = symbols::SymbolRequest {
            reference: file.reference,
            query: None,
            kind: None,
            limit: Some(100),
        };
        if let Ok(result) = symbols::extract(&file.path, text, &request) {
            if let Some(items) = result["symbols"].as_array() {
                for item in items {
                    let score = terms.score(item["name"].as_str()?) * 2;
                    let row = item["start_line"].as_u64()? as usize;
                    if score > best && (1..=lines.len()).contains(&row) {
                        anchor = row - 1;
                        best = score;
                    }
                }
            }
        }
    }
    let score = file.path_score + best * 4 + 15 * usize::from(file.changed);
    let first = anchor.saturating_sub(radius);
    let end = (anchor + radius + 1).min(lines.len());
    let mut clipped = false;
    let lines = lines[first..end]
        .iter()
        .map(|line| {
            clipped |= line.len() > 4096;
            line[..line.floor_char_boundary(4096.min(line.len()))].to_string()
        })
        .collect();
    Some(Passage {
        file,
        score,
        line: anchor + 1,
        first: first + 1,
        lines,
        clipped,
    })
}
