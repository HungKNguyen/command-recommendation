# PRD: Terminal Workflow Recommendation Engine

## Introduction/Overview

A developer utility that improves terminal command recall and workflow efficiency by providing context-aware command recommendations directly inside existing shells. It solves a practical day-to-day problem: developers repeatedly forget long commands, repo-specific workflows, debugging commands, and build/deploy sequences.

Instead of replacing the terminal, the system integrates seamlessly into existing shells (zsh, bash, fish) via shell plugins, a lightweight local Rust daemon, and a pluggable storage backend:

- **SQLite** — local-only, zero-setup, heuristic + Markov chain scoring
- **MongoDB (Atlas)** — everything SQLite offers, plus vector embedding-based semantic search via Atlas Vector Search

The key differentiator over existing tools (Atuin, McFly, fzf) is **project-aware reranking**, **workflow-aware recommendations**, and **contextual intelligence** — not just better grep for shell history.

---

## Goals

- Help developers quickly rediscover previously used commands within the context of a specific project/repository
- Provide sub-50ms suggestion latency with minimal shell slowdown and low memory overhead
- Support two storage backends: SQLite for local-only usage (zero-setup) and MongoDB Atlas for when embedding-based semantic search is desired
- Deliver heuristic + Markov chain scoring on both backends, with vector/embedding-based semantic search as a MongoDB-exclusive feature
- Support zsh, bash, and fish shells equally in the first release
- Reduce developer reliance on Google/AI for forgotten commands

---

## User Stories

### US-001: Shell command capture (zsh)
**Description:** As a developer using zsh, I want my executed commands to be automatically captured with context so the system can recommend them later.

**Acceptance Criteria:**
- [ ] zsh plugin hooks into `precmd`/`preexec` to capture commands
- [ ] Each captured event includes: command, cwd, git repo (if any), timestamp, exit code, shell session ID
- [ ] Plugin communicates with daemon over UNIX socket
- [ ] Capture adds < 5ms latency to shell prompt
- [ ] Typecheck/lint passes

### US-002: Shell command capture (bash)
**Description:** As a developer using bash, I want the same command capture functionality available in zsh.

**Acceptance Criteria:**
- [ ] bash plugin hooks into `PROMPT_COMMAND`/`DEBUG` trap to capture commands
- [ ] Same metadata captured as zsh plugin (command, cwd, git repo, timestamp, exit code, session ID)
- [ ] Plugin communicates with daemon over UNIX socket
- [ ] Capture adds < 5ms latency to shell prompt
- [ ] Typecheck/lint passes

### US-003: Shell command capture (fish)
**Description:** As a developer using fish, I want the same command capture functionality available in zsh and bash.

**Acceptance Criteria:**
- [ ] fish plugin uses event handlers (`fish_preexec`/`fish_postexec`) to capture commands
- [ ] Same metadata captured as other shells
- [ ] Plugin communicates with daemon over UNIX socket
- [ ] Capture adds < 5ms latency to shell prompt
- [ ] Typecheck/lint passes

### US-004: Recommendation daemon
**Description:** As a developer, I want a lightweight background daemon that processes my command history and serves recommendations so that suggestions are fast and don't block my shell.

**Acceptance Criteria:**
- [ ] Rust daemon starts on first shell plugin connection or via explicit start command
- [ ] Listens on a UNIX socket for IPC
- [ ] Accepts command capture events and persists them via the configured storage backend
- [ ] Accepts recommendation queries and returns ranked results within 50ms
- [ ] Graceful shutdown on SIGTERM/SIGINT
- [ ] Low memory footprint (< 50MB RSS under normal usage)
- [ ] Typecheck/lint passes

### US-005: SQLite storage backend (local-only)
**Description:** As a developer, I want a zero-setup local storage backend so I can use the tool without any external dependencies.

**Acceptance Criteria:**
- [ ] Implements `HistoryStore` trait (save command, search commands, get session history)
- [ ] Uses FTS5 for full-text search on commands
- [ ] Indexes on cwd, repo, timestamp, and command prefix
- [ ] Single-file database in `~/.config/command-rec/history.db` (or XDG-compliant path)
- [ ] Supports heuristic scoring and Markov chain queries
- [ ] No external dependencies required — works fully offline
- [ ] Typecheck/lint passes

### US-006: MongoDB Atlas storage backend (with embeddings)
**Description:** As a developer, I want a MongoDB Atlas backend so I get all the same features as SQLite plus vector embedding-based semantic search for finding commands by intent.

**Acceptance Criteria:**
- [ ] Implements the same `HistoryStore` trait as SQLite backend
- [ ] Stores command documents with full metadata (repo, cwd, command, timestamp, session_id, exit_code)
- [ ] Supports heuristic scoring and Markov chain queries (same as SQLite)
- [ ] Generates command embeddings at capture time and stores them in the document
- [ ] Uses MongoDB Atlas Vector Search for semantic similarity queries
- [ ] Embedding similarity score is blended into the ranking formula alongside heuristic and Markov scores
- [ ] Typecheck/lint passes

### US-007: Storage abstraction layer
**Description:** As a developer, I want a pluggable storage abstraction so both SQLite and MongoDB backends are interchangeable via configuration.

**Acceptance Criteria:**
- [ ] `HistoryStore` trait defines: `save_command`, `search_commands`, `get_session_history`
- [ ] Daemon reads backend choice from config file (`~/.config/command-rec/config.toml`)
- [ ] Switching backends requires only a config change, no code changes
- [ ] Typecheck/lint passes

### US-008: Heuristic recommendation scoring
**Description:** As a developer, I want commands ranked by contextual relevance so that the most useful suggestions appear first.

**Acceptance Criteria:**
- [ ] Scoring formula combines: repo match, cwd match, recency, frequency, fuzzy text match
- [ ] Commands from the same repo score significantly higher than global commands
- [ ] Commands from the same cwd score higher than same-repo-different-cwd
- [ ] Recent commands score higher than old commands (exponential decay)
- [ ] Frequently used commands score higher than rare ones
- [ ] Fuzzy text match score based on query similarity
- [ ] Typecheck/lint passes

### US-009: Markov chain sequence prediction
**Description:** As a developer, I want the system to learn common command sequences so it can predict what I'll run next based on what I just ran.

**Acceptance Criteria:**
- [ ] System tracks command-to-command transitions (bigrams) per repo
- [ ] After running `git pull`, if `npm install` commonly follows, it should be suggested
- [ ] Sequence score is blended into the overall ranking formula as a medium-weight signal
- [ ] Transition table is updated incrementally as new commands are captured
- [ ] Typecheck/lint passes

### US-010: Vector search via MongoDB Atlas
**Description:** As a developer using the MongoDB Atlas backend, I want semantic search so I can find commands by intent, not just text match.

**Acceptance Criteria:**
- [ ] Commands are embedded using a lightweight local embedding model at capture time
- [ ] Search queries are embedded and matched against stored embeddings via Atlas Vector Search
- [ ] Semantic similarity score is blended into the ranking formula alongside heuristic and Markov scores
- [ ] Feature is exclusive to the MongoDB Atlas backend; SQLite users get heuristic + Markov only
- [ ] Typecheck/lint passes

### US-011: Custom keybinding for recommendations
**Description:** As a developer, I want a dedicated keybinding (default: Ctrl-G) to trigger the recommendation UI so it doesn't conflict with existing Ctrl-R or fzf bindings.

**Acceptance Criteria:**
- [ ] Pressing Ctrl-G opens a fuzzy search overlay in the terminal
- [ ] Overlay shows ranked command recommendations for the current context (repo, cwd)
- [ ] User can type to filter results with fuzzy matching
- [ ] Selecting a result inserts the command into the shell prompt
- [ ] Pressing Escape closes the overlay without inserting
- [ ] Keybinding is configurable via config file
- [ ] Works in zsh, bash, and fish
- [ ] Typecheck/lint passes

### US-012: Session tracking
**Description:** As a developer, I want commands grouped by session so the system understands workflow sequences within a single work session.

**Acceptance Criteria:**
- [ ] Each shell instance gets a unique session ID on startup
- [ ] Session ID is passed with every captured command
- [ ] Daemon can retrieve full ordered history for a session
- [ ] Session boundaries inform Markov chain training (no cross-session transitions)
- [ ] Typecheck/lint passes

### US-013: Existing shell history import
**Description:** As a developer, I want to import my existing shell history so the system is useful from day one without a cold-start problem.

**Acceptance Criteria:**
- [ ] CLI command: `command-rec import` reads from `~/.zsh_history`, `~/.bash_history`, and/or fish history
- [ ] Imported commands get default metadata (no repo/cwd context, timestamp if available)
- [ ] Import is idempotent (running twice doesn't create duplicates)
- [ ] Typecheck/lint passes

### US-014: Daemon lifecycle management
**Description:** As a developer, I want simple commands to manage the daemon so I can start, stop, and check its status.

**Acceptance Criteria:**
- [ ] `command-rec start` starts the daemon (or reports already running)
- [ ] `command-rec stop` shuts down the daemon gracefully
- [ ] `command-rec status` reports whether daemon is running, which backend is active, and command count
- [ ] Shell plugins auto-start the daemon if not running
- [ ] Typecheck/lint passes

---

## Functional Requirements

- FR-1: The system must capture every executed command with metadata (command text, cwd, git repo, timestamp, exit code, session ID) via shell plugins for zsh, bash, and fish
- FR-2: The system must persist captured commands via a pluggable storage backend, selected by configuration: SQLite for local-only usage, MongoDB Atlas for embedding-enhanced usage
- FR-3: The SQLite backend must use FTS5 for full-text search and maintain indexes on cwd, repo, timestamp, and command prefix. It supports heuristic + Markov chain scoring
- FR-4: The MongoDB Atlas backend must support all SQLite scoring features plus store command embeddings and use Atlas Vector Search for semantic similarity queries
- FR-5: The recommendation engine must score commands using a weighted formula: repo match + cwd match + recency + frequency + fuzzy text match + Markov sequence score. On MongoDB Atlas, embedding similarity is added as an additional signal
- FR-6: The daemon must serve recommendation queries over a UNIX socket with < 50ms p95 latency
- FR-7: A dedicated keybinding (default Ctrl-G, configurable) must open a fuzzy search overlay showing ranked recommendations
- FR-8: The overlay must support fuzzy filtering, selection (Enter to insert into prompt), and dismissal (Escape)
- FR-9: The system must track command-to-command transitions per repo for Markov chain sequence prediction
- FR-10: The system must support importing existing shell history from `~/.zsh_history`, `~/.bash_history`, and fish history files
- FR-11: The CLI must provide `start`, `stop`, `status`, and `import` subcommands for daemon and data management
- FR-12: Shell plugins must add < 5ms latency to the shell prompt
- FR-13: The daemon must use < 50MB RSS under normal usage

---

## Search Engine Behavior by Backend and Interaction Mode

### Ctrl-G Search (explicit, user-initiated)

The user presses Ctrl-G, an overlay opens, and they type a query.

**SQLite (local):**
1. **Text retrieval** — FTS5 full-text search + fuzzy matching against stored commands
2. **Ranking** — Results scored by:
   - Repo match (same repo = big boost)
   - CWD match (same directory = medium boost)
   - Recency (exponential decay)
   - Frequency (how often the command has been run)
   - Fuzzy text similarity to query
   - Markov boost (if the previous command commonly precedes a result, bump it up)
3. **Limitation** — The user must type something that textually resembles the command. Typing "start containers" will not find `docker compose up`.

**MongoDB Atlas:**
1. **Everything SQLite does** — same text retrieval and heuristic ranking
2. **Plus semantic retrieval** — the query is embedded and compared against stored command embeddings via Atlas Vector Search
3. **Result** — typing "start containers" *can* match `docker compose up` because the embeddings capture intent, not just text
4. **Score blending** — final rank = heuristic score + Markov score + embedding similarity score (weighted)

#### Ctrl-G signal comparison

| Signal | SQLite | MongoDB Atlas |
|---|---|---|
| FTS5 / fuzzy text match | Yes | Yes |
| Repo/CWD match | Yes | Yes |
| Recency/frequency | Yes | Yes |
| Markov sequence boost | Yes | Yes |
| Semantic similarity | No | Yes |

---

### Autocomplete (passive, context-triggered)

The user is typing or has just finished a command. Suggestions appear proactively. There are two sub-triggers:

#### A. Post-command prediction

The user just ran a command; the system predicts what comes next.

**SQLite:**
- Markov chain lookup: "after `git pull` in this repo, you usually run `npm install`"
- Weighted by repo context and frequency
- Pure statistical — based on observed command sequences in the user's history

**MongoDB Atlas:**
- Same Markov prediction as SQLite
- Plus: embed the previous command and find semantically similar commands that commonly follow related commands across the user's history
- Example: the user ran `cargo build` for the first time in a new Rust project. No Markov data exists yet for this repo, but across other repos, commands semantically similar to "build" are often followed by "test" or "run" — so it suggests `cargo test`
- This enables **cross-repo knowledge transfer** for new projects with no local history

#### B. Prefix prediction

The user is actively typing; the system suggests completions.

**SQLite:**
- Prefix match against commands in this repo/cwd
- Ranked by frequency + recency + Markov context
- Example: typing `git` suggests `git commit -m` because that is the most frequent git command in this repo

**MongoDB Atlas:**
- Same prefix matching as SQLite
- Plus: as the typed prefix gets longer, it can embed the partial input and boost results that are semantically close
- Less impactful here than in Ctrl-G mode since prefix matching is already strong for autocomplete

#### Autocomplete summary

| Capability | SQLite | MongoDB Atlas |
|---|---|---|
| Post-command Markov prediction | Yes | Yes |
| Post-command semantic inference | No | Yes (cross-repo knowledge transfer) |
| Prefix match + frequency/recency | Yes | Yes |
| Prefix semantic boost | No | Yes (marginal benefit) |

---

### When to choose which backend

- **SQLite** is strong when the user roughly remembers the command text, or has enough history in the current repo for Markov chains to be effective
- **MongoDB Atlas** adds value when the user remembers the intent but not the exact words, or when working in a new repo where the system can transfer knowledge from semantically similar workflows in other repos

---

## Non-Goals (Out of Scope)

- Not a new terminal emulator
- Not a full TUI dashboard
- Not a cloud-first analytics platform
- Not an LLM chat assistant or semantic web search engine
- No priority-based notifications or reminders
- No inline ghost-text rendering in MVP — autocomplete predictions are served via the overlay/dropdown, not as ghost text in the prompt (ghost text is a stretch goal for a future phase)
- No cloud sync in MVP
- No collaborative/shared recommendation models in MVP
- No local MongoDB support — MongoDB backend targets Atlas specifically for vector search capabilities
- No automatic command correction (unlike "The Fuck")

---

## Design Considerations

- The Ctrl-G overlay UI should be minimal and fast — similar to fzf's interface but with ranked results and context indicators (repo name, recency badge)
- Each result row should show: command text, repo name (if different from current), relative timestamp
- The overlay should feel native to the terminal, not like a separate application

---

## Technical Considerations

- **Daemon language:** Rust — for low latency, low memory, strong async (tokio), and good SQLite (`rusqlite`) / MongoDB (`mongodb` crate) support. Lightweight ML via `candle` crate if needed for local embeddings
- **Shell plugins:** Separate implementations per shell (zsh ZLE widget, bash readline/PROMPT_COMMAND, fish event handlers) with a shared IPC protocol
- **IPC:** UNIX domain socket with a simple JSON or MessagePack protocol
- **Config:** TOML file at `~/.config/command-rec/config.toml`
- **Storage abstraction:** Rust trait `HistoryStore` with two implementations — SQLite (local-only) and MongoDB Atlas (with embeddings)
- **Embeddings (MongoDB Atlas only):** Use a lightweight local model (e.g., via `candle`) to generate command embeddings at capture time. Store in MongoDB Atlas documents and query via Atlas Vector Search. SQLite users get heuristic + Markov scoring only
- **Markov chains:** Stored as transition count tables (bigrams) per repo, updated incrementally
- **Shell history import:** Parse standard history file formats; handle timestamps where available (zsh extended history)
- **Dependencies:** Minimize external runtime dependencies — the daemon should be a single static binary

---

## Success Metrics

- User can recover a project-specific command in < 3 interactions (type partial text, see ranked results, select)
- Recommendations are repo-relevant: top-3 results include the correct command > 80% of the time for previously-used commands
- Sub-50ms p95 suggestion latency from keypress to results displayed
- Shell plugin adds < 5ms to prompt rendering
- Daemon RSS < 50MB under normal usage (10k+ stored commands)
- Existing shell history import completes in < 30 seconds for histories up to 100k entries
- Lower reliance on Google/AI for forgotten commands (qualitative, measured via user feedback)

---

## Open Questions

- What lightweight embedding model should be used for MongoDB vector search? (e.g., a small sentence-transformers model via candle, or delegate to a MongoDB-side model?)
- Should the Markov chain model use bigrams only, or also trigrams for better sequence prediction?
- Should the config support per-repo backend overrides (e.g., SQLite for solo projects, MongoDB Atlas for team projects)?
- What is the right exponential decay constant for recency scoring?
- Should the daemon support hot-reloading config changes, or require a restart?
- How should the system handle multiple shells open in the same repo simultaneously (session isolation vs. cross-session awareness)?
