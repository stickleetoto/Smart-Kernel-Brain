# Smart Kernel Brain v2

The isolated Rust crate serves filename and optional metadata searches over MCP
stdio. The v1 installer, CLI, daemon and on-disk format stay unchanged.

## Run

Scan a workspace with the v1 CLI first. Use the same `SKB_HOME` for both commands.

```powershell
skb scan "D:\Projects"
cargo run --release --manifest-path v2/Cargo.toml --bin mcp
```

Use `skb_status` for watcher health and `skb_search` to search. For example,
`{"query":"restor conf","scope":"projects/bio","extensions":["rs"],"limit":5}`.
Scope is relative to the scanned root. No file contents are read.

## 2.1.0 — watcher and search performance

- Data-only edits can skip a filename scan. Observe `data_events_skipped`
  via `skb_status`. Metadata is fetched on demand. Create, rename, delete,
  uncertain changes and rescan flags still trigger a full rebuild.
- A continuous burst can defer a batch for at most two seconds after its
  first relevant event. Queueing and scan time are additional.
- The first prefix query per generation lazily sorts file IDs. Repeated
  prefix queries use binary search. Exact-only workloads skip this cost.
- Fuzzy retrieval prepares the query once and uses a stack buffer for short
  ASCII comparisons. Unicode comparisons use scalar values.

## 2.0.0 — restart correctness

- Each reference contains a UUID `session`, a `generation` and a `file_id`.
  The Rust resolver rejects foreign sessions and stale generations. Clients
  upgrading from alpha must discard any previous references.
- The server subscribes to filesystem events, reconciles the workspace and
  then accepts requests. Startup now costs one full scan. Events arriving
  during that scan are queued for the watcher. The saved v1 index stays intact.
- Watcher rebuild counters count event batches only. The initial scan is
  reflected in `last_generation`. An unavailable root fails startup.

## Verify

```sh
cargo fmt --manifest-path v2/Cargo.toml -- --check
cargo clippy --manifest-path v2/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path v2/Cargo.toml
```

The integration test runs two MCP processes with a temporary index and an
offline rename. See [BENCHMARKING.md](BENCHMARKING.md) for retrieval timings.
