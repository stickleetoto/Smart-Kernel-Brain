# SKB v2 retrieval benchmark protocol

The v1 benchmark focuses on exact filename lookup and IPC. v2 also needs retrieval-oriented measurements for ranked prefix and fuzzy queries.

## Runner

Use the dedicated release-mode runner:

```powershell
cargo run --release --manifest-path v2/Cargo.toml --bin search_bench -- 100000 20 3
```

Arguments are:

1. synthetic file count;
2. warm prefix rounds after one separately timed first query;
3. fuzzy-search rounds.

For a larger sweep:

```powershell
cargo run --release --manifest-path v2/Cargo.toml --bin search_bench -- 1000000 20 3
```

The runner reports synthetic index construction time plus first prefix latency, average warm prefix latency and average fuzzy latency. It intentionally does not impose a CI pass/fail threshold yet; hardware and runner variance should be measured first.

## What to record

For each machine, record:

- CPU model;
- RAM;
- OS;
- Rust toolchain;
- index entry count;
- prefix average latency;
- fuzzy average latency;
- returned hit count;
- release build mode.

Do not compare these retrieval timings directly with v1 exact-hash lookup timings. They answer different questions.

## 2.0.0 vs 2.1.0 search microbenchmark

Release mode on Linux x86-64, AMD EPYC 7763, about 9.7 GiB RAM visible,
Rust 1.100.1. The same runner measured both algorithms. Each cell is the
median of three process runs in milliseconds. Each process timed the first
prefix request, averaged 20 subsequent prefix requests, then averaged three
fuzzy requests. Both queries returned 32 hits in every run.

| Entries | Search code | First prefix (ms) | Warm prefix (ms) | Fuzzy (ms) |
|---:|---|---:|---:|---:|
| 100,000 | 2.0.0 | 4.186 | 4.526 | 169.863 |
| 100,000 | 2.1.0 | 7.090 | 0.139 | 76.061 |
| 1,000,000 | 2.0.0 | 50.721 | 53.575 | 1,894.941 |
| 1,000,000 | 2.1.0 | 82.668 | 0.197 | 873.676 |

These are isolated search measurements. The offline harness omitted the
watcher and used a 128-bit counter in place of the unavailable UUID dependency
in both builds. It used the same search code as the two revisions and timed
neither session creation nor MCP transport. The normal crate uses UUID v4.

Synthetic names are already ordered and share a simple ASCII pattern.
Unsorted multilingual workspaces can cost substantially more to sort. The first
prefix query per generation builds a sorted vector of IDs (4 bytes per entry
plus vector overhead). Later queries binary-search it and rank matching names.
Broad prefixes can still visit the whole index. Fuzzy search still scans all
names. Measure real workspaces before projecting these timings to a client.

## Metadata queries

Metadata filters are deliberately opt-in. A query that does not request metadata filtering or metadata projection should perform no filesystem `metadata()` calls. Benchmark metadata-filtered queries separately on a real filesystem because synthetic entries do not correspond to real files.
