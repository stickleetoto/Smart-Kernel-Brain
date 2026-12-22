//! Read only workspace-local ignore rules through the workspace capability.
use super::{Workspace, DENIED};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const RULE_BYTES: u64 = 64 * 1024;

pub(super) fn sensitive(name: &str) -> bool {
    let compact: String = name.chars().filter(|c| c.is_alphanumeric()).collect();
    [
        "secret",
        "credential",
        "password",
        "passwd",
        "privatekey",
        "apikey",
        "walletseed",
        "seedphrase",
        "idrsa",
        "ided25519",
        "idecdsa",
        "iddsa",
        "accesstoken",
        "refreshtoken",
        "authtoken",
    ]
    .iter()
    .any(|term| compact.contains(term))
        || name
            .split(|c: char| !c.is_alphanumeric())
            .any(|part| matches!(part, "token" | "tokens"))
}

// One request, never a session-wide cache. A later read must see rule changes.
#[derive(Default)]
pub(super) struct Rules {
    dirs: HashMap<PathBuf, Option<Gitignore>>,
}

impl Rules {
    pub(super) fn check(&mut self, ws: &Workspace, path: &Path) -> Result<(), &'static str> {
        let mut rules = Vec::new();
        let mut parent = PathBuf::new();
        for part in path.iter() {
            if !self.dirs.contains_key(&parent) {
                self.dirs.insert(parent.clone(), read_rules(ws, &parent)?);
            }
            if self.dirs[&parent].is_some() {
                rules.push(parent.clone());
            }
            parent.push(part);
            // An excluded directory cannot be reopened by rules inside it.
            for base in rules.iter().rev() {
                let Some(matcher) = &self.dirs[base] else {
                    continue;
                };
                let relative = parent.strip_prefix(base).map_err(|_| DENIED)?;
                let result = matcher.matched(relative, parent != path);
                if result.is_ignore() {
                    return Err(DENIED);
                }
                if result.is_whitelist() {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn read_rules(ws: &Workspace, parent: &Path) -> Result<Option<Gitignore>, &'static str> {
    let path = parent.join(".gitignore");
    match ws.dir.symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= RULE_BYTES => {}
        _ => return Err(DENIED),
    }
    let file = ws.dir.open(path).map_err(|_| DENIED)?.into_std();
    let mut text = String::new();
    file.take(RULE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| DENIED)?;
    if text.len() as u64 > RULE_BYTES || text.contains('\0') {
        return Err(DENIED);
    }
    let mut builder = GitignoreBuilder::new("");
    builder
        .case_insensitive(cfg!(windows))
        .map_err(|_| DENIED)?;
    for line in text.trim_start_matches('\u{feff}').lines() {
        builder.add_line(None, line).map_err(|_| DENIED)?;
    }
    builder.build().map(Some).map_err(|_| DENIED)
}
