use serde_json::{json, Value};
use skb::state::UsageState;
use skb::FileIndex;
use skb_v2::content::Workspace;
use skb_v2::SharedGenerationEngine;
use std::fs;
use uuid::Uuid;

#[test]
fn ranked_context_is_scoped_deduplicated_and_budgeted() {
    let root = std::env::temp_dir().join(format!("skb-context-{}", Uuid::new_v4()));
    fs::create_dir_all(root.join("src")).unwrap();
    let definition = "// restore\nfn restore() {\n    println!(\"복구\");\n}\n";
    fs::write(root.join("src/a.rs"), definition).unwrap();
    fs::write(root.join("src/b.rs"), definition).unwrap();
    fs::write(root.join("src/c.rs"), "fn use_it() { restore(); }").unwrap();
    fs::write(root.join("src/secrets.rs"), "restore private").unwrap();
    fs::write(root.join("src/binary.rs"), "restore\0private").unwrap();
    fs::write(root.join("restore.rs"), "restore outside").unwrap();
    let long = format!("긴문장 {}", "가\\\"".repeat(2000));
    fs::write(root.join("src/long.txt"), long).unwrap();
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(&root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    let workspace = Workspace::open(&engine, &root).unwrap();
    let run = |args: Value| workspace.context(&engine, serde_json::from_value(args).unwrap());
    let args = json!({"scope":"src", "query":"restore","context_lines":1});
    let result = run(args.clone()).unwrap();
    assert_eq!(run(args).unwrap(), result);
    let files = result["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["path"], "src/a.rs");
    assert_eq!(files[0]["line"], 2);
    assert_eq!(files[1]["path"], "src/c.rs");
    let reference = serde_json::from_value(files[0]["reference"].clone()).unwrap();
    assert_eq!(engine.resolve(reference).unwrap().name, "a.rs");
    assert!(!result.to_string().contains("private"));
    assert!(!result.to_string().contains("outside"));
    for max in [1024, 1200, 4096, 16384] {
        let frame = run(json!({
            "scope":"src", "query":"긴문장", "max_bytes":max, "max_files":1
        }))
        .unwrap();
        assert!(serde_json::to_vec(&frame).unwrap().len() <= max);
        let text = frame["content"][0]["text"].as_str().unwrap();
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data, frame["structuredContent"]);
        assert_eq!(data["files"].as_array().unwrap().len(), 1);
        assert_eq!(data["files"][0]["path"], "src/long.txt");
        assert_eq!(data["files"][0]["clipped"], true);
        assert_eq!(data["truncated"], true);
    }
    let no_hit = run(json!({"query":"nonexistenttoken"})).unwrap();
    assert_eq!(no_hit["structuredContent"]["files"], json!([]));
    for bad in [
        json!({"query":" "}),
        json!({"query":"x","max_bytes":100}),
        json!({"query":"x","max_files":9}),
        json!({"query":"x","scope":"../"}),
        json!({"query":"x","prefer_changed":true}),
    ] {
        assert!(run(bad).is_err());
    }
    drop(workspace);
    fs::remove_dir_all(root).unwrap();
}
