//! Deterministic, synthetic retrieval gates. No user workspace or model required.
use serde_json::json;
use skb::state::UsageState;
use skb::FileIndex;
use skb_v2::content::Workspace;
use skb_v2::SharedGenerationEngine;
use std::fs;
use std::time::Instant;
use uuid::Uuid;

#[test]
fn recall_at_eight_beyond_the_filename_shortlist() {
    let root = std::env::temp_dir().join(format!("skb-audit-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    for id in 0..96 {
        let path = root.join(format!("a_dispatch_marker_{id:03}.rs"));
        fs::write(path, format!("fn dispatch_{id}() {{ /* marker */ }}")).unwrap();
    }
    let mut cases = Vec::new();
    for id in 0..12 {
        let ext = if id % 2 == 0 { "rs" } else { "c" };
        let path = format!("z{:03}.{ext}", 517 + id);
        let symbol = format!("dispatch_block_{id:03}");
        let phrase = format!("marker for batch {id:03}");
        let source = if ext == "rs" {
            format!("// {phrase}\nfn {symbol}() {{}}")
        } else {
            format!("// {phrase}\nint {symbol}(void) {{ return 0; }}")
        };
        fs::write(root.join(&path), source).unwrap();
        cases.push((ext, symbol, path.clone()));
        cases.push(("phrase", phrase, path));
    }
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(&root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    let ws = Workspace::open(&engine, &root).unwrap();
    let run = |query: &str| {
        let args = json!({"query":query,"max_files":8,"context_lines":0});
        let request = serde_json::from_value(args).unwrap();
        ws.context(&engine, request).unwrap()["structuredContent"].take()
    };
    let start = Instant::now();
    let mut hits = [0; 3];
    for (kind, query, target) in &cases {
        let data = run(query);
        let files = data["files"].as_array().unwrap();
        assert!(files.len() <= 8);
        if files
            .iter()
            .any(|v| v["path"] == *target && v["text"].as_str().is_some_and(|s| s.contains(query)))
        {
            hits[match *kind {
                "rs" => 0,
                "c" => 1,
                _ => 2,
            }] += 1;
        }
        assert_eq!(data["coverage"]["checked"], 108);
        assert_eq!(data["truncated"], false);
    }
    println!(
        "recall@8 Rust {}/6 C {}/6 phrase {}/12, 24 queries in {:?}",
        hits[0],
        hits[1],
        hits[2],
        start.elapsed()
    );
    assert_eq!(hits, [6, 6, 12]);
    let miss = run("absentliteral");
    assert_eq!(miss["files"], json!([]));
    assert_eq!(miss["coverage"]["partial"], false);
    assert_eq!(miss["truncated"], false);
    let busy = run("dispatch");
    assert_eq!(busy["coverage"]["partial"], true);
    assert_eq!(busy["truncated"], true);
    drop(ws);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejected_binary_bytes_count_against_the_scan_limit() {
    let root = std::env::temp_dir().join(format!("skb-budget-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let block = vec![0; 512 * 1024];
    for id in 0..64 {
        fs::write(root.join(format!("a{id:02}.rs")), &block).unwrap();
    }
    fs::write(root.join("z.rs"), "fn beyondlimit() {}").unwrap();
    let engine = SharedGenerationEngine::from_parts(
        FileIndex::scan(&root).unwrap().0,
        UsageState::default(),
        root.join("state.json"),
    );
    let ws = Workspace::open(&engine, &root).unwrap();
    let request = serde_json::from_value(json!({"query":"beyondlimit"})).unwrap();
    let result = ws.context(&engine, request).unwrap();
    let data = &result["structuredContent"];
    assert_eq!(data["files"], json!([]));
    assert_eq!(data["coverage"]["eligible"], 65);
    assert_eq!(data["coverage"]["bytes"], 32 * 1024 * 1024);
    assert_eq!(data["coverage"]["skipped"], 64);
    assert_eq!(data["coverage"]["partial"], true);
    assert_eq!(data["truncated"], false);
    drop(ws);
    fs::remove_dir_all(root).unwrap();
}
