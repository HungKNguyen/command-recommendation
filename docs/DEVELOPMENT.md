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

See [BENCHMARK.md](./BENCHMARK.md) for how to run benchmarks, what's measured, query types, DB sizes, output interpretation, and current reference numbers.

After running `cargo bench`, refresh the reference-numbers tables in `BENCHMARK.md` with:

```bash
cargo run --release --bin update_bench_docs
```

The binary reads `target/criterion/*/new/estimates.json` and rewrites the section between the sentinel HTML comments in `BENCHMARK.md`. It's idempotent; cells with no recent measurement render as `—`.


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
