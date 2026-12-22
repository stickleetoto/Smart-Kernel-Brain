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
  via `skb_status`. Metadata is fetched on demand. See the live update
  rules below for edits, moves and full rebuilds.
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
cargo clippy --locked --manifest-path v2/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path v2/Cargo.toml
```

The integration test runs two MCP processes with a temporary index and an
offline rename. See [BENCHMARKING.md](BENCHMARKING.md) for retrieval timings.

## 2.2.0 — live file deltas

Scopes start at the indexed root. Omit scope to search the entire workspace.
File event batches of up to 256 paths can update a bounded overlay. A membership
change invalidates old references. The base prefix order is reused. Directory events,
unknown deletions, rescan requests, errors and the 4,096-change limit cause a
full scan. Inspect `watcher.incremental_batches` and `watcher.rebuilds_succeeded`
in `skb_status`. The Rust `active_index()` accessor exposes the compact base.
Use the v2 search/resolve APIs for the live view.

## 2.3.0 — trigram candidates

Fuzzy retrieval lazily builds a byte-trigram index with up to 24 million
postings (96 MB of IDs plus capacity and bucket overhead). Larger workloads
fall back to scanning. A selective posting list is searched first, including
any added IDs. The scorer still checks every candidate. Early exit requires
more than the requested limit of matches above the maximum typo-only score,
so ranking, tie order and truncation stay consistent.

## 2.4.0 — opt-in source tools

By default MCP exposes only filename search and status. On a **trusted**
source tree, set `SKB_CONTENT_ROOT` to the absolute directory scanned by v1
before starting the MCP process. A mismatched or filesystem root fails startup.
Remove the variable and restart to disable content access.

```powershell
$env:SKB_CONTENT_ROOT = "D:\Projects\Example"
skb scan $env:SKB_CONTENT_ROOT
cargo run --release --manifest-path v2/Cargo.toml --bin mcp
```

- Copy a complete `reference` from `skb_search` into `skb_read`. Set
  `start_line` and `end_line` (inclusive, 1-based, up to 400 lines).
  Optional `max_bytes` limits text to at most 32 KiB.
- Pass 1–8 `references` and a case-sensitive literal `query` of 1–256 bytes
  to `skb_grep`. Optional `context` is 0–3 lines, `limit` is 1–100 matches.
  The 32 KiB text budget applies across snippets. Inspect `truncated`.
- Files must be regular, allowed UTF-8 sources up to 512 KiB. Hidden paths,
  common credential names, links and unsupported extensions are rejected.
  A filename policy cannot detect secrets inside allowed sources. Keep
  private data outside the tree. The reference identifies a path in an index
  generation, not an immutable snapshot of the contents.

## 2.5.0 — syntax-aware symbol lookup

With source access enabled, call `skb_symbol` with a search `reference`.
Optional filters are a case-insensitive `query` substring, `kind` (function,
class, type, variable) and `limit` (1–100). The server parses one allowed
file on demand and returns names and 1-based inclusive source spans. Use
those spans with `skb_read`, splitting long declarations into smaller ranges.

| Grammar | Extensions | Examples |
|---|---|---|
| Rust | rs | functions, structs, traits, simple let bindings |
| Python | py | classes, functions, simple assignments |
| C | c, h | functions, named aggregate definitions, first declarator |
| JavaScript | js, jsx, mjs | classes, methods, arrow functions, variables |

This is syntactic lookup. Complex destructuring, macro expansion and type
resolution are out of scope. Check `parse_errors` on incomplete source and
`truncated` for result limits. No persistent content index is created.
Building the grammars requires a C compiler in addition to Rust.

## 2.6.0 — project inventory and Git status

With `SKB_CONTENT_ROOT` enabled, `skb_project` reports indexed source and
manifest counts, immediate directories, extensions and package markers.
It works without Git. `skb_changes` reports current staged and working-tree
states, conflicts and untracked files. It returns relative names without file
bodies. Renames appear as separate deletion and addition records. Only an
ordinary Git checkout rooted at the selected directory is supported. There
is no parent discovery, remote access or shell invocation.

Both accept an optional case-sensitive root-relative directory `scope`
and a `limit` of 1–100 per list. Hidden and sensitive names and common build
directories are filtered. Git status also respects Git ignores. Project
inventory uses the live SKB index, so it can include ignored source files.
A recognized manifest name does not grant content access to that file.

## 2.7.1–2.7.3 — audit fixes

- A Windows generic modification or metadata event now checks membership.
  Watch `unchanged_batches` for reconciled saves, `data_events_skipped` for
  explicit data-only events and `rebuilds_succeeded` for full rescans.
  An edit or atomic replacement of an existing regular path in one batch
  keeps its generation. A create/delete split across batches can still
  advance the generation. Full scans still run at startup and on event loss.
- The v2 filename view and watcher skip components named `.git`, `target`,
  `node_modules`, `dist`, `__pycache__` and `.venv` below the root. The
  compact v1 index still contains those paths. Moving a file across this
  boundary updates the visible side. The directory filter caches one byte
  per base entry on first lookup. A full rebuild clears it. This cache
  never stores source contents or Git ignore decisions.
- Read, grep, symbol and context requests enforce root and nested
  `.gitignore` files even outside Git. Each request reloads local rules.
  A linked, unreadable, invalid UTF-8 or oversized rule file (over 64 KiB)
  blocks reads below it. Rules above the root, global Git settings and
  `.git/info/exclude` are outside this policy. Common API key, password,
  token, wallet seed and SSH key names are denied. Filenames and project
  counts can still reveal the presence of excluded content.
- Auto search keeps exact hits first. If prefix results leave room, terms
  of three or more characters can also return literal substring hits.
  A query for `config` can return both `config.toml` and `my_config.rs`.
  Explicit Rust prefix searches still require a prefix.

## 2.8.0 — bounded context for agents

Enable `SKB_CONTENT_ROOT` only on a trusted project whose source may be shared
with the connected client. Context can automatically read eligible files
without a prior reference. Review the source policy above before enabling it.

Call `skb_context` with arguments such as

```json
{"query":"restore config","scope":"src","max_files":4,"max_bytes":16384,"context_lines":3}
```

The query accepts 1–12 distinct words in up to 256 UTF-8 bytes. Selection
uses case-insensitive lexical matching of paths, source lines and declaration
names. Each request probes up to 2,048 path-ranked candidates and reads
up to 32 MiB of source data, including binary files rejected after reading.
The 32 strongest text matches enter passage ranking. If any selected line
matches the entire query, weaker word-only passages drop out. No source
text is persisted. The additional reads can increase query latency. Set `prefer_changed` to true to boost Git changes (up to
1,024 paths). It requires a supported Git checkout. This is a ranking hint.
Unrelated changed files alone do not qualify for inclusion.

Each returned passage contains a relative path, a reusable file reference,
a 1-based anchor line, start/end lines and source text. Exact duplicate
windows are suppressed. Inspect `truncated` for output limits and `clipped`
for shortened passages. Inspect `coverage.partial` separately for incomplete
retrieval, including skipped files, changes cutoffs and candidate caps.
`eligible` counts scoped paths before content checks, `checked` counts
successfully inspected files, `skipped` counts failed probes and `bytes`
counts source bytes read. An empty partial result can miss a match.
A concurrent index swap returns `STALE_REFERENCE`. Retry with a fresh query.

- `max_files` is 1–8, default 4. `context_lines` is 0–12 on each side.
- `max_bytes` is 1,024–65,536 bytes, default 16,384. It counts the compact
  UTF-8 JSON of the entire successful MCP result including escaped text,
  structured content and metadata. The JSON-RPC envelope is excluded.
  This is a byte limit. Token counts vary by client and model.
- Lines longer than 4 KiB can be clipped. Use the reference with `skb_read`
  to inspect a wider range. Lexical results may miss files outside the
  shortlist. Use a narrower scope or a more specific filename to refine it.
