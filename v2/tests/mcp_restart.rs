use serde_json::{json, Value};
use skb::FileIndex;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use uuid::Uuid;

fn first_search(home: &Path, query: &str) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp"))
        .env("SKB_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "skb_search", "arguments": {"query": query}}
    });
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &response["result"]["structuredContent"];
    assert_eq!(result["count"], 1);
    assert_eq!(result["results"][0]["name"], query);
    assert_eq!(result["content_read"], false);
    result["results"][0]["reference"].clone()
}

#[test]
fn mcp_restart_reconciles_a_stale_v1_snapshot_without_overwriting_it() {
    let home = std::env::temp_dir().join(format!("skb-restart-{}", Uuid::new_v4()));
    let root = home.join("project");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("before.rs"), b"").unwrap();
    let snapshot = home.join("index.skb");
    FileIndex::scan(&root).unwrap().0.save(&snapshot).unwrap();
    let original = fs::read(&snapshot).unwrap();

    let before = first_search(&home, "before.rs");
    fs::rename(root.join("before.rs"), root.join("after.rs")).unwrap();
    let after = first_search(&home, "after.rs");
    assert_eq!(before["file_id"], after["file_id"]);
    assert_ne!(before["session"], after["session"]);
    assert_eq!(fs::read(snapshot).unwrap(), original);
    fs::remove_dir_all(home).unwrap();
}
