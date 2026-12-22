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

## 2.2.0 vs 2.3.0 trigram experiment

The runner now also queries the prefix term in forced fuzzy mode. The term
has many literal normalized hits, unlike the existing sparse fuzzy workload.
The same isolated Linux release harness described above used one process per
version and size, 10 prefix and 3 fuzzy rounds, with 32 returned hits.

| Entries | Version | First selective (ms) | Warm selective (ms) | Sparse (ms) |
|---:|---|---:|---:|---:|
| 100,000 | 2.2 | 80.43 | 99.99 | 102.76 |
| 100,000 | 2.3 | 46.74 | 1.46 | 120.54 |
| 1,000,000 | 2.2 | 1036.93 | 995.45 | 905.17 |
| 1,000,000 | 2.3 | 404.24 | 3.21 | 764.44 |

These single-run timings are indicative. The first eligible fuzzy query
includes posting construction. Sparse or typo-only queries still need a
complete scan and can regress. The automatic planner can satisfy the same
prefix through a cheaper stage. These numbers describe forced fuzzy mode.

## 2.8.0 audit regression suite

Run the following from the repository root on Windows and Linux.

```sh
cargo test --locked --manifest-path v2/Cargo.toml --lib watcher::tests -- --show-output
cargo test --locked --manifest-path v2/Cargo.toml --test audit -- --show-output
cargo test --locked --manifest-path v2/Cargo.toml --test content --test context
```

The watcher exercises the native backend with real writes, atomic saves,
creates, moves and removals. Ordinary saves must preserve an unrelated
reference and the file-only cases must report zero successful full scans.

The retrieval fixture has 96 misleading names and 12 target files. Each
query has one known target. A hit requires the correct relative path and
matching text in the first eight results. CI requires all six Rust symbols,
six C symbols and twelve phrases. Elapsed time covers all 24 requests in
a debug test build and excludes fixture construction. Use it for diagnostics
only. The fixture cannot establish recall on a real dependency tree or an
agent's token savings.

For a production comparison, run both versions against the same local
corpus and query set. Record top-eight recall by language and query type,
partial-result rate, per-query latency, peak memory and response bytes.
Measure client tokens and task accuracy separately. Keep source text,
personal paths, raw logs and persisted indexes out of shared results.
