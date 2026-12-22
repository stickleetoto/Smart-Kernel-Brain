use super::project::{scope, visible_path};
use super::{ProjectRequest, Workspace};
use git2::{Repository, Status, StatusOptions};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Serialize)]
pub(super) struct Change {
    pub path: String,
    staged: Option<&'static str>,
    worktree: Option<&'static str>,
    conflicted: bool,
}

fn state(flags: Status, staged: bool) -> Option<&'static str> {
    let masks = if staged {
        [
            (Status::INDEX_NEW, "added"),
            (Status::INDEX_MODIFIED, "modified"),
            (Status::INDEX_DELETED, "deleted"),
            (Status::INDEX_TYPECHANGE, "typechange"),
        ]
    } else {
        [
            (Status::WT_NEW, "untracked"),
            (Status::WT_MODIFIED, "modified"),
            (Status::WT_DELETED, "deleted"),
            (Status::WT_TYPECHANGE, "typechange"),
        ]
    };
    masks
        .into_iter()
        .find_map(|(mask, label)| flags.contains(mask).then_some(label))
}

impl Workspace {
    // Only an ordinary checkout rooted at the explicitly enabled directory.
    // Never search parents, follow a gitfile or invoke the user's shell.
    pub(super) fn change_list(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<(Vec<Change>, bool), &'static str> {
        let git = self
            .dir
            .symlink_metadata(".git")
            .map_err(|_| "NO_REPOSITORY")?;
        if !git.is_dir() || git.file_type().is_symlink() {
            return Err("NO_REPOSITORY");
        }
        let repo =
            Repository::open(dunce::simplified(&self.root)).map_err(|_| "GIT_UNAVAILABLE")?;
        let workdir = repo.workdir().ok_or("NO_REPOSITORY")?;
        if workdir.canonicalize().map_err(|_| "GIT_UNAVAILABLE")? != self.root {
            return Err("ROOT_MISMATCH");
        }
        let mut options = StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false)
            .exclude_submodules(true)
            .update_index(false)
            .renames_head_to_index(false)
            .renames_index_to_workdir(false);
        let status = repo
            .statuses(Some(&mut options))
            .map_err(|_| "GIT_STATUS_FAILED")?;
        let mut changes = Vec::new();
        for entry in status.iter() {
            let Some(path) = entry.path().and_then(|s| visible_path(Path::new(s))) else {
                continue;
            };
            if !path.starts_with(prefix) {
                continue;
            }
            if changes.len() == limit {
                return Ok((changes, true));
            }
            let flags = entry.status();
            changes.push(Change {
                path,
                staged: state(flags, true),
                worktree: state(flags, false),
                conflicted: flags.is_conflicted(),
            });
        }
        Ok((changes, false))
    }

    pub fn changes(&self, request: ProjectRequest) -> Result<Value, &'static str> {
        let prefix = scope(request.scope.as_deref())?;
        let limit = request.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return Err("INVALID_LIMIT");
        }
        let (changes, truncated) = self.change_list(&prefix, limit)?;
        Ok(json!({"count":changes.len(), "changes":changes, "truncated":truncated}))
    }
}
