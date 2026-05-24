# Development Guide

## Prerequisites

- Rust 1.70+ (stable)
- For MongoDB benchmarks: a running MongoDB instance

## Building

```bash
# Standard build
cargo build

# With neural embeddings (semantic search via all-MiniLM-L6-v2)
cargo build --features neural-embeddings

# With Apple Accelerate framework (macOS, faster model inference)
cargo build --features neural-embeddings,accelerate

# Release build
cargo build --release --features neural-embeddings
```

## Manual installation (without the installer)

For contributors or CI environments where `install.sh` is not appropriate:

**1. Build the release binary**

```bash
# Standard (no embeddings)
cargo build --release

# With neural embeddings
cargo build --release --features neural-embeddings

# macOS: faster embedding inference via Apple's BLAS
cargo build --release --features neural-embeddings,accelerate
```

On first run with `neural-embeddings`, the daemon downloads the model weights (~91MB) from Hugging Face Hub. They are cached in `~/.cache/huggingface/hub/` for subsequent runs.

**2. Install the binary**

```bash
# Symlink from build output (recommended for development — cargo build updates it automatically)
sudo ln -sf "$(pwd)/target/release/command-rec" /usr/local/bin/command-rec

# Static copy (for one-off installs)
sudo cp target/release/command-rec /usr/local/bin/command-rec

# Or via cargo (places binary in ~/.cargo/bin/, usually already in $PATH)
cargo install --path crates/daemon
```

**3. Install the shell plugin**

The plugin needs a stable path — either keep it at the repo location or copy it to `~/.config/command-rec/`:

```bash
# Copy to stable path (recommended — survives moving the repo)
mkdir -p ~/.config/command-rec
cp plugins/command-rec.zsh ~/.config/command-rec/plugin.zsh   # or .bash / .fish
```

Then source from your shell rc file:

```bash
# ~/.zshrc
source ~/.config/command-rec/plugin.zsh

# ~/.bashrc (or ~/.bash_profile on macOS)
source ~/.config/command-rec/plugin.bash

# ~/.config/fish/config.fish
source ~/.config/command-rec/plugin.fish
```

The plugin requires one of these for UNIX socket communication: `socat` (recommended), `zsh/net/socket` (zsh only), or `perl` (universal fallback).

```bash
brew install socat        # macOS
sudo apt install socat    # Debian/Ubuntu
```

**4. Start the daemon**

```bash
command-rec start
```

## Running Tests

```bash
# All tests (without embeddings)
cargo test

# All tests (with embeddings — requires ~91MB model download on first run)
cargo test --features neural-embeddings

# Single crate
cargo test -p command-rec-shared
cargo test -p command-rec-daemon

# Single test
cargo test -p command-rec-shared test_fts5_search
```

Expected test counts:

- Without `neural-embeddings`: 122 tests (27 daemon + 95 shared)
- With `neural-embeddings`: 126 tests (27 daemon + 99 shared)

## Linting

```bash
cargo clippy --all-targets
cargo clippy --all-targets --features neural-embeddings
```

## Benchmarks

Performance benchmarks use [Criterion](https://bheisler.github.io/criterion.rs/book/) and live in `crates/shared/benches/benchmarks.rs`.

### Running benchmarks

```bash
# Full suite (SQLite only, no embeddings)
cargo bench --bench benchmarks

# With neural embeddings (adds model inference + hybrid search benchmarks)
# First run downloads the model (~91MB).
# On macOS, add accelerate for Apple's optimized BLAS — without it, candle
# uses generic CPU math and embedding numbers will be unrealistically slow.
cargo bench --bench benchmarks --features neural-embeddings,accelerate

# With MongoDB (requires a running instance)
BENCH_MONGODB=mongodb://localhost:27017 cargo bench --bench benchmarks

# Both
BENCH_MONGODB=mongodb://localhost:27017 cargo bench --bench benchmarks --features neural-embeddings,accelerate

# MongoDB pipeline scoring (pipeline vs Rust comparison)
BENCH_MONGODB=mongodb://localhost:27017 cargo bench --bench benchmarks --features mongo-pipeline -- 'mongo_pipeline'

# Run a specific benchmark group
cargo bench --bench benchmarks -- 'score_candidates'
cargo bench --bench benchmarks -- 'fts5_search'
cargo bench --bench benchmarks -- 'empty_query'
cargo bench --bench benchmarks --features neural-embeddings,accelerate -- 'hybrid_search'

# Run a specific query variant
cargo bench --bench benchmarks -- 'fts5_search/q=single_word'
cargo bench --bench benchmarks -- 'fts5_search/q=semantic_only'
```

HTML reports are generated in `target/criterion/`. Open `target/criterion/report/index.html` to browse results.

### What's benchmarked

| Group                         | What it measures                                                                        | DB required                                      |
| ----------------------------- | --------------------------------------------------------------------------------------- | ------------------------------------------------ |
| `score_candidates`            | Scoring engine at 10–1000 candidates (pure CPU, no DB)                                  | No                                               |
| `fuzzy_match_score`           | Per-call fuzzy text matching                                                            | No                                               |
| `save_command`                | SQLite insert + FTS5 trigger                                                            | No (in-memory)                                   |
| `fts5_search`                 | FTS5 search at 1k/10k/50k rows × 6 query types                                          | No (in-memory)                                   |
| `empty_query`                 | Recent commands path (search overlay on open) at 1k/10k/50k rows                        | No (in-memory)                                   |
| `search_and_score`            | Full pipeline: FTS5 retrieval + scoring at 1k/10k/50k rows                              | No (in-memory)                                   |
| `record_transition`           | Markov transition upsert                                                                | No (in-memory)                                   |
| `embedding_inference`         | Model inference latency by query length                                                 | No (needs `neural-embeddings` feature)           |
| `save_command_with_embedding` | Insert with embedding computation                                                       | No (needs `neural-embeddings` feature)           |
| `hybrid_search`               | FTS5 + sqlite-vec vector search at 500/2k rows                                          | No (needs `neural-embeddings` feature)           |
| `mongodb`                     | All operations against MongoDB                                                          | Yes (`BENCH_MONGODB` env var)                    |
| `mongo_pipeline`              | MongoDB aggregation pipeline scoring (all 7 signals in DB), pipeline vs Rust comparison | Yes (`BENCH_MONGODB` + `mongo-pipeline` feature) |

### Query types in search benchmarks

| Name            | Example             | Purpose                                                                                                                                      |
| --------------- | ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `single_word`   | `cargo`             | Broad FTS5 match, many hits                                                                                                                  |
| `short_prefix`  | `gi`                | Prefix expansion, tests FTS5 wildcard                                                                                                        |
| `multi_word`    | `git commit`        | Multi-token AND query                                                                                                                        |
| `long_query`    | `docker compose up` | Specific multi-token query                                                                                                                   |
| `fts5_miss`     | `zyxwvut`           | Zero FTS5 hits (measures index-miss cost)                                                                                                    |
| `semantic_only` | `start containers`  | Zero FTS5 hits, but would match via embeddings. Without `neural-embeddings`, same as `fts5_miss`. With it, exercises the vector search path. |

### DB sizes

SQLite benchmarks seed in-memory databases with realistic command distributions:

- **1,000 rows** — light usage
- **10,000 rows** — moderate usage
- **50,000 rows** — matches the default `max_commands` retention limit

Commands are drawn from a weighted pool of ~50 real commands (e.g., `git status` appears 50x more often than `df -h`), distributed across multiple repos and directories.

Embedding benchmarks use smaller sizes (500/2,000) because seeding with model inference is ~5ms per command.

### Interpreting results

#### Reading the output

Each benchmark prints a block like this:

```
fts5_search/q=single_word/50000
                        time:   [4.5086 ms 4.5157 ms 4.5234 ms]
Found 3 outliers among 100 measurements (3.00%)
  1 (1.00%) high mild
  2 (2.00%) high severe
```

- **Name** — `group/variant/parameter`. Here: `fts5_search` group, `single_word` query, `50000` row DB.
- **time: [low estimate upper]** — 95% confidence interval. The middle number is your best estimate. A tight range (e.g., `[4.50 ms 4.52 ms 4.53 ms]`) means stable results. A wide range means noisy measurements — close other apps and re-run.
- **Outliers** — "high severe" means some iterations were unusually slow (GC, background process, thermal throttling). A few are normal; many suggest an unstable environment.

#### Comparing against previous runs

On the second run onwards, Criterion compares against its saved baseline:

```
                        change: [-1.4335% -1.1392% -0.8098%] (p = 0.00 < 0.05)
                        Performance has improved.
```

- **change: [low mid upper]** — percentage change from the previous run. Negative = faster.
- **p value** — statistical significance. `p < 0.05` means the change is real, not noise.
- **Verdict** — one of:
  - `Performance has improved.` — statistically significant speedup
  - `Performance has regressed.` — statistically significant slowdown
  - `No change in performance detected.` — difference is within noise
  - `Change within noise threshold.` — small but statistically significant change that's likely just measurement variance

#### What the benchmark names mean

The naming convention is `group/variant/parameter`:

```
score_candidates/200          — score 200 candidates (pure CPU)
fts5_search/q=single_word/10000  — FTS5 search for "cargo" in 10k-row DB
empty_query/db_size/50000     — empty query on 50k-row DB
search_and_score/q=multi_word/1000 — full pipeline for "git commit" in 1k-row DB
hybrid_search/q=semantic_only/2000 — FTS5+vector search for "compile the project" in 2k-row DB
embedding_inference/query/short   — embed() call for a short query
```

#### HTML reports

Criterion generates HTML reports with plots in `target/criterion/`. Open the index:

```bash
open target/criterion/report/index.html   # macOS
xdg-open target/criterion/report/index.html  # Linux
```

Each benchmark gets a page with:

- **PDF/CDF plots** — distribution of iteration times
- **Regression plot** — iteration time vs. sample size (should be flat)
- **Comparison violin plot** — current vs. previous run (if available)

#### Tips for stable results

- Close browsers, Slack, Docker, etc. — background CPU usage adds noise.
- Run twice: the first run establishes a baseline, the second gives you a meaningful comparison.
- Use `-- 'pattern'` to run only the benchmarks you care about instead of the full suite.
- If numbers are noisy, increase measurement time: edit the `group.measurement_time(Duration::from_secs(N))` calls in the benchmark source.

### Reference numbers

MacBook (Apple Silicon), MongoDB 8.2.9 local. Your results will vary.

**Search latency (retrieval + scoring):**

| Operation                 | SQLite 1k | SQLite 10k | SQLite 50k | MongoDB 5k | Mongo pipeline 5k |
| ------------------------- | --------- | ---------- | ---------- | ---------- | ----------------- |
| Single word (`cargo`)     | 146us     | 907us      | 4.6ms      | 2.1ms      | 2.7ms             |
| Multi word (`git commit`) | 81us      | 352us      | 1.6ms      | 3.7ms      | 4.7ms             |
| Empty query               | 91us      | 407us      | 1.8ms      | 2.8ms      | 4.7ms             |
| No-match query            | 24us      | 23us       | 23us       | 114us      | 412us             |

**Write operations:**

| Operation         | SQLite | MongoDB |
| ----------------- | ------ | ------- |
| Save command      | 27us   | 69us    |
| Record transition | 11us   | 76us    |

**Scoring engine (pure CPU, no DB):**

| Candidates | Time  |
| ---------- | ----- |
| 10         | 15us  |
| 200        | 282us |
| 1000       | 1.5ms |

**Pipeline vs Rust scoring (MongoDB 5k, same query):**

| Path                                 | Time  |
| ------------------------------------ | ----- |
| MongoDB pipeline (all scoring in DB) | 2.8ms |
| MongoDB retrieval + Rust scoring     | 2.3ms |

**Embedding inference (+ `accelerate` on macOS):**

| Query length                              | Time  |
| ----------------------------------------- | ----- |
| Short (`cargo`)                           | 3.0ms |
| Medium (`git commit -m 'fix'`)            | 5.0ms |
| Long (`docker compose ... up -d --build`) | 6.4ms |

All search paths complete well under 10ms at typical data sizes. The 100ms ghost-text debounce provides ample headroom. Embedding model inference (~3-6ms) is the largest single cost when enabled.

## Debug Server

The debug server provides an interactive web UI for exploring the scoring engine.

```bash
# Start with default backend (SQLite)
command-rec demo --port 3000

# With MongoDB pipeline scoring toggle
cargo build --release --features mongo-pipeline
command-rec demo --port 3000
```

Open `http://localhost:3000`. Features:

- Live search with configurable context (repo, cwd, previous command)
- Per-signal score breakdown table with color coding
- Weight sliders for instant re-ranking (no DB round-trip)
- Raw DB query inspector
- Pre-scoring candidate viewer
- (With `mongo-pipeline` + MongoDB) Toggle between Rust and MongoDB pipeline scoring

## Project Structure

```
command-recommendation/
├── Cargo.toml                          # Workspace config
├── README.md
│
├── crates/
│   ├── shared/                         # Core library
│   │   ├── Cargo.toml
│   │   ├── src/
│   │   │   ├── lib.rs                  # Public exports (re-exports from all sub-modules)
│   │   │   ├── config.rs               # TOML config parsing, ScoringWeights
│   │   │   ├── types.rs                # Command, SearchQuery, Recommendation, CommandCandidate
│   │   │   ├── ipc.rs                  # IPC message types (JSON protocol)
│   │   │   ├── session.rs              # Session ID generation
│   │   │   ├── embedder.rs             # Embedder trait + SentenceEmbedder (candle)
│   │   │   ├── import.rs               # Shell history import (zsh/bash/fish)
│   │   │   │
│   │   │   ├── storage/                # Storage backends
│   │   │   │   ├── mod.rs              # HistoryStore trait, StorageError, Transition
│   │   │   │   ├── sqlite.rs           # SQLite backend (FTS5 + sqlite-vec)
│   │   │   │   └── mongodb.rs          # MongoDB backend ($text + $vectorSearch)
│   │   │   │
│   │   │   └── scoring/                # Scoring strategies
│   │   │       ├── mod.rs              # 7-signal Rust scoring engine
│   │   │       └── pipeline.rs         # MongoDB aggregation pipeline scoring (mongo-pipeline feature)
│   │   │
│   │   └── benches/
│   │       └── benchmarks.rs           # Criterion benchmarks (SQLite, MongoDB, pipeline, embeddings)
│   │
│   └── daemon/                         # CLI binary + servers
│       ├── Cargo.toml
│       └── src/
│           ├── main.rs                 # CLI parsing (start/stop/status/import/demo) + lifecycle
│           ├── daemon.rs               # Socket server, connection handling, prune task
│           ├── handler.rs              # IPC request handlers (search, capture, predict)
│           ├── demo_server.rs          # axum HTTP debug server
│           └── demo.html               # Embedded frontend (vanilla HTML/CSS/JS)
│
├── plugins/
│   ├── command-rec.zsh                 # Zsh plugin (capture, overlay, ghost text)
│   ├── command-rec.bash                # Bash plugin
│   └── command-rec.fish                # Fish plugin
│
└── docs/
    ├── DEVELOPMENT.md                  # This file
    ├── scoring-signals.md              # Deep dive on the 7 scoring signals
    └── mongodb-architecture.md         # MongoDB schema, Vector Search, Aggregation Pipeline
```

## Feature Flags

| Flag                | What it enables                                                                                                            |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| `neural-embeddings` | Sentence-transformer model, sqlite-vec virtual table, embedding computation on save/search                                 |
| `accelerate`        | Apple Accelerate framework for faster model inference (macOS only, must combine with `neural-embeddings`)                  |
| `mongo-pipeline`    | MongoDB aggregation pipeline scoring — all 7 signals computed inside MongoDB. Adds pipeline toggle to the debug server UI. |
