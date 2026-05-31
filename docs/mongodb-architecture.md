# MongoDB Architecture: Vector Search & Aggregation Pipeline

Technical documentation for the command-rec recommendation engine's MongoDB implementation, covering system architecture, data schema, Vector Search for semantic retrieval, and the Aggregation Pipeline that computes the full scoring model in the database.

> **Scope of this document.** The engine has two distinct, non-overlapping scoring backends — there is **no `mongo-pipeline` feature flag**:
>
> - **SQLite → Rust scoring**: SQLite retrieves candidates (FTS5 + optional sqlite-vec), then `scoring/mod.rs::score_candidates` ranks them in Rust.
> - **MongoDB → aggregation pipeline**: `scoring/pipeline.rs` retrieves **and** scores inside a single MongoDB aggregation — hybrid `$search` + `$unionWith($vectorSearch)` followed by the weighted signals and a 3-level Markov blend. This is the canonical MongoDB path (used by the daemon's `recommend()` and the demo's `/api/search-pipeline`).
>
> This document covers the MongoDB path. `$search`/`$vectorSearch` require the **mongot** Search component (MongoDB Community 8.2+ Search, public preview, Linux/Docker). With `neural-embeddings` enabled, a 384-dim embedding is stored per command and the `$vectorSearch` branch is added; without it, the pipeline runs `$search`-only. A one-command local stack lives in [`docker/`](../docker/README.md).

---

## 1. System Architecture

### Overview

command-rec is a context-aware terminal command recommendation engine. It captures every shell command with metadata, then uses a multi-signal scoring model to recommend the most relevant next command.

```
Shell Plugin (zsh/bash/fish)
    ↕ UNIX socket (JSON-over-newline)
Recommendation Daemon (Rust + Tokio)
    ↕
MongoDB (commands + transitions collections)
```

### Request Flow

1. **Capture**: Shell plugin sends each executed command to the daemon via UNIX socket with metadata (command text, cwd, repo, timestamp, exit code, session ID).
2. **Storage**: Daemon inserts into the `commands` collection. With `neural-embeddings` enabled, a 384-dimensional sentence embedding is computed at insert time and stored in the `embedding` field of the same document.
3. **Transition Recording**: The daemon tracks command sequences per session. When command B follows command A in the same session, it upserts `{repo, cwd, from_command: A, to_command: B}` in the `transitions` collection, incrementing `count` and stamping `last_seen`.
4. **Search**: When the user opens the search overlay, types a prefix (ghost text), or finishes a command (predict-next), the daemon builds a MongoDB aggregation pipeline that retrieves **and scores** candidates in a single round-trip.
5. **Response**: Scored results are returned to the shell plugin for display.

### Interaction Modes

The engine exposes three modes, each with its own scoring-weight profile (see §4):

| Mode             | Trigger                   | Query shape             |
| ---------------- | ------------------------- | ----------------------- |
| `search_overlay` | Ctrl-G overlay            | user-typed text         |
| `ghost_text`     | inline prefix completion  | user-typed prefix       |
| `predict_next`   | after a command completes | empty (recent + Markov) |

### Architecture Diagram

```
┌──────────────────┐     ┌──────────────────────────────────────┐
│   Shell Plugin   │     │        Recommendation Daemon         │
│  (zsh/bash/fish) │────▶│                                      │
│                  │◀────│  ┌──────────┐  ┌──────────────────┐  │
│  Captures:       │     │  │ Embedder │  │  Pipeline Builder│  │
│  - command text  │     │  │(MiniLM)  │  │  (6 signals +    │  │
│  - cwd, repo     │     │  └────┬─────┘  │  recency mult.)  │  │
│  - exit code     │     │       │        └────────┬─────────┘  │
│  - session ID    │     └───────┼─────────────────┼────────────┘
│  - timestamp     │             │                 │
└──────────────────┘             ▼                 ▼
                        ┌─────────────────────────────────────┐
                        │            MongoDB                  │
                        │                                     │
                        │  commands collection                │
                        │  ├─ Search Index ($search, mongot)  │
                        │  └─ Vector Search Index (cosine)    │
                        │                                     │
                        │  transitions collection             │
                        │  ├─ Unique compound index           │
                        │  │   (repo, cwd, from_command,      │
                        │  │    to_command)                   │
                        │  └─ last_seen index (decay pruning) │
                        └─────────────────────────────────────┘
```

---

## 2. Data Schema

### `commands` Collection

Each document represents a single executed shell command:

```json
{
  "_id": ObjectId("..."),
  "command": "cargo build --release",
  "cwd": "/Users/admin/projects/my-app",
  "repo": "/Users/admin/projects/my-app",
  "timestamp": ISODate("2026-05-20T14:30:00Z"),
  "exit_code": 0,
  "session_id": "a1b2c3d4-e5f6-...",
  "embedding": [0.0234, -0.0891, 0.0412, ...]  // 384-dim float array (with neural-embeddings)
}
```

| Field        | Type            | Description                                                                         |
| ------------ | --------------- | ----------------------------------------------------------------------------------- |
| `command`    | string          | The full command text as entered by the user                                        |
| `cwd`        | string          | Working directory when the command was executed                                     |
| `repo`       | string / null   | Git repository root, or null if not in a repo                                       |
| `timestamp`  | ISODate         | When the command was executed                                                       |
| `exit_code`  | int32           | Exit code (0 = success)                                                             |
| `session_id` | string          | UUID identifying the shell session                                                  |
| `embedding`  | array of double | 384-dimensional sentence embedding, stored only when `neural-embeddings` is enabled |

Embeddings are stored as BSON doubles (`f32` cast to `f64` at insert time).

### `transitions` Collection

Each document represents an observed command sequence (Markov chain transition), scoped to a repository and working directory:

```json
{
  "_id": ObjectId("..."),
  "repo": "/Users/admin/projects/my-app",
  "cwd": "/Users/admin/projects/my-app/frontend",
  "from_command": "npm install",
  "to_command": "npm run dev",
  "count": 15,
  "last_seen": ISODate("2026-05-29T09:12:00Z")
}
```

| Field          | Type    | Description                                                           |
| -------------- | ------- | --------------------------------------------------------------------- |
| `repo`         | string  | Git repository where the transition was observed                      |
| `cwd`          | string  | Working directory where the transition was observed                   |
| `from_command` | string  | The command that was executed first                                   |
| `to_command`   | string  | The command that followed                                             |
| `count`        | int64   | Number of times this transition was observed                          |
| `last_seen`    | ISODate | Last time this transition was observed; drives decay-weighted pruning |

Transitions are scoped to `(repo, cwd)` so directory-specific workflows can be distinguished. The aggregation pipeline reads all transitions for a `from_command` (across repos) and blends cwd → repo → global probabilities (see §4, Markov stage).

### Indexes

**commands collection** — `ensure_indexes` creates the plain query-optimization indexes:

```javascript
{ "repo": 1 }
{ "cwd": 1 }
{ "timestamp": -1 }
{ "session_id": 1 }
```

The two **Search indexes** are _not_ created by `ensure_indexes` — they are `mongot` search indexes created out-of-band (via `createSearchIndex` / `mongosh` / Atlas UI; the `docker/` stack creates both automatically), and require MongoDB 8.2+ Search or Atlas:

```javascript
// Full-text search index (powers the $search retrieval branch)
{
  "name": "command_search",
  "type": "search",
  "definition": { "mappings": { "dynamic": false, "fields": { "command": { "type": "string" } } } }
}

// Vector search index (powers the $vectorSearch branch)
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

**transitions collection** — created automatically by `ensure_indexes`:

```javascript
// Unique constraint for upsert (prevents duplicates, scoped to repo + cwd)
{ "repo": 1, "cwd": 1, "from_command": 1, "to_command": 1 }  // unique

// Query index for transition lookups (returns all cwds for blending)
{ "repo": 1, "from_command": 1 }

// Supports decay-weighted transition pruning
{ "last_seen": 1 }
```

### Transition Upserts

`record_transition` performs an atomic upsert that increments the count and refreshes `last_seen`:

```javascript
db.transitions.updateOne(
  { repo, cwd, from_command, to_command },
  {
    $inc: { count: 1 },
    $set: { last_seen: <now> },
    $setOnInsert: { repo, cwd, from_command, to_command }
  },
  { upsert: true }
)
```

### Data Volume & Retention

Defaults (configurable under `[retention]`):

| Knob                   | Default | Meaning                                      |
| ---------------------- | ------- | -------------------------------------------- |
| `max_commands`         | 50,000  | Max stored commands; oldest pruned past this |
| `max_age_days`         | 365     | Commands older than this are pruned          |
| `prune_interval_hours` | 24      | How often the daemon runs the prune task     |
| `max_transitions`      | 50,000  | Max unique Markov edges retained             |

A typical developer generates ~100–300 commands per day, so 50k commands covers roughly 6–12 months of history.

Command pruning runs in three phases: age-based delete, count-based delete (oldest first), then cleanup of orphaned transitions whose endpoints no longer exist. Transition pruning is **decay-weighted**: when the edge count exceeds `max_transitions`, the weakest edges by `count × max(floor, exp(-Δt·ln2 / half_life))` are evicted, where `half_life` is taken from the `search_overlay` recency half-life.

---

## 3. Vector Search for Semantic Retrieval

### Why Vector Search?

Full-text search (`$search`) matches on tokens — searching for "start containers" won't find "docker compose up". Vector Search uses sentence embeddings to find commands by **semantic meaning**, bridging the vocabulary gap between how users think and how commands are written. The pipeline runs both and merges them (hybrid search).

### Embedding Model

- **Model**: `sentence-transformers/all-MiniLM-L6-v2`
- **Dimensions**: 384 (`SentenceEmbedder::EMBEDDING_DIM`)
- **Similarity metric**: Cosine
- **Framework**: Candle (pure Rust inference, no Python/ONNX runtime)
- **Inference**: single-digit milliseconds per query on Apple Silicon with the `accelerate` feature

### How It Works

**At command capture time**: when a command is stored, its text is embedded into a 384-dimensional vector and stored in the `embedding` field of the same document:

```rust
// Simplified from storage/mongodb.rs (command_to_doc)
match embedder.embed(&command.command) {
    Ok(embedding) => {
        let embedding_bson: Vec<Bson> =
            embedding.into_iter().map(|v| Bson::Double(v as f64)).collect();
        doc.insert("embedding", embedding_bson);
    }
    Err(e) => tracing::warn!("Failed to generate embedding for command: {e}"),
}
```

**At search time**: the query text is embedded, then `$vectorSearch` finds the nearest stored commands. The candidate pool is `limit × 10`:

```javascript
// storage/mongodb.rs :: vector_search
db.commands.aggregate([
  {
    $vectorSearch: {
      index: "embedding_index",
      path: "embedding",
      queryVector: [ /* 384-dim query embedding */ ],
      numCandidates: <limit * 10>,   // ANN candidate pool
      limit: <limit>
    }
  },
  // Extract the cosine similarity score
  { $addFields: { vector_score: { $meta: "vectorSearchScore" } } },
  { $limit: <limit> }
]);
```

`vectorSearchScore` is a cosine similarity in `[0, 1]`, where 1 means identical vectors. The store maps it onto the candidate's `embedding_similarity` raw score.

### Example: Semantic Search

| Query                 | Text Search Finds | Vector Search Finds                               |
| --------------------- | ----------------- | ------------------------------------------------- |
| "start containers"    | (nothing)         | `docker compose up -d` (similarity: 0.72)         |
| "compile the project" | (nothing)         | `cargo build --release` (similarity: 0.68)        |
| "check git changes"   | (nothing)         | `git diff`, `git status` (similarity: 0.65, 0.63) |

> **How it plugs in.** With `neural-embeddings`, the scoring pipeline (§4) runs `$vectorSearch` directly as a `$unionWith` sub-pipeline alongside the `$search` text branch, so `embedding_similarity` is populated before the weighted scoring stages — the vector signal genuinely contributes (weight `embedding_weight`). Without `neural-embeddings`, no query embedding is produced, the union is skipped, and the pipeline runs `$search`-only (the `embedding_similarity` term is `$ifNull`-ed to `0`).

---

## 4. Aggregation Pipeline for Scoring

### The Scoring Model

Given a query and context (current repo, cwd, previous command), the engine ranks candidates with **six weighted signals** summed into a `relevance` score, which is then scaled by a **recency multiplier**:

```
relevance = repo_match·w_repo + cwd_match·w_cwd + frequency_norm·w_freq
          + fuzzy_match·w_fuzzy + markov·w_markov + embedding_similarity·w_emb

total     = relevance × max(recency_floor, exp(-Δt_hours · ln2 / half_life))
```

Recency is **not** a weighted addend — it is a global multiplier on `relevance`. A half-life of `0` disables decay (multiplier is always `1.0`); `recency_floor` keeps deeply-relevant-but-stale commands from collapsing to zero.

### Weight Profiles

There is no single weight set. Each interaction mode has an independent profile under `[scoring.<mode>]`. Defaults:

| Signal                    | search_overlay | ghost_text | predict_next |
| ------------------------- | -------------- | ---------- | ------------ |
| `repo_weight`             | 1.0            | 2.0        | 2.0          |
| `cwd_weight`              | 1.0            | 2.0        | 2.0          |
| `frequency_weight`        | 1.0            | 1.0        | 0.5          |
| `fuzzy_match_weight`      | 4.0            | 2.0        | 0.0          |
| `markov_weight`           | 1.0            | 1.5        | 4.0          |
| `embedding_weight`        | 3.0            | 0.0        | 0.0          |
| `recency_half_life_hours` | 720 (30d)      | 168 (1w)   | 336 (2w)     |
| `recency_floor`           | 0.1            | 0.1        | 0.1          |
| `candidate_pool_size`     | 200            | 200        | 200          |

Notes:

- `search_overlay` leans on **fuzzy match** (4.0) and **embedding** (3.0) — "find what I mean".
- `ghost_text` leans on **context** (repo/cwd 2.0) with a sharp 1-week half-life — "what I'm doing right now".
- `predict_next` leans on **Markov** (4.0), drops fuzzy entirely, and always runs with an empty query — "what usually comes next".

### Pipeline Structure

The scoring computation runs as a **single aggregation pipeline** built in `scoring/pipeline.rs`. It has a retrieval prefix (which differs for text vs. empty queries) followed by a shared scoring suffix.

#### Stage 1–6: Hybrid Retrieval + Deduplication (text query)

The text branch retrieves via Atlas-style `$search` (mongot), groups by command for frequency, and limits to the candidate pool:

```javascript
// build_text_pipeline — $search branch
{ "$search": { "index": "command_search", "text": { "query": "cargo build", "path": "command" } } },
{ "$addFields": { "text_score": { "$meta": "searchScore" } } },
{ "$sort": { "timestamp": -1 } },
{ "$group": { "_id": "$command", "command": { "$first": "$command" }, /* cwd/repo/timestamp/… */
    "text_score": { "$max": "$text_score" }, "frequency": { "$sum": 1 } } },
{ "$sort": { "text_score": -1 } },
{ "$limit": 200 },   // candidate_pool_size
```

When `neural-embeddings` is on, a `$unionWith` adds a **vector branch** whose sub-pipeline *starts with* `$vectorSearch` (a required first stage), then a post-union `$group` merges the two branches by command (max `text_score` / `embedding_similarity` / `frequency`):

```javascript
{ "$unionWith": { "coll": "commands", "pipeline": [
    { "$vectorSearch": { "index": "embedding_index", "path": "embedding",
        "queryVector": [ /* 384-dim query embedding */ ],
        "numCandidates": 2000, "limit": 200 } },
    { "$addFields": { "embedding_similarity": { "$meta": "vectorSearchScore" } } },
    { "$sort": { "timestamp": -1 } },
    { "$group": { "_id": "$command", /* …first fields… */
        "embedding_similarity": { "$max": "$embedding_similarity" }, "frequency": { "$sum": 1 } } }
] } },
// Merge branches: missing score fields are null → ignored by $max
{ "$group": { "_id": "$command", /* …first fields… */
    "text_score": { "$max": "$text_score" },
    "embedding_similarity": { "$max": "$embedding_similarity" },
    "frequency": { "$max": "$frequency" } } },
```

For an **empty query** (`predict_next`, or an empty overlay), `build_recent_pipeline` skips `$search`/the vector union entirely and instead sorts by `timestamp` descending, groups by command, and limits to the candidate pool — surfacing recent unique commands (no `mongot` needed).

##### Markov-seed union

Whenever a `previous_command` is present, **both** retrieval paths append a `$unionWith` on the `transitions` collection that injects the Markov successors of that command into the candidate pool, hydrated from `commands`. This mirrors SQLite's `markov_candidates` seed-and-merge: a strongly-predicted next command can then surface and win even if text/recency retrieval would never have found it (e.g. a deterministic follow-up that has aged out of the recent window). A post-union `$group` merges by command (`$max` on frequency, so a candidate present in both branches isn't double-counted); successors with no matching `commands` row are dropped, exactly like SQLite's hydrate-by-text.

```javascript
{ "$unionWith": { "coll": "transitions", "pipeline": [
    { "$match": { "from_command": "git add ." } },
    { "$group": { "_id": "$to_command" } },                 // distinct successors
    { "$lookup": { "from": "commands", "localField": "_id",
        "foreignField": "command", "as": "cmd" } },
    { "$unwind": "$cmd" }, { "$replaceWith": "$cmd" },       // hydrate; drop unknown
    { "$sort": { "timestamp": -1 } },
    { "$group": { "_id": "$command", /* …first metadata… */ "frequency": { "$sum": 1 } } }
] } },
```

#### Stage 7: Frequency Normalization

```javascript
{ "$setWindowFields": {
    "output": { "max_frequency": { "$max": "$frequency" } }
} },
```

#### Stage 8: Context Signals (repo_match, cwd_match, recency_factor, frequency_norm, fuzzy_match)

```javascript
{ "$addFields": {
    // Binary repo match (compared against the current repo, or null)
    "repo_match": {
      "$cond": { "if": { "$eq": ["$repo", "my-project"] }, "then": 1.0, "else": 0.0 }
    },

    // Binary cwd match
    "cwd_match": {
      "$cond": { "if": { "$eq": ["$cwd", "/Users/admin/projects/my-project"] }, "then": 1.0, "else": 0.0 }
    },

    // Recency MULTIPLIER: max(floor, exp(-hours_ago · ln2 / half_life))
    // decay_rate = ln2 / half_life  (e.g. ln2/720 for search_overlay)
    "recency_factor": {
      "$max": [
        0.1,  // recency_floor
        { "$exp": { "$multiply": [
            -1.0,
            <decay_rate>,
            { "$divide": [
                { "$subtract": [<now_ms>, { "$toLong": "$timestamp" }] },
                3600000   // ms per hour
            ] }
        ] } }
      ]
    },

    // Normalized frequency
    "frequency_norm": {
      "$divide": ["$frequency", { "$max": ["$max_frequency", 1] }]
    },

    // Fuzzy text match (word-prefix-overlap algorithm)
    "fuzzy_match": {
      "$let": {
        "vars": { "ql": "cargo build", "cl": { "$toLower": "$command" } },
        "in": {
          "$cond": {
            // Case 1: query is a substring → high score scaled by coverage
            "if": { "$gte": [{ "$indexOfCP": ["$$cl", "$$ql"] }, 0] },
            "then": { "$min": [1.0, { "$add": [0.5, { "$multiply": [0.5,
                { "$divide": [
                    { "$strLenCP": "$$ql" },
                    { "$max": [{ "$strLenCP": "$$cl" }, 1] }
                ] }
            ] }] }] },
            // Case 2: fraction of query words that prefix-match a command word
            "else": {
              "$let": {
                "vars": { "qw": { "$split": ["$$ql", " "] }, "cw": { "$split": ["$$cl", " "] } },
                "in": { "$divide": [
                    { "$size": { "$filter": {
                        "input": "$$qw", "as": "q",
                        "cond": { "$gt": [{ "$size": { "$filter": {
                            "input": "$$cw", "as": "c",
                            "cond": { "$or": [
                                { "$eq": [{ "$indexOfCP": ["$$c", "$$q"] }, 0] },
                                { "$eq": [{ "$indexOfCP": ["$$q", "$$c"] }, 0] }
                            ] }
                        } } }, 0] }
                    } } },
                    { "$max": [{ "$size": "$$qw" }, 1] }
                ] }
              }
            }
          }
        }
      }
    }
} },
```

When the query is empty, `fuzzy_match` is set to `0.0` directly (no `$let`).

#### Stage 9: Markov via $lookup (collaborative filtering)

This is the **collaborative filtering** signal — "after the previous command, this is what usually comes next". When a `previous_command` is present, a single `$lookup` pulls **every** transition for that `from_command` across **all repos** (the global set ⊇ repo set ⊇ cwd set), so all three levels can be derived from one array — note the match is on `from_command` only (no repo filter), backed by the `{ from_command: 1 }` index:

```javascript
{ "$lookup": {
    "from": "transitions",
    "pipeline": [
      { "$match": { "from_command": "git add ." } }   // previous command, all repos/cwds
    ],
    "as": "txns"
} },
```

A nested `$let` then computes a **3-level Bayesian blend** (cwd → repo → global, with exclusive priors), mirroring `scoring/mod.rs::markov_blend_score` bit-for-bit. Six base sums are taken over `txns`:

```
repo_total  / repo_count    = Σ count (and Σ to candidate) where repo == current_repo
cwd_total   / cwd_count      = … additionally where cwd == current_cwd
global_total/ global_count   = Σ count (and Σ to candidate) over ALL repos

# Level 1 (cwd → repo, prior = repo excluding cwd)
α_cwd  = cwd_total / repo_total
local  = α_cwd·(cwd_count/cwd_total) + (1−α_cwd)·((repo_count−cwd_count)/(repo_total−cwd_total))

# Level 2 (repo → global, prior = global excluding repo)
markov = global_total == 0 ? local
       : (repo_total/global_total)·local
         + (1 − repo_total/global_total)·((global_count−repo_count)/(global_total−repo_total))
```

A new directory leans on the repo estimate; a new **repo** (no local history) falls back to the pure global prior (`global_count/global_total`). When there is no `previous_command`, `markov` is `0.0`. This matches the SQLite/Rust scorer exactly — verified by `pipeline_markov_matches_rust_scorer`.

#### Stage 10: Relevance + Recency Multiplier

```javascript
{ "$addFields": {
    "relevance": { "$add": [
        { "$multiply": ["$repo_match", <w_repo>] },
        { "$multiply": ["$cwd_match", <w_cwd>] },
        { "$multiply": ["$frequency_norm", <w_freq>] },
        { "$multiply": ["$fuzzy_match", <w_fuzzy>] },
        { "$multiply": ["$markov", <w_markov>] },
        { "$multiply": [{ "$ifNull": ["$embedding_similarity", 0.0] }, <w_emb>] }
    ] }
} },
{ "$addFields": {
    "total_score": { "$multiply": ["$relevance", "$recency_factor"] },
    "breakdown": {
      "repo_match":           { "$multiply": ["$repo_match", <w_repo>] },
      "cwd_match":            { "$multiply": ["$cwd_match", <w_cwd>] },
      "frequency":            { "$multiply": ["$frequency_norm", <w_freq>] },
      "fuzzy_match":          { "$multiply": ["$fuzzy_match", <w_fuzzy>] },
      "markov":               { "$multiply": ["$markov", <w_markov>] },
      "embedding_similarity": { "$multiply": [{ "$ifNull": ["$embedding_similarity", 0.0] }, <w_emb>] },
      "relevance":            "$relevance",
      "recency_factor":       "$recency_factor"
    }
} },
```

(`<w_*>` are substituted from the active mode's weight profile at pipeline-build time.)

#### Stage 11–12: Final Sort & Projection

```javascript
{ "$sort": { "total_score": -1 } },
{ "$limit": 10 },
{ "$project": {
    "_id": 0,
    "command": 1,
    "repo": 1,
    "cwd": 1,
    "timestamp": 1,
    "total_score": 1,
    "breakdown": 1
} }
```

### Scoring Example

Mode: `search_overlay` (weights: repo 1.0, cwd 1.0, freq 1.0, fuzzy 4.0, markov 1.0, embed 3.0; half-life 720h, floor 0.1).
Query: `git` | Repo: `my-project` | CWD: `/projects/my-project` | Previous: `git add .`

The `emb·3` column is `0` here because this example assumes no embedder (text-only `$search`); with `neural-embeddings`, the `$vectorSearch` branch populates `embedding_similarity` and that column carries weight. Values are illustrative.

| Command               | repo·1 | cwd·1 | freq·1 | fuzzy·4 | markov·1 | emb·3 | relevance | ×recency | **total** |
| --------------------- | ------ | ----- | ------ | ------- | -------- | ----- | --------- | -------- | --------- |
| `git commit -m 'wip'` | 1.0    | 1.0   | 0.6    | 2.32    | 0.67     | 0.0   | 5.59      | ×0.98    | **5.48**  |
| `git status`          | 1.0    | 0.0   | 1.0    | 3.00    | 0.20     | 0.0   | 5.20      | ×0.95    | **4.94**  |
| `git push`            | 1.0    | 1.0   | 0.5    | 2.40    | 0.0      | 0.0   | 4.90      | ×0.90    | **4.41**  |
| `git log --oneline`   | 0.0    | 0.0   | 0.2    | 1.71    | 0.0      | 0.0   | 1.91      | ×0.30    | **0.57**  |

Key drivers: **fuzzy_match** dominates in this mode (weight 4.0), **repo/cwd match** keep project-local commands ahead, **markov** boosts `git commit` because it frequently follows `git add .`, and the **recency multiplier** discounts stale rows globally rather than as an additive term.

---

## 5. Retrieval Paths Summary

The MongoDB backend has two retrieval shapes, both feeding the same scoring suffix in a single round-trip:

```
Text query  → $search ─┐
                       ├─ $unionWith($vectorSearch) [if neural] ─┐
                       ┘   (vector branch omitted w/o embedder)  ├─ merge by command → score → top N
                                $unionWith(transitions) [if prev]┘
Empty query → recent scan (timestamp desc) → group/dedupe ─┐
                                $unionWith(transitions) [if prev]┴─ merge by command → score → top N  (no mongot needed)
```

Both compute the full weighted score (six signals + recency multiplier + 3-level Markov) inside MongoDB. When a `previous_command` is present, both paths also seed the pool with that command's Markov successors (`$unionWith` on `transitions`), so a predicted next command surfaces even if retrieval missed it — parity with the SQLite path. The text path requires `mongot`; the empty-query and Markov-seed paths do not.

---

## Summary of MongoDB Features Used

| MongoDB Feature                         | Usage in command-rec                                                                               |
| --------------------------------------- | -------------------------------------------------------------------------------------------------- |
| **$search (mongot)**                    | Full-text retrieval (the text branch of the hybrid pipeline)                                       |
| **$vectorSearch (mongot)**              | Semantic retrieval — find commands by intent ("start containers" → `docker compose up`)            |
| **$unionWith**                          | Merge the `$search` and `$vectorSearch` branches into one hybrid candidate set                     |
| **$lookup**                             | Cross-collection join for collaborative filtering (Markov transitions, 3-level cwd→repo→global)    |
| **$group + $sum**                       | Frequency counting and command deduplication                                                       |
| **$setWindowFields**                    | Frequency normalization across the candidate set                                                   |
| **$exp / $max**                         | Recency decay multiplier with a floor                                                              |
| **$split + $filter + $indexOfCP**       | Word-level fuzzy text matching entirely in aggregation                                             |
| **$addFields**                          | Computing all scoring signals in a single pipeline pass                                            |
| **Upsert ($inc + $set + $setOnInsert)** | Atomic transition count + `last_seen` updates                                                      |
| **Unique compound index**               | Deduplication of transition records                                                                |
