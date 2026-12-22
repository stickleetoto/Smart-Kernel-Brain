//! Explicitly enabled, read-only source access. No client-supplied paths.
mod changes;
mod context;
pub use context::ContextRequest;
mod policy;
mod project;
pub use project::ProjectRequest;
mod symbols;
pub use symbols::SymbolRequest;

use crate::{FileRef, SharedGenerationEngine};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_FILE: u64 = 512 * 1024;
const DENIED: &str = "CONTENT_DENIED";

pub struct Workspace {
    root: PathBuf,
    dir: Dir,
}

fn safe_components(relative: &Path) -> bool {
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return false;
        };
        let lower = name.to_string_lossy().to_lowercase();
        if lower.starts_with('.')
            || lower.contains(':')
            || lower.contains('\\')
            || lower.contains(char::REPLACEMENT_CHARACTER)
            || policy::sensitive(&lower)
        {
            return false;
        }
    }
    true
}

fn allowed(relative: &Path) -> bool {
    if !safe_components(relative) {
        return false;
    }
    let ext = relative.extension().and_then(|v| v.to_str()).unwrap_or("");
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "js"
            | "mjs"
            | "jsx"
            | "ts"
            | "tsx"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "java"
            | "go"
            | "kt"
            | "swift"
            | "md"
            | "txt"
            | "css"
            | "html"
    )
}

impl Workspace {
    pub fn open(engine: &SharedGenerationEngine, requested: &Path) -> Result<Self, &'static str> {
        let root = PathBuf::from(engine.active_root().map_err(|_| DENIED)?);
        if !requested.is_absolute()
            || root.parent().is_none()
            || requested.canonicalize().map_err(|_| DENIED)? != root
        {
            return Err(DENIED);
        }
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).map_err(|_| DENIED)?;
        Ok(Self { root, dir })
    }

    fn load(
        &self,
        engine: &SharedGenerationEngine,
        reference: FileRef,
    ) -> Result<(String, String), &'static str> {
        let mut remaining = MAX_FILE + 1;
        self.load_with_rules(
            engine,
            reference,
            &mut policy::Rules::default(),
            &mut remaining,
        )
    }

    fn load_with_rules(
        &self,
        engine: &SharedGenerationEngine,
        reference: FileRef,
        rules: &mut policy::Rules,
        remaining: &mut u64,
    ) -> Result<(String, String), &'static str> {
        let resolved = engine.resolve(reference).map_err(|_| "STALE_REFERENCE")?;
        let path = Path::new(&resolved.path);
        let relative = path.strip_prefix(&self.root).map_err(|_| DENIED)?;
        if !allowed(relative) {
            return Err(DENIED);
        }
        let mut checked = PathBuf::new();
        for part in relative.components() {
            checked.push(part);
            let meta = self.dir.symlink_metadata(&checked).map_err(|_| DENIED)?;
            if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                return Err(DENIED);
            }
        }
        if path.canonicalize().map_err(|_| DENIED)? != path {
            return Err(DENIED);
        }
        rules.check(self, relative)?;
        let file = self.dir.open(relative).map_err(|_| DENIED)?.into_std();
        let meta = file.metadata().map_err(|_| DENIED)?;
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Err("UNSUPPORTED_FILE");
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Err(DENIED);
        }
        if meta.len() > *remaining {
            return Err("SCAN_LIMIT");
        }
        let mut bytes = Vec::new();
        let result = file
            .take((*remaining).min(MAX_FILE + 1))
            .read_to_end(&mut bytes);
        *remaining -= bytes.len() as u64;
        result.map_err(|_| DENIED)?;
        if bytes.len() as u64 != meta.len() {
            return Err("FILE_CHANGED");
        }
        if bytes.len() as u64 > MAX_FILE || bytes.contains(&0) {
            return Err("UNSUPPORTED_FILE");
        }
        let text = String::from_utf8(bytes).map_err(|_| "UNSUPPORTED_FILE")?;
        if engine.generation().ok() != Some(reference.generation) {
            return Err("STALE_REFERENCE");
        }
        Ok((resolved.name, text))
    }
}

const MAX_OUTPUT: usize = 32 * 1024;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRequest {
    pub reference: FileRef,
    pub start_line: usize,
    pub end_line: usize,
    pub max_bytes: Option<usize>,
}

impl Workspace {
    pub fn read(
        &self,
        engine: &SharedGenerationEngine,
        request: ReadRequest,
    ) -> Result<Value, &'static str> {
        let start = request.start_line;
        let end = request.end_line;
        let budget = request.max_bytes.unwrap_or(MAX_OUTPUT);
        if start == 0 || end < start || end - start >= 400 || !(1..=MAX_OUTPUT).contains(&budget) {
            return Err("INVALID_RANGE");
        }
        let (_, text) = self.load(engine, request.reference)?;
        let mut fragment = String::new();
        let mut truncated = false;
        for line in text
            .split_inclusive('\n')
            .skip(start - 1)
            .take(end - start + 1)
        {
            let left = budget - fragment.len();
            if line.len() > left {
                fragment.push_str(&line[..line.floor_char_boundary(left)]);
                truncated = true;
                break;
            }
            fragment.push_str(line);
        }
        Ok(json!({
            "reference": request.reference, "start_line": start, "bytes": fragment.len(),
            "lines": fragment.lines().count(), "text": fragment, "truncated": truncated
        }))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepRequest {
    pub references: Vec<FileRef>,
    pub query: String,
    pub context: Option<usize>,
    pub limit: Option<usize>,
}

impl Workspace {
    pub fn grep(
        &self,
        engine: &SharedGenerationEngine,
        request: GrepRequest,
    ) -> Result<Value, &'static str> {
        let context = request.context.unwrap_or(0);
        let limit = request.limit.unwrap_or(20);
        if !(1..=8).contains(&request.references.len())
            || !(1..=256).contains(&request.query.len())
            || request.query.contains(['\r', '\n'])
            || context > 3
            || !(1..=100).contains(&limit)
        {
            return Err("INVALID_GREP");
        }
        let mut matches = Vec::new();
        let mut remaining = MAX_OUTPUT;
        let mut truncated = false;
        'files: for reference in request.references {
            let (_, text) = self.load(engine, reference)?;
            let lines: Vec<_> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if !line.contains(&request.query) {
                    continue;
                }
                let start = i.saturating_sub(context);
                let end = (i + context + 1).min(lines.len());
                let snippet = lines[start..end].join("\n");
                if matches.len() == limit || snippet.len() > remaining {
                    truncated = true;
                    break 'files;
                }
                remaining -= snippet.len();
                matches.push(json!({
                    "reference": reference, "line": i + 1, "start_line": start + 1,
                    "end_line": end, "text": snippet
                }));
            }
        }
        Ok(json!({"matches": matches, "truncated": truncated, "count": matches.len()}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_policy_rejects_private_components_and_unknown_extensions() {
        for name in [
            "../app.rs",
            ".env",
            ".git/config.rs",
            "src/secrets.js",
            "credentials/ok.py",
            "source.RS:stream.txt",
            "id_rsa.txt",
            "binary.exe",
        ] {
            assert!(!allowed(Path::new(name)));
        }
        assert!(allowed(Path::new("src/검색.RS")));
    }
}
