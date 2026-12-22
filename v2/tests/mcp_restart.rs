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
        .env_remove("SKB_CONTENT_ROOT")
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

#[test]
fn opt_in_mcp_search_symbol_read_and_grep_round_trip() {
    use std::io::{BufRead, BufReader};

    let home = std::env::temp_dir().join(format!("skb-tools-{}", Uuid::new_v4()));
    let root = home.join("project");
    fs::create_dir_all(&root).unwrap();
    let source = "// comment\nfn greet() {\n    println!(\"hi\");\n}\n";
    fs::write(root.join("main.rs"), source).unwrap();
    let (index, _) = FileIndex::scan(&root).unwrap();
    index.save(&home.join("index.skb")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp"))
        .env("SKB_HOME", &home)
        .env("SKB_CONTENT_ROOT", &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut id = 0;
        let mut call = |name: &str, arguments: Value| {
            id += 1;
            let request = json!({
                "jsonrpc":"2.0", "id":id, "method":"tools/call",
                "params":{"name":name,"arguments":arguments}
            });
            writeln!(input, "{request}").unwrap();
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["isError"], false, "{response}");
            response["result"]["structuredContent"].clone()
        };
        let project = call("skb_project", json!({}));
        assert_eq!(project["files"], 1);
        let context = call("skb_context", json!({"query":"greet","max_bytes":2048}));
        assert_eq!(context["files"][0]["line"], 2);
        assert_eq!(context["files"][0]["path"], "main.rs");
        let search = call("skb_search", json!({"query":"main.rs"}));
        let reference = &search["results"][0]["reference"];
        let result = call(
            "skb_symbol",
            json!({"reference":reference,"kind":"function"}),
        );
        let symbol = &result["symbols"][0];
        assert_eq!(symbol["name"], "greet");
        let read = call(
            "skb_read",
            json!({
                "reference":reference,"start_line":symbol["start_line"],"end_line":symbol["end_line"]
            }),
        );
        assert_eq!(read["text"], source.strip_prefix("// comment\n").unwrap());
        let grep = call(
            "skb_grep",
            json!({"references":[reference],"query":"println"}),
        );
        assert_eq!(grep["matches"][0]["line"], 3);
    }
    assert!(child.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}
