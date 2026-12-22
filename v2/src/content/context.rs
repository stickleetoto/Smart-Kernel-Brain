//! Scoped lexical retrieval with bounded file reads and a hard MCP result budget.
use super::project::scope;
use super::{allowed, symbols, Workspace};
use crate::{FileRef, SharedGenerationEngine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_PROBES: usize = 2048;
const SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CANDIDATES: usize = 32;
const LITERAL: usize = 300;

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
        let matches = self
            .words
            .iter()
            .filter(|w| folded.contains(w.as_str()))
            .count();
        matches * 10 + LITERAL * usize::from(folded.contains(&self.phrase))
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
    coverage: Coverage,
}

#[derive(Default, serde::Serialize)]
struct Coverage {
    eligible: usize,
    checked: usize,
    skipped: usize,
    bytes: u64,
    partial: bool,
}

impl Workspace {
    fn select(
        &self,
        engine: &SharedGenerationEngine,
        request: &ContextRequest,
        terms: &Terms,
    ) -> Result<Selection, &'static str> {
        let prefix = scope(request.scope.as_deref())?;
        let mut coverage = Coverage::default();
        let mut changed = BTreeSet::new();
        if request.prefer_changed {
            let (changes, more) = self.change_list(&prefix, 1024)?;
            coverage.partial = more;
            changed.extend(changes.into_iter().map(|entry| entry.path));
        }
        let mut files = BTreeMap::new();
        let generation = self.inventory(engine, &prefix, |reference, path| {
            if !allowed(Path::new(path)) {
                return;
            }
            coverage.eligible += 1;
            let local = &path[prefix.len()..];
            let name = local.rsplit('/').next().unwrap_or(local);
            let path_score = terms.score(name) * 2 + terms.score(local);
            let changed = changed.contains(path);
            let priority = path_score + usize::from(changed) * 20;
            let key = (Reverse(priority), path.to_owned());
            files.insert(key, (reference, path_score, changed));
            if files.len() > MAX_PROBES {
                files.pop_last();
                coverage.partial = true;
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
            coverage,
        })
    }
}

struct Passage {
    file: Candidate,
    score: usize,
    literal: bool,
    line: usize,
    first: usize,
    lines: Vec<String>,
    clipped: bool,
}

fn passage(file: Candidate, text: &str, terms: &Terms, radius: usize) -> Option<Passage> {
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
    if best == 0 {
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
    let score = file.path_score.min(80) + best * 4 + 15 * usize::from(file.changed);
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
        literal: best >= LITERAL,
        line: anchor + 1,
        first: first + 1,
        lines,
        clipped,
    })
}

impl Passage {
    fn item(&self, radius: usize, cap: usize) -> Value {
        let focus = self.line - self.first;
        let start = focus.saturating_sub(radius);
        let end = (focus + radius + 1).min(self.lines.len());
        let mut text = self.lines[start..end].join("\n");
        let clipped = self.clipped || start > 0 || end < self.lines.len() || text.len() > cap;
        text.truncate(text.floor_char_boundary(cap));
        json!({
            "path":self.file.path, "reference":self.file.reference, "line":self.line,
            "start_line":self.first + start, "end_line":self.first + end - 1,
            "text":text, "clipped":clipped
        })
    }
}

// Budget the complete serialized MCP tool result, including both representations.
// The transport envelope and its client-provided request ID are outside this cap.
fn frame(generation: u64, files: &[Value], truncated: bool, coverage: &Coverage) -> Value {
    let data = json!({
        "generation":generation, "files":files, "truncated":truncated, "coverage":coverage
    });
    json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":false
    })
}

fn pack(
    generation: u64,
    passages: Vec<Passage>,
    max_files: usize,
    budget: usize,
    radius: usize,
    coverage: &Coverage,
) -> Value {
    let mut limited = false;
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for passage in passages {
        if !seen.insert(passage.lines.join("\n")) {
            continue;
        }
        if files.len() == max_files {
            limited = true;
            break;
        }
        // false is one byte longer than true. Reserve the larger spelling.
        let mut fit = |item: Value| {
            files.push(item);
            if frame(generation, &files, false, coverage).to_string().len() <= budget {
                true
            } else {
                files.pop();
                false
            }
        };
        let mut included = false;
        let mut width = radius;
        loop {
            if fit(passage.item(width, usize::MAX)) {
                included = true;
                break;
            }
            if width == 0 {
                break;
            }
            width /= 2;
        }
        if !included {
            let mut bytes = passage.lines[passage.line - passage.first].len() / 2;
            while bytes > 0 {
                let item = passage.item(0, bytes);
                if !item["text"].as_str().unwrap_or_default().is_empty() && fit(item) {
                    included = true;
                    break;
                }
                bytes /= 2;
            }
        }
        limited |= !included || files.last().is_some_and(|item| item["clipped"] == true);
    }
    frame(generation, &files, limited, coverage)
}

impl Workspace {
    pub fn context(
        &self,
        engine: &SharedGenerationEngine,
        request: ContextRequest,
    ) -> Result<Value, &'static str> {
        let max_files = request.max_files.unwrap_or(4);
        let budget = request.max_bytes.unwrap_or(16384);
        let radius = request.context_lines.unwrap_or(3);
        if !(1..=8).contains(&max_files) || !(1024..=65536).contains(&budget) || radius > 12 {
            return Err("INVALID_BUDGET");
        }
        let terms = Terms::new(&request.query)?;
        let selected = self.select(engine, &request, &terms)?;
        let mut coverage = selected.coverage;
        let mut remaining = SCAN_BYTES;
        let mut rules = super::policy::Rules::default();
        let mut shortlist = BTreeMap::new();
        for file in selected.files {
            if remaining == 0 {
                coverage.partial = true;
                break;
            }
            let text =
                match self.load_with_rules(engine, file.reference, &mut rules, &mut remaining) {
                    Ok((_, text)) => text,
                    Err("STALE_REFERENCE") => return Err("STALE_REFERENCE"),
                    Err(_) => {
                        coverage.skipped += 1;
                        coverage.partial = true;
                        continue;
                    }
                };
            coverage.checked += 1;
            let score = terms.score(&text);
            if score == 0 {
                continue;
            }
            // Strongest literal wins even when every word occurs in a decoy path.
            let priority = score + file.path_score.min(40) + 15 * usize::from(file.changed);
            shortlist.insert((Reverse(priority), file.path.clone()), (file, text));
            if shortlist.len() > MAX_CANDIDATES {
                shortlist.pop_last();
                coverage.partial = true;
            }
        }
        coverage.bytes = SCAN_BYTES - remaining;
        let mut passages: Vec<_> = shortlist
            .into_values()
            .filter_map(|(file, text)| passage(file, &text, &terms, radius))
            .collect();
        if passages.iter().any(|p| p.literal) {
            passages.retain(|p| p.literal);
        }
        passages.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.file.path.cmp(&b.file.path))
        });
        let response = pack(
            selected.generation,
            passages,
            max_files,
            budget,
            radius,
            &coverage,
        );
        if engine.generation().ok() != Some(selected.generation) {
            return Err("STALE_REFERENCE");
        }
        Ok(response)
    }
}
