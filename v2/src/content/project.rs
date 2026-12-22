use super::{allowed, safe_components, Workspace};
use crate::{FileRef, SharedGenerationEngine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRequest {
    pub scope: Option<String>,
    pub limit: Option<usize>,
}

pub(super) fn scope(value: Option<&str>) -> Result<String, &'static str> {
    let Some(raw) = value else {
        return Ok(String::new());
    };
    let normalized = raw.replace('\\', "/");
    let path = normalized.trim_end_matches('/');
    if path.len() > 1024 || path.split('/').any(str::is_empty) || !safe_components(Path::new(path))
    {
        return Err("INVALID_SCOPE");
    }
    if path.split('/').any(|part| part.starts_with('.')) {
        return Err("INVALID_SCOPE");
    }
    Ok(format!("{path}/"))
}

fn manifest(name: &str) -> bool {
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "pyproject.toml"
            | "requirements.txt"
            | "go.mod"
            | "CMakeLists.txt"
            | "pom.xml"
            | "build.gradle"
    ) || name.ends_with(".csproj")
}

pub(super) fn visible_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let text = path.to_str()?;
    if text.len() > 1024 || !(allowed(path) || (manifest(name) && safe_components(path))) {
        return None;
    }
    let portable = text.replace('\\', "/");
    if portable.split('/').any(|p| {
        matches!(
            p,
            "node_modules" | "target" | "dist" | "__pycache__" | "vendor"
        )
    }) {
        return None;
    }
    Some(portable)
}

impl Workspace {
    pub(super) fn inventory(
        &self,
        engine: &SharedGenerationEngine,
        prefix: &str,
        mut visit: impl FnMut(FileRef, &str),
    ) -> Result<u64, &'static str> {
        engine.visit_paths(|reference, path| {
            let Ok(relative) = Path::new(path).strip_prefix(&self.root) else {
                return;
            };
            if let Some(name) = visible_path(relative) {
                if name.starts_with(prefix) {
                    visit(reference, &name);
                }
            }
        })
    }

    pub fn project(
        &self,
        engine: &SharedGenerationEngine,
        request: ProjectRequest,
    ) -> Result<Value, &'static str> {
        let prefix = scope(request.scope.as_deref())?;
        let limit = request.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err("INVALID_LIMIT");
        }
        let mut directories = BTreeMap::new();
        let mut extensions = BTreeMap::new();
        let mut manifests = std::collections::BTreeSet::new();
        let mut total = 0u64;
        let mut truncated = false;
        let generation = self.inventory(engine, &prefix, |_, path| {
            total += 1;
            let local = &path[prefix.len()..];
            let dir = local.split_once('/').map_or(".", |(dir, _)| dir);
            let name = local.rsplit('/').next().unwrap_or_default();
            let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
            *directories.entry(dir.to_owned()).or_insert(0u64) += 1;
            *extensions.entry(ext.to_lowercase()).or_insert(0u64) += 1;
            if manifest(name) {
                manifests.insert(path.to_owned());
                if manifests.len() > limit {
                    manifests.pop_last();
                    truncated = true;
                }
            }
        })?;
        truncated |= directories.len() > limit || extensions.len() > limit;
        Ok(json!({
            "generation":generation, "files":total, "manifests":manifests,
            "directories":top(directories, limit), "extensions":top(extensions, limit),
            "truncated":truncated, "content_read":false
        }))
    }
}

fn top(counts: BTreeMap<String, u64>, limit: usize) -> Vec<Value> {
    let mut entries: Vec<_> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
        .into_iter()
        .take(limit)
        .map(|(name, count)| json!({"name":name,"files":count}))
        .collect()
}
