# command-rec

A context-aware terminal command recommendation engine. It learns your command patterns per project and suggests what you'll run next.

Unlike shell history search (`Ctrl-R`), command-rec ranks commands by **project context** — same repo, same directory, recency, frequency, and command sequences (Markov chains). With the `neural-embeddings` feature, both backends gain **semantic search** via sentence-transformer embeddings.

## How It Works

```
Shell Plugin (zsh/bash/fish)
    ↕ UNIX socket (JSON)
Recommendation Daemon (Rust)
    ↕
SQLite (local) or MongoDB (local or Atlas)
```

Every command you run is captured with metadata (cwd, git repo, exit code, session). The daemon scores recommendations using configurable weighted signals (see `[scoring]` in config):
- **Repo/directory matching** — commands from the same project rank higher
- **Recency/frequency** — recent and frequently-used commands score higher
- **Markov chains** — learns command sequences (e.g., `git pull` → `npm install`)
- **Fuzzy text matching** — partial and prefix matches against the query
- **Embedding similarity** (with `neural-embeddings` feature) — find commands by intent, not just text

## Quick Start

### 1. Build

```bash
# Standard build (text search + heuristics, no embeddings)
cargo build --release

# With neural embeddings (adds semantic search via all-MiniLM-L6-v2)
cargo build --release --features neural-embeddings
```

The binary is at `target/release/command-rec`.

On first run with `neural-embeddings`, the daemon downloads the model weights (~91MB) from Hugging Face Hub. They are cached in `~/.cache/huggingface/hub/` for subsequent runs.

### 2. Install the shell plugin

**zsh** — add to `~/.zshrc`:
```bash
source /path/to/command-recommendation/plugins/command-rec.zsh
```

**bash** — add to `~/.bashrc`:
```bash
source /path/to/command-recommendation/plugins/command-rec.bash
```

**fish** — copy to conf.d or add to `config.fish`:
```fish
source /path/to/command-recommendation/plugins/command-rec.fish
```

### 3. Start the daemon

```bash
command-rec start
```

The daemon starts in the background. The shell plugin will also auto-start it if needed.

### 4. Use it

- **Ctrl-G** — opens the search overlay with your most recent commands, ranked by context. Type to filter, arrow keys to navigate, Enter to select, Escape to cancel.
- **Tab** — accepts a post-command prediction (shown after each command you run) or a prefix suggestion.
- **Right arrow** — accepts inline ghost-text suggestion while typing.
- Just use your terminal normally — commands are captured automatically.

## Commands

```bash
command-rec start       # Start the daemon in background
command-rec stop        # Stop the daemon
command-rec status      # Show daemon status, backend, command count
command-rec import      # Import existing shell history
```

### Import existing history

Bootstrap the system with your existing shell history:

```bash
# Auto-detect and import all found history files
command-rec import

# Import from a specific shell
command-rec import --shell zsh
command-rec import --shell bash
command-rec import --shell fish
```

Import is idempotent — running it twice won't create duplicates.

## Configuration

Config file: `~/.config/command-rec/config.toml`

```toml
# Storage backend: "sqlite" (default) or "mongodb"
backend = "sqlite"

# SQLite database path
sqlite_db_path = "~/.config/command-rec/history.db"

# MongoDB connection string (required if backend = "mongodb")
# Works with local MongoDB, local Atlas deployments, or Atlas cloud
# mongodb_connection_string = "mongodb://localhost:27017"

# MongoDB database name (default: "command_rec")
# mongodb_database_name = "command_rec"

# UNIX socket path for daemon IPC
socket_path = "~/.config/command-rec/daemon.sock"

# Keybinding for the search overlay (default: ctrl-g)
keybinding = "ctrl-g"

# Debounce interval for prefix predictions in milliseconds (default: 100)
debounce_ms = 100

# Scoring weights — tune how recommendations are ranked.
# Higher weight = more influence on the final score.
[scoring]
repo_weight = 3.0              # Boost for commands from the same git repo
cwd_weight = 2.0               # Boost for commands from the same directory
recency_weight = 1.5            # Boost for recently-run commands
frequency_weight = 1.0          # Boost for frequently-run commands
fuzzy_match_weight = 1.5        # Boost for fuzzy text match against query
markov_weight = 2.5             # Boost for Markov chain (command sequence) match
embedding_weight = 2.0          # Boost for embedding similarity (neural-embeddings only)
recency_half_life_hours = 24.0  # How fast recency decays (lower = faster decay)
candidate_pool_size = 200       # Candidates fetched from DB before scoring (all modes)

# Data retention — automatic cleanup of old commands.
[retention]
max_commands = 50000    # Keep at most this many commands (0 = unlimited)
max_age_days = 365      # Delete commands older than this (0 = unlimited)
prune_interval_hours = 24  # How often the daemon checks for pruning (0 = disabled)

# Feature toggles — enable/disable shell plugin behaviors.
[features]
enable_overlay = true       # Ctrl-G search overlay
enable_predictions = true   # Post-command predictions (hint line after each command)
enable_ghost_text = true    # Inline prefix suggestions as you type
```

If the config file doesn't exist, sensible defaults are used (SQLite backend, `ctrl-g` keybinding). All sections and keys are optional — omitted values use their defaults shown above.

## Backends

### SQLite (default)

Zero-setup, fully offline. Stores everything in a single file. Supports:
- FTS5 full-text search
- Heuristic scoring (repo, cwd, recency, frequency, fuzzy match)
- Markov chain sequence prediction
- Vector search via sqlite-vec (with `neural-embeddings` feature)

### MongoDB

Everything SQLite offers, with MongoDB as the storage engine. Supports:
- Text search via MongoDB text indexes
- All the same heuristic scoring signals
- `$vectorSearch` for semantic similarity (with `neural-embeddings` feature)

MongoDB can run locally or on Atlas:

**Local MongoDB** (simplest):
```bash
# Install and start MongoDB Community Edition 7.0+
brew install mongodb-community
brew services start mongodb-community
```

**Local Atlas deployment** (includes vector search support):
```bash
brew install mongodb-atlas
atlas deployments setup --type local
```

**Atlas cloud**: Use your Atlas connection string in `config.toml`.

When using MongoDB with `neural-embeddings`, create a vector search index:
```bash
# For local Atlas deployments:
atlas deployments search indexes create --deployment <name> \
  --db command_rec --collection commands \
  --file vector-index.json
```

Where `vector-index.json` contains:
```json
{
  "name": "embedding_index",
  "type": "vectorSearch",
  "definition": {
    "fields": [{
      "type": "vector",
      "path": "embedding",
      "numDimensions": 384,
      "similarity": "cosine"
    }]
  }
}
```

## Neural Embeddings Feature

Build with `--features neural-embeddings` to enable semantic search on both backends:

- **Model**: `sentence-transformers/all-MiniLM-L6-v2` (384-dim embeddings)
- **Framework**: Candle (pure Rust, no Python/ONNX needed)
- **SQLite vector index**: sqlite-vec (vec0 virtual table, stored inside the database file)
- **First-run download**: ~91MB model weights, cached in `~/.cache/huggingface/hub/`
- **Latency**: ~5-15ms per embedding on CPU
- **Binary size**: +5-15MB

Without this feature, the daemon uses text search + heuristic scoring only (no embedding computation, no model download).

## Interaction Modes

Each mode can be independently enabled/disabled in the `[features]` config section.

### Ctrl-G Search (`enable_overlay`)

Press Ctrl-G (or your configured keybinding) to open a full-screen overlay. It immediately shows your most recent commands, re-ranked by the scoring engine for your current context (repo, directory, Markov chain). Type to filter with fuzzy matching.

Each result shows:
- Command text
- Repository name (if different from current)
- Relative timestamp (e.g., "2h ago")

### Post-command Predictions (`enable_predictions`)

After each command, the system predicts likely next commands based on Markov chains and shows them as a hint line below the prompt. Press Tab on an empty prompt to accept the top prediction.

### Prefix Predictions / Ghost Text (`enable_ghost_text`)

As you type, ghost text appears showing the top suggestion matching your prefix. Press Tab or Right arrow to accept, or keep typing to refine. The debounce interval (`debounce_ms`) controls how frequently the daemon is queried.

## Dependencies

The shell plugins use one of these for UNIX socket communication (checked in order):
- `socat` (recommended, most reliable)
- `zsh/net/socket` module (zsh only, built-in)
- `perl` with `IO::Socket::UNIX`
- `python3` with `socket` module

For the search overlay's JSON parsing:
- `python3` (preferred, includes relative timestamps)
- `perl` with `JSON::PP` (fallback)

## Architecture

```
command-recommendation/
├── crates/
│   ├── shared/          # Core library
│   │   └── src/
│   │       ├── config.rs       # TOML config parsing
│   │       ├── types.rs        # Command, SearchQuery, Recommendation
│   │       ├── storage.rs      # HistoryStore trait
│   │       ├── sqlite_store.rs # SQLite backend (FTS5 + USearch HNSW)
│   │       ├── mongodb_store.rs# MongoDB backend ($text + $vectorSearch)
│   │       ├── scoring.rs      # Heuristic + Markov + embedding scoring
│   │       ├── ipc.rs          # IPC message types (JSON protocol)
│   │       ├── session.rs      # Session ID generation
│   │       ├── import.rs       # Shell history import (zsh/bash/fish)
│   │       └── embedder.rs     # Embedder trait + SentenceEmbedder (candle)
│   └── daemon/          # CLI + daemon binary
│       └── src/main.rs  # start/stop/status/import + socket server
├── plugins/
│   ├── command-rec.zsh  # zsh plugin
│   ├── command-rec.bash # bash plugin
│   └── command-rec.fish # fish plugin
└── Cargo.toml           # Workspace config
```

## License

MIT
