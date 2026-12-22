use serde_json::json;
use skb::state::UsageState;
use skb::FileIndex;
use skb_v2::content::Workspace;
use skb_v2::SharedGenerationEngine;
use std::fs;
use uuid::Uuid;

#[test]
fn source_windows_grep_and_policy_share_the_same_guard() {
    let root = std::env::temp_dir().join(format!("skb-content-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("demo.rs"), "한글\nneedle\n끝\nneedle\n").unwrap();
    fs::write(root.join("secret.rs"), b"private").unwrap();
    fs::write(root.join("binary.rs"), b"a\0b").unwrap();
    fs::write(root.join("bad.rs"), [255]).unwrap();
    fs::write(root.join("huge.rs"), vec![65; 524289]).unwrap();
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(&root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    assert!(Workspace::open(&engine, root.parent().unwrap()).is_err());
    let workspace = Workspace::open(&engine, &root).unwrap();
    let lookup = |name| engine.find_first_ref(name).unwrap().unwrap().reference;
    let reference = lookup("demo.rs");
    let read = |id, start, end, bytes| {
        let args = json!({
            "reference":id,"start_line":start,"end_line":end,"max_bytes":bytes
        });
        workspace.read(&engine, serde_json::from_value(args).unwrap())
    };
    let first = read(reference, 1, 2, 5).unwrap();
    assert_eq!(first["text"], "한");
    assert_eq!(first["truncated"], true);
    assert_eq!(read(reference, 2, 2, 20).unwrap()["text"], "needle\n");
    assert!(read(reference, 0, 2, 2).is_err());
    assert!(read(reference, 1, 401, 20).is_err());
    assert!(read(reference, 1, 1, 32769).is_err());
    for name in ["secret.rs", "binary.rs", "bad.rs", "huge.rs"] {
        assert!(read(lookup(name), 1, 2, 8).is_err());
    }
    let args = json!({"references":[reference],"query":"needle","context":1,"limit":1});
    let found = workspace
        .grep(&engine, serde_json::from_value(args).unwrap())
        .unwrap();
    assert_eq!(found["matches"][0]["text"], "한글\nneedle\n끝");
    assert_eq!(found["matches"][0]["line"], 2);
    assert_eq!(found["truncated"], true);

    #[cfg(unix)]
    {
        fs::remove_file(root.join("demo.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("secret.rs"), root.join("demo.rs")).unwrap();
        assert!(read(reference, 1, 2, 8).is_err());
    }
    engine.rebuild_from_disk().unwrap();
    assert_eq!(read(reference, 1, 2, 8).unwrap_err(), "STALE_REFERENCE");
    drop(workspace);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ignored_and_sensitive_files_stay_out_of_all_source_tools() {
    let root = std::env::temp_dir().join(format!("skb-rules-{}", Uuid::new_v4()));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("private")).unwrap();
    let denied = [
        "api_keys.txt",
        "API-Key.md",
        "token.txt",
        "passwd.txt",
        "wallet_seed.md",
        "id_ed25519.txt",
        "src/internal.rs",
        "src/local.rs",
        "private/hidden.rs",
    ];
    for path in denied {
        fs::write(root.join(path), "fn audit_canary() {}").unwrap();
    }
    fs::write(root.join("src/tokenizer.rs"), "pub fn parse() {}").unwrap();
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(&root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    let ws = Workspace::open(&engine, &root).unwrap();
    let lookup = |name| engine.find_first_ref(name).unwrap().unwrap().reference;
    let read = |reference| {
        let args = json!({"reference":reference,"start_line":1,"end_line":1});
        ws.read(&engine, serde_json::from_value(args).unwrap())
    };
    let old = lookup("internal.rs");
    assert!(read(old).is_ok());
    fs::write(
        root.join(".gitignore"),
        "/src/i*.rs\nprivate/\ntokenizer.rs\n",
    )
    .unwrap();
    fs::write(root.join("src/.gitignore"), "!tokenizer.rs\n/local.rs\n").unwrap();
    fs::write(root.join("private/.gitignore"), "!hidden.rs\n").unwrap();
    assert_eq!(read(old).unwrap_err(), "CONTENT_DENIED");
    assert!(read(lookup("tokenizer.rs")).is_ok());
    for path in denied {
        let reference = lookup(path.rsplit('/').next().unwrap());
        assert_eq!(read(reference).unwrap_err(), "CONTENT_DENIED", "{path}");
        let grep = json!({"references":[reference],"query":"audit_canary"});
        assert!(ws
            .grep(&engine, serde_json::from_value(grep).unwrap())
            .is_err());
        let symbol = json!({"reference":reference});
        assert!(ws
            .symbols(&engine, serde_json::from_value(symbol).unwrap())
            .is_err());
    }
    let request = serde_json::from_value(json!({"query":"audit_canary"})).unwrap();
    let result = ws.context(&engine, request).unwrap();
    assert_eq!(result["structuredContent"]["files"], json!([]));
    fs::write(root.join("src/.gitignore"), [255]).unwrap();
    assert_eq!(read(lookup("tokenizer.rs")).unwrap_err(), "CONTENT_DENIED");
    drop(ws);
    fs::remove_dir_all(root).unwrap();
}
