# Plan: Full-replay backtest for scoring weight tuning

## Context

We want to tune scoring weights empirically, but the right notion of correctness is **"what would have happened if these weights were active at the time of the query."** That means the backtest must replay each historical request against the database state *as it was at that request's timestamp* — not against a frozen snapshot of candidates we happened to log. Otherwise we can't tune anything that affects retrieval (candidate_pool_size, prefix_only behavior, half-life's effect on which commands enter the pool) and we lock in whatever the pool was on the day we shipped logging.

The hard part is Markov. Commands have timestamps, so the `commands` table is naturally point-in-time queryable (filter by `timestamp < T`). Transitions are stored as aggregate counts (`UPDATE … SET count = count + 1`), which destroys history — there's no way to ask "what was the count at time T" from the current schema. We fix this by adding an append-only `transition_events` table that records every observed (from, to) pair with a timestamp. At backtest time, the aggregate is rematerialized from events ≤ T.

Confirmed choices (from the user):
- Telemetry defaults **off** (opt-in via `[telemetry] enabled = true`).
- Log **both positives and negatives** (rows where the captured command was not a candidate still go in the log).
- Optimizer is an **in-tree Rust binary**, no Python dep.
- **Full replay** is the goal — not "log candidates and re-rank." That changes the schema (no candidates_json) and requires the new `transition_events` table.

---

## What gets captured at runtime

### `recommendation_log` (one row per closed-loop event)

```sql
CREATE TABLE IF NOT EXISTS recommendation_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_ts TEXT NOT NULL,          -- moment the user triggered the suggestion
    session_id TEXT NOT NULL,
    mode TEXT NOT NULL,                -- 'search_overlay' | 'ghost_text' | 'predict_next'
    query TEXT NOT NULL,
    repo TEXT NOT NULL DEFAULT '',
    cwd TEXT NOT NULL DEFAULT '',
    previous_command TEXT NOT NULL DEFAULT '',
    captured_command TEXT,             -- the next command in the session, or NULL if none in window
    capture_ts TEXT                    -- timestamp of the captured command
);
CREATE INDEX IF NOT EXISTS idx_reclog_request_ts ON recommendation_log(request_ts);
CREATE INDEX IF NOT EXISTS idx_reclog_mode ON recommendation_log(mode);
```

This is **just the user-side signal** — what they were given the chance to accept, and what they actually ran. No candidate pool, no signal values, nothing derived. Backtest reconstructs all of that from point-in-time DB state.

Negative rows (`captured_command IS NOT NULL` but doesn't match any candidate at backtest time) are computed during backtest, not at request time — we don't even need to know it was a negative when we log.

### `transition_events` (append-only Markov log)

```sql
CREATE TABLE IF NOT EXISTS transition_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts TEXT NOT NULL,
    repo TEXT NOT NULL DEFAULT '',
    cwd TEXT NOT NULL DEFAULT '',
    from_command TEXT NOT NULL,
    to_command TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_trans_events_ts ON transition_events(ts);
CREATE INDEX IF NOT EXISTS idx_trans_events_from ON transition_events(repo, cwd, from_command);
```

Every time `record_transition` writes today, also append one event here. The aggregate `transitions` table stays as-is (fast read path for live scoring); events are the audit trail used only by backtest.

Growth: ~1 event per captured command. At 200 commands/day that's 73k/year — well within reach of the existing retention prune (extend `prune_commands` to also prune events older than `max_age_days` or capped by row count).

## Capture rule (closed-loop pairing)

The "captured_command" join is done at *log* time, in the daemon, the same way as before — we just don't log the candidate pool. In `handler.rs`:

- A new `Arc<Mutex<HashMap<session_id, PendingRec>>>` parallel to `SessionTracker`. `PendingRec` is light: `{ request_ts, mode, query, repo, cwd, previous_command }` — no candidates.
- On `SearchRequest` / `PredictNext`: overwrite the session's `PendingRec`. (Ghost text fires per keystroke; only the latest is paired with the eventual capture.)
- On `CaptureCommand`: look up `PendingRec`. If within `pairing_window_seconds` (default 60), write a row with `captured_command` + `capture_ts`. Drop the pending entry either way.
- Window exceeded → no row (treated as "user walked away" — we don't want noise).
- Mode disambiguation: thread a `RequestKind { SearchOverlay, GhostText, PredictNext }` into `handle_search_request` so the log records which mode the user was in.

Gate the whole thing behind `config.telemetry.enabled`. When disabled, neither the in-memory map nor the writes happen.

## Config

`TelemetryConfig` in `crates/shared/src/config.rs`, mirroring `RetentionConfig`:

```toml
[telemetry]
enabled = false                  # opt-in
pairing_window_seconds = 60
max_log_rows = 100000            # recommendation_log cap
max_transition_events = 200000   # transition_events cap (~2-3 years at typical use)
```

Wire into `Config` + its `Default`.

## Storage trait additions

`crates/shared/src/storage/mod.rs`:

```rust
async fn log_recommendation(&self, entry: &RecommendationLogEntry) -> Result<(), StorageError>;
async fn record_transition_event(&self, ts: DateTime<Utc>, repo: &str, cwd: &str,
                                  from: &str, to: &str) -> Result<(), StorageError>;
async fn read_recommendation_log(&self, mode: Option<&str>) -> Result<Vec<RecommendationLogEntry>, StorageError>;
async fn prune_recommendation_log(&self, max_rows: u64) -> Result<u64, StorageError>;
async fn prune_transition_events(&self, max_rows: u64) -> Result<u64, StorageError>;
```

The event-write is called from inside `record_transition` / `record_transition_bulk` — single source of truth for the live path. SQLite implementation in one transaction with the aggregate upsert. MongoDB: same, separate collection.

Prune methods follow the existing prune-by-cap pattern (oldest first by `ts` / `request_ts`).

## Backtest binary

New subcommand `command-rec backtest` (added to `Commands` enum in `crates/daemon/src/main.rs`, body in a new `crates/daemon/src/backtest.rs`). Flags:

```
command-rec backtest [--mode search_overlay|ghost_text|predict_next|all]
                     [--metric mrr|top1]
                     [--iterations 200]
                     [--db /path/to/copy.db]
```

### Algorithm

1. **Copy the DB to a scratch path** (`/tmp/command-rec-backtest-<pid>.db` by default, or `--db`). This is the only safe way to do destructive trimming without corrupting the live DB. Open it as a `SqliteStore` with the same embedder configuration as the live daemon.

2. **Load `recommendation_log` rows** for the chosen mode, sorted by `request_ts` DESC (newest first). Filter to rows with a `captured_command` set (we need a target to rank).

3. **Trim + retrieve, in one pass (reverse chronological)**. For each rec at time T:
   - `DELETE FROM commands WHERE timestamp >= T`
   - `DELETE FROM transitions; INSERT INTO transitions SELECT repo, cwd, from_command, to_command, COUNT(*) AS count, MAX(ts) AS last_seen FROM transition_events WHERE ts < T GROUP BY repo, cwd, from_command, to_command;`
   - Run the **actual** retrieval+scoring pipeline (`store.search_commands(query) + score_candidates(...)`) with placeholder weights — we only need the candidate pool here, not the final scores. Snapshot each candidate's `signal_*` decomposition (see below) and `hours_ago` into an in-memory `RetrievalSnapshot { rec_id, candidates: Vec<{command, signals, hours_ago}> }`.
   - Record the rank of `captured_command` within this candidate pool (or `None` if not present — that becomes the "negative" we asked about; it counts as `rank = ∞`, contributing 0 to MRR).

   Reverse chronological order means each `DELETE` only removes rows in `[T_next, T_prev)` — total work is O(rows), not O(recs × rows). The transitions rebuild is O(events_before_T); to keep that cheap, do it incrementally: maintain an in-memory aggregate, and on each iteration *remove* the events in `[T_next, T_prev)` from the aggregate (decrement counts, drop zero-count keys). The SQL `DELETE+INSERT` above is the conceptually clean version; the in-memory version is the fast one.

4. **Decomposition for the optimizer**: at retrieval-snapshot time, we already paid for the heavy parts (FTS5 / vector / Markov). Extend `score_single` to also emit raw unweighted `signal_*` values in `breakdown` (6 keys: `signal_repo_match`, `signal_cwd_match`, `signal_frequency`, `signal_fuzzy_match`, `signal_markov`, `signal_embedding_similarity`). Plus we record `hours_ago = (T - candidate.timestamp)`. This is enough to recompute `total = (Σ signal_i × w_i) × max(floor, exp(-hours_ago × ln2 / half_life))` under any weight vector without re-running retrieval.

5. **Optimizer loop**. Now the inner loop is pure CPU on `RetrievalSnapshot`s:
   - Objective: MRR (or top-1 accuracy) across all snapshots for the chosen mode.
   - Algorithm: Nelder-Mead, hand-rolled (~80 LoC), 8-dimensional (6 weights + half_life + floor). Bounds: weights ∈ [0, 10], half_life ∈ [1, 8760], floor ∈ [0, 1]. Reflect at the boundary.
   - 200 iterations × (snapshots × candidates × 6 multiplies + sort) is milliseconds for 1k snapshots, 200 candidates each.

6. **Report**:
   ```
   mode: search_overlay     snapshots: 1247    positive: 932 (74.7%)
     current weights:    repo=3.0 cwd=2.0 freq=1.0 fuzzy=1.5 markov=2.5 emb=2.0  half=720  floor=0.1
       → MRR = 0.481   top1 = 31.2%
     optimized:          repo=1.2 cwd=0.9 freq=0.8 fuzzy=4.3 markov=3.1 emb=1.7  half=312  floor=0.08
       → MRR = 0.607   top1 = 44.8%   (+0.126 MRR, +13.6% top1)

     Paste into config.toml:
       [scoring.search_overlay]
       repo_weight = 1.2
       ...
   ```

   No auto-apply — the user copies into `config.toml` themselves.

### What's NOT replayed in v1

For pragmatism the first pass freezes a few things at the original request's values:
- **Embeddings**: the live embedding model is fixed, and stored vectors don't change after capture, so this isn't actually a limitation today.
- **FTS5 query construction & candidate_pool_size**: tunable but not part of the optimizer's search space in v1. The user can manually rerun the backtest with a different `[scoring] candidate_pool_size` in config to see the effect; or this becomes an outer-loop grid sweep later.

## Daemon plumbing

- `handler.rs`: `RequestKind` enum, `pending_recs` map, pairing on capture (gated by `telemetry.enabled`).
- `handler.rs`: in the `record_transition` call site (inside `handle_capture_command`), also call `store.record_transition_event(...)` when `telemetry.enabled`.
- `daemon.rs` prune background task: add calls to `prune_recommendation_log(max_log_rows)` and `prune_transition_events(max_transition_events)` on the same tick.
- Thread `telemetry: &TelemetryConfig` and `pending_recs` through `process_request`.

## Files touched

- `crates/shared/src/config.rs` — `TelemetryConfig`.
- `crates/shared/src/types.rs` — `RecommendationLogEntry`, `RequestKind`.
- `crates/shared/src/storage/mod.rs` — five new trait methods.
- `crates/shared/src/storage/sqlite.rs` — two new tables in the migration batch, impls, prune impls; hook event-write into `record_transition` / `record_transition_bulk`.
- `crates/shared/src/storage/mongodb.rs` — mirror collections + indexes + impls.
- `crates/shared/src/scoring/mod.rs` — emit `signal_*` raw values in `breakdown` (no behavior change to `score`).
- `crates/daemon/src/handler.rs` — `RequestKind`, pending-rec map, pairing on capture, event-record on capture (all telemetry-gated).
- `crates/daemon/src/daemon.rs` — extra prune calls on the existing tick.
- `crates/daemon/src/main.rs` — new `Backtest { mode, metric, iterations }` subcommand variant.
- `crates/daemon/src/backtest.rs` — new file: DB copy + reverse trim + retrieval snapshot + Nelder-Mead + reporting.
- `README.md` — `[telemetry]` config, `command-rec backtest` workflow, note about scratch DB at `/tmp`.

## Tests

- **`score_single` regression**: identical `score`/`total_score` before/after; new `signal_*` keys present and in [0, 1].
- **Pairing rule**: capture inside window writes a row; outside window doesn't; two requests then capture → only the second is paired.
- **`transition_events` write coupling**: `record_transition` always writes a matching event row; event row count = sum of transition counts at any point in time.
- **Storage round-trip**: log + event write, read back, prune by cap evicts oldest.
- **Backtest correctness — small synthetic case**:
  - Seed a tiny DB with 5 commands, log 3 recommendation rows whose `captured_command` is rank-2 in an obvious retrieval, run the backtest with a weight vector that puts everything on `frequency` vs one on `fuzzy_match` — assert the MRR difference matches a hand computation.
  - Replay determinism: running the backtest twice yields identical MRR.
- **Reverse-trim correctness**: after the trim pass, the in-memory transitions aggregate equals what a fresh `GROUP BY` over events ≤ T would give.

## Verification

1. `cargo test` (default, `--features neural-embeddings`, `--features mongo-pipeline`) — green.
2. Enable telemetry locally, use the shell for an hour (~50 commands), then:
   ```
   sqlite3 ~/.command-rec/history.db 'SELECT mode, COUNT(*), SUM(captured_command IS NOT NULL) FROM recommendation_log GROUP BY mode'
   sqlite3 ~/.command-rec/history.db 'SELECT COUNT(*) FROM transition_events'
   ```
   Confirm rows accumulating across modes; events ≈ captured commands.
3. `command-rec backtest --mode search_overlay` — confirm it prints current vs optimized weights with a meaningful MRR delta.
4. Smoke (negative): with `[telemetry] enabled = false`, repeat (2) — zero rows in both new tables.
5. Prune smoke: set `max_log_rows = 100`, accumulate >100, confirm the table caps at 100 and newest survive.

## Deliberately out of scope

- **Tuning `candidate_pool_size` / `prefix_only`** in the optimizer (would require redoing retrieval per weight vector, defeating the snapshot caching). Outer-loop grid sweep later if needed.
- **Train/test split & cross-validation** — v1 fits on all data. Add a holdout when the log gets large enough for overfitting to matter (~10k rows).
- **Explicit accept telemetry** (Tab in ghost text, Enter in overlay). The captured-command pairing is good enough as v1 and needs zero plugin work.
- **Auto-applying optimized weights** — the backtest only prints. User copies into `config.toml` consciously.
- **Embedding model changes** — out of scope; vectors are stored, not recomputed.
