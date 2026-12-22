use git2::{Repository, Signature};
use serde_json::json;
use skb::state::UsageState;
use skb::FileIndex;
use skb_v2::content::Workspace;
use skb_v2::SharedGenerationEngine;
use std::fs;
use std::path::Path;
use uuid::Uuid;

fn open(root: &Path) -> (SharedGenerationEngine, Workspace) {
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    let workspace = Workspace::open(&engine, root).unwrap();
    (engine, workspace)
}

#[test]
fn project_scope_is_anchored_and_works_outside_git() {
    let root = std::env::temp_dir().join(format!("skb-project-{}", Uuid::new_v4()));
    for name in [
        "app/src/main.rs",
        "app/src/lib.rs",
        "app/Cargo.toml",
        "app/target/build.rs",
        "app/secret.txt",
        "app/.git/config.rs",
        "backup/app/src/main.rs",
    ] {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }
    let (engine, workspace) = open(&root);
    let args = json!({"scope":"app","limit":1});
    let result = workspace
        .project(&engine, serde_json::from_value(args).unwrap())
        .unwrap();
    assert_eq!(result["files"], 3);
    assert_eq!(result["manifests"][0], "app/Cargo.toml");
    assert_eq!(result["directories"][0]["name"], "src");
    assert_eq!(result["extensions"][0]["files"], 2);
    assert_eq!(result["truncated"], true);
    assert!(workspace.changes(Default::default()).is_err());
    for scope in ["../app", "/app", "", "app/.git", "C:/app"] {
        let req = serde_json::from_value(json!({"scope":scope})).unwrap();
        assert!(workspace.project(&engine, req).is_err());
    }
    drop(workspace);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn git_status_distinguishes_both_columns_and_leaves_index_untouched() {
    let root = std::env::temp_dir().join(format!("skb-git-{}", Uuid::new_v4()));
    let repo = Repository::init(&root).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let mut index = repo.index().unwrap();
    for file in ["src/main.rs", "src/gone.rs"] {
        fs::write(root.join(file), b"base").unwrap();
        index.add_path(Path::new(file)).unwrap();
    }
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = Signature::now("Fixture", "test@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    drop(tree);
    fs::write(root.join("src/main.rs"), b"staged").unwrap();
    index.add_path(Path::new("src/main.rs")).unwrap();
    index.write().unwrap();
    drop(index);
    drop(repo);
    fs::write(root.join("src/main.rs"), b"unstaged change").unwrap();
    fs::remove_file(root.join("src/gone.rs")).unwrap();
    for file in ["src/new.py", "src/secrets.rs", "other.rs", "src/ignored.rs"] {
        fs::write(root.join(file), b"private file body").unwrap();
    }
    fs::write(root.join(".gitignore"), b"src/ignored.rs\n").unwrap();
    let before = fs::read(root.join(".git/index")).unwrap();
    let (engine, workspace) = open(&root);
    let args = serde_json::from_value(json!({"scope":"src"})).unwrap();
    let result = workspace.changes(args).unwrap();
    assert_eq!(result["count"], 3, "{result}");
    let rows = result["changes"].as_array().unwrap();
    let row = |name: &str| rows.iter().find(|row| row["path"] == name).unwrap();
    assert_eq!(row("src/main.rs")["staged"], "modified");
    assert_eq!(row("src/main.rs")["worktree"], "modified");
    assert_eq!(row("src/gone.rs")["worktree"], "deleted");
    assert_eq!(row("src/new.py")["worktree"], "untracked");
    assert!(!result.to_string().contains("private file body"));
    let args = serde_json::from_value(json!({"limit":1})).unwrap();
    assert_eq!(workspace.changes(args).unwrap()["truncated"], true);
    let args = json!({"scope":"src", "query":"change", "prefer_changed":true});
    let context = workspace
        .context(&engine, serde_json::from_value(args).unwrap())
        .unwrap();
    assert_eq!(
        context["structuredContent"]["files"][0]["path"],
        "src/main.rs"
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
    drop(workspace);
    fs::remove_dir_all(root).unwrap();
}
