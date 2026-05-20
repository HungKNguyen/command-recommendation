# MongoDB Architecture: Vector Search & Aggregation Pipeline

Technical documentation for the command-rec recommendation engine's MongoDB implementation, covering system architecture, data schema, Vector Search for similarity search, and Aggregation Pipeline for collaborative filtering and scoring.

---

## 1. MVP & System Architecture

### Overview

command-rec is a context-aware terminal command recommendation engine. It captures every shell command with metadata, then uses a multi-signal scoring system to recommend the most relevant next command.

```
Shell Plugin (zsh/bash/fish)
    ↕ UNIX socket (JSON-over-newline)
Recommendation Daemon (Rust + Tokio)
    ↕
MongoDB (commands + transitions collections)
```

### Request Flow

1. **Capture**: Shell plugin sends each executed command to the daemon via UNIX socket with metadata (command text, cwd, repo, timestamp, exit code, session ID).
2. **Storage**: Daemon inserts into `commands` collection. If `neural-embeddings` feature is enabled, a 384-dimensional sentence embedding is computed and stored alongside the command.
3. **Transition Recording**: Daemon tracks command sequences per session. When command B follows command A in the same session, it upserts `{from: A, to: B, count++}` in the `transitions` collection.
4. **Search**: When the user opens the search overlay (Ctrl-G) or types a prefix (ghost text), the daemon builds a MongoDB aggregation pipeline that retrieves and scores candidates in a single round-trip.
5. **Response**: Scored results are returned to the shell plugin for display.

### Architecture Diagram

```
┌──────────────────┐     ┌──────────────────────────────────────┐
│   Shell Plugin   │     │        Recommendation Daemon         │
│  (zsh/bash/fish) │────▶│                                      │
│                  │◀────│  ┌──────────┐  ┌──────────────────┐  │
│  Captures:       │     │  │ Embedder │  │  Pipeline Builder│  │
│  - command text  │     │  │(MiniLM)  │  │  (7 signals)     │  │
│  - cwd, repo     │     │  └────┬─────┘  └────────┬─────────┘  │
│  - exit code     │     │       │                 │            │
│  - session ID    │     └───────┼─────────────────┼────────────┘
│  - timestamp     │             │                 │
└──────────────────┘             ▼                 ▼
                        ┌─────────────────────────────────────┐
                        │            MongoDB                  │
                        │                                     │
                        │  commands collection                │
                        │  ├─ Text Index ($text search)       │
                        │  └─ Vector Search Index (cosine)    │
                        │                                     │
                        │  transitions collection             │
                        │  └─ Unique compound index           │
                        │     (repo, cwd, from_command,       │
                        │      to_command)                    │
                        └─────────────────────────────────────┘
```

---

## 2. Data Schema & MongoDB Data Architecture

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
  "embedding": [0.0234, -0.0891, 0.0412, ...]  // 384-dim float array (optional)
}
```

| Field        | Type           | Description                                                                |
| ------------ | -------------- | -------------------------------------------------------------------------- |
| `command`    | string         | The full command text as entered by the user                               |
| `cwd`        | string         | Working directory when the command was executed                            |
| `repo`       | string / null  | Git repository root, or null if not in a repo                              |
| `timestamp`  | ISODate        | When the command was executed                                              |
| `exit_code`  | int32          | Exit code (0 = success)                                                    |
| `session_id` | string         | UUID identifying the shell session                                         |
| `embedding`  | array of float | 384-dimensional sentence embedding (only with `neural-embeddings` feature) |

### `transitions` Collection

Each document represents an observed command sequence (Markov chain transition), scoped to a repository and working directory:

```json
{
  "_id": ObjectId("..."),
  "repo": "/Users/admin/projects/my-app",
  "cwd": "/Users/admin/projects/my-app/frontend",
  "from_command": "npm install",
  "to_command": "npm run dev",
  "count": 15
}
```

| Field          | Type   | Description                                         |
| -------------- | ------ | --------------------------------------------------- |
| `repo`         | string | Git repository where the transition was observed    |
| `cwd`          | string | Working directory where the transition was observed |
| `from_command` | string | The command that was executed first                 |
| `to_command`   | string | The command that followed                           |
| `count`        | int64  | Number of times this transition was observed        |

Transitions are scoped to `(repo, cwd)` for directory-specific workflow patterns. The scoring engine queries all transitions for a `(repo, from_command)` pair and uses **Bayesian blending** to combine cwd-specific and repo-level probabilities: `α × P(cwd) + (1-α) × P(repo)` where `α = cwd_total / repo_total`. This means a new directory gracefully falls back to repo-level patterns, while an established directory uses its own specific data.

### Indexes

**commands collection:**

```javascript
// Text search index (for $text queries)
{ "command": "text" }

// Query optimization indexes
{ "repo": 1 }
{ "cwd": 1 }
{ "timestamp": -1 }
{ "session_id": 1 }

// Vector search index (for $vectorSearch, requires MongoDB 8.2+)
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

**transitions collection:**

```javascript
// Unique constraint for upsert (prevents duplicates, scoped to repo + cwd)
{ "repo": 1, "cwd": 1, "from_command": 1, "to_command": 1 }  // unique

// Query index for transition lookups (returns all cwds for blending)
{ "repo": 1, "from_command": 1 }
```

### Data Volume

Default retention: 50,000 commands max, 365 days max age. Automatic pruning runs every 24 hours. A typical developer generates ~100-300 commands per day, so 50k commands covers ~6-12 months of history.

---

## 3. Vector Search for Similarity Search

### Why Vector Search?

Text search (`$text`) matches on exact tokens — searching for "start containers" won't find "docker compose up". Vector Search uses sentence embeddings to find commands by **semantic meaning**, bridging the vocabulary gap between how users think and how commands are written.

### Embedding Model

- **Model**: `sentence-transformers/all-MiniLM-L6-v2`
- **Dimensions**: 384
- **Similarity metric**: Cosine
- **Framework**: Candle (pure Rust inference, no Python/ONNX runtime)
- **Inference latency**: ~3-6ms per query on Apple Silicon (with Accelerate)

### How It Works

**At command capture time**: When a command is stored, its text is embedded into a 384-dimensional vector and stored in the `embedding` field:

```rust
// Simplified from mongodb_store.rs
let embedding = embedder.embed(&command.command)?;  // Vec<f32>, len 384
let bson_embedding: Vec<Bson> = embedding.iter()
    .map(|v| Bson::Double(*v as f64))
    .collect();
doc.insert("embedding", bson_embedding);
```

**At search time**: The query text is embedded, then `$vectorSearch` finds the nearest stored commands:

```javascript
// MongoDB aggregation pipeline — first stage
{
  "$vectorSearch": {
    "index": "embedding_index",
    "path": "embedding",
    "queryVector": [0.0234, -0.0891, ...],  // 384 floats
    "numCandidates": 2000,   // ANN candidate pool
    "limit": 200             // return top 200
  }
}
```

### Vector Search Pipeline (complete)

```javascript
db.commands.aggregate([
  // Stage 1: Approximate nearest neighbor search via vector index
  {
    $vectorSearch: {
      index: "embedding_index",
      path: "embedding",
      queryVector: [
        /* 384-dim query embedding */
      ],
      numCandidates: 2000,
      limit: 200,
    },
  },
  // Stage 2: Extract the cosine similarity score
  {
    $addFields: {
      embedding_similarity: { $meta: "vectorSearchScore" },
    },
  },
  // Stage 3: Limit to candidate pool
  {
    $limit: 200,
  },
]);
```

The `vectorSearchScore` is a cosine similarity value between 0 and 1, where 1 means identical vectors. This score feeds into the multi-signal scoring pipeline as one of 7 signals.

### Example: Semantic Search

| Query                 | Text Search Finds | Vector Search Finds                               |
| --------------------- | ----------------- | ------------------------------------------------- |
| "start containers"    | (nothing)         | `docker compose up -d` (similarity: 0.72)         |
| "compile the project" | (nothing)         | `cargo build --release` (similarity: 0.68)        |
| "check git changes"   | (nothing)         | `git diff`, `git status` (similarity: 0.65, 0.63) |

---

## 4. Aggregation Pipeline for Collaborative Filtering & Scoring

### The Scoring Problem

Given a search query and context (current repo, cwd, previous command), rank candidate commands by relevance. The engine uses **7 weighted signals** combined into a final score:

| #   | Signal               | Weight | What it measures                                                     |
| --- | -------------------- | ------ | -------------------------------------------------------------------- |
| 1   | repo_match           | 3.0    | Was this command run in the same git repo?                           |
| 2   | cwd_match            | 2.0    | Was it run in the same directory?                                    |
| 3   | recency              | 1.5    | How recently was it run? (exponential decay)                         |
| 4   | frequency            | 1.0    | How often is it run? (normalized)                                    |
| 5   | fuzzy_match          | 1.5    | How well does the query match the command text?                      |
| 6   | markov               | 2.5    | What usually follows the previous command? (collaborative filtering) |
| 7   | embedding_similarity | 2.0    | Semantic similarity via Vector Search                                |

### Complete Aggregation Pipeline

The entire scoring computation runs as a **single MongoDB aggregation pipeline**. Below is the full pipeline for a text search query:

#### Stage 1-2: Text Retrieval

```javascript
// Retrieve candidates via text search
{ "$match": { "$text": { "$search": "cargo build" } } },

// Capture text relevance score
{ "$addFields": { "text_score": { "$meta": "textScore" } } },
```

#### Stage 3-6: Deduplication & Grouping

```javascript
// Sort by recency for $group to pick latest occurrence
{ "$sort": { "timestamp": -1 } },

// Group by command text — count frequency, keep most recent doc
{ "$group": {
    "_id": "$command",
    "command": { "$first": "$command" },
    "cwd": { "$first": "$cwd" },
    "repo": { "$first": "$repo" },
    "timestamp": { "$first": "$timestamp" },
    "exit_code": { "$first": "$exit_code" },
    "session_id": { "$first": "$session_id" },
    "text_score": { "$max": "$text_score" },
    "frequency": { "$sum": 1 }
} },

// Sort by text relevance, limit to candidate pool
{ "$sort": { "text_score": -1 } },
{ "$limit": 200 },
```

#### Stage 7: Frequency Normalization

```javascript
// Compute max frequency across all candidates in one pass
{ "$setWindowFields": {
    "output": {
      "max_frequency": { "$max": "$frequency" }
    }
} },
```

#### Stage 8: Context Signals (repo_match, cwd_match, recency, fuzzy_match)

```javascript
{ "$addFields": {
    // Signal 1: Binary repo match
    "repo_match": {
      "$cond": {
        "if": { "$eq": ["$repo", "my-project"] },
        "then": 1.0,
        "else": 0.0
      }
    },

    // Signal 2: Binary cwd match
    "cwd_match": {
      "$cond": {
        "if": { "$eq": ["$cwd", "/Users/admin/projects/my-project"] },
        "then": 1.0,
        "else": 0.0
      }
    },

    // Signal 3: Recency — exponential decay with 24h half-life
    // Formula: exp(-hours_ago * ln(2) / 24)
    "recency": {
      "$exp": {
        "$multiply": [
          -1.0,
          0.02888,  // ln(2) / 24
          { "$divide": [
            { "$subtract": [1716220200000, { "$toLong": "$timestamp" }] },
            3600000   // milliseconds per hour
          ] }
        ]
      }
    },

    // Signal 4: Normalized frequency
    "frequency_norm": {
      "$divide": ["$frequency", { "$max": ["$max_frequency", 1] }]
    },

    // Signal 5: Fuzzy text match (word-prefix overlap algorithm)
    "fuzzy_match": {
      "$let": {
        "vars": {
          "ql": "cargo build",
          "cl": { "$toLower": "$command" }
        },
        "in": {
          "$cond": {
            // Case 1: Exact substring match → high score
            "if": { "$gte": [{ "$indexOfCP": ["$$cl", "$$ql"] }, 0] },
            "then": {
              "$min": [1.0, { "$add": [0.5, { "$multiply": [0.5,
                { "$divide": [
                  { "$strLenCP": "$$ql" },
                  { "$max": [{ "$strLenCP": "$$cl" }, 1] }
                ] }
              ] }] }]
            },
            // Case 2: Word-level prefix overlap
            "else": {
              "$let": {
                "vars": {
                  "qw": { "$split": ["$$ql", " "] },
                  "cw": { "$split": ["$$cl", " "] }
                },
                "in": {
                  "$divide": [
                    { "$size": {
                      "$filter": {
                        "input": "$$qw",
                        "as": "q",
                        "cond": {
                          "$gt": [
                            { "$size": {
                              "$filter": {
                                "input": "$$cw",
                                "as": "c",
                                "cond": { "$or": [
                                  // command word starts with query word
                                  { "$eq": [{ "$indexOfCP": ["$$c", "$$q"] }, 0] },
                                  // query word starts with command word
                                  { "$eq": [{ "$indexOfCP": ["$$q", "$$c"] }, 0] }
                                ] }
                              }
                            } },
                            0
                          ]
                        }
                      }
                    } },
                    { "$max": [{ "$size": "$$qw" }, 1] }
                  ]
                }
              }
            }
          }
        }
      }
    }
} },
```

#### Stage 9: Collaborative Filtering via $lookup (Markov Chain)

This is the **collaborative filtering** signal — "users who ran command A next ran command B". The `transitions` collection stores observed command sequences. A `$lookup` joins this data per candidate:

```javascript
// Lookup: does this candidate appear as a "next command" after the previous command?
{ "$lookup": {
    "from": "transitions",
    "let": { "cmd": "$command" },
    "pipeline": [
      { "$match": { "$expr": { "$and": [
        { "$eq": ["$repo", "my-project"] },
        { "$eq": ["$from_command", "git add ."] },  // previous command
        { "$eq": ["$to_command", "$$cmd"] }
      ] } } }
    ],
    "as": "transition_match"
} },

// Compute transition probability: count / total_transitions
{ "$addFields": {
    "markov": {
      "$cond": {
        "if": { "$gt": [{ "$size": "$transition_match" }, 0] },
        "then": {
          "$divide": [
            { "$arrayElemAt": ["$transition_match.count", 0] },
            45    // total transitions from "git add ." (pre-fetched)
          ]
        },
        "else": 0.0
      }
    }
} },
```

The `total_transitions` denominator is pre-fetched with a small aggregation:

```javascript
db.transitions.aggregate([
  { $match: { repo: "my-project", from_command: "git add ." } },
  { $group: { _id: null, total: { $sum: "$count" } } },
]);
// Result: { "total": 45 }
```

#### Stage 10: Weighted Score Computation

```javascript
{ "$addFields": {
    "total_score": {
      "$add": [
        { "$multiply": ["$repo_match", 3.0] },
        { "$multiply": ["$cwd_match", 2.0] },
        { "$multiply": ["$recency", 1.5] },
        { "$multiply": ["$frequency_norm", 1.0] },
        { "$multiply": ["$fuzzy_match", 1.5] },
        { "$multiply": ["$markov", 2.5] },
        { "$multiply": [
          { "$ifNull": ["$embedding_similarity", 0.0] },
          2.0
        ] }
      ]
    },
    "breakdown": {
      "repo_match": { "$multiply": ["$repo_match", 3.0] },
      "cwd_match": { "$multiply": ["$cwd_match", 2.0] },
      "recency": { "$multiply": ["$recency", 1.5] },
      "frequency": { "$multiply": ["$frequency_norm", 1.0] },
      "fuzzy_match": { "$multiply": ["$fuzzy_match", 1.5] },
      "markov": { "$multiply": ["$markov", 2.5] },
      "embedding_similarity": { "$multiply": [
        { "$ifNull": ["$embedding_similarity", 0.0] }, 2.0
      ] }
    }
} },
```

#### Stage 11-12: Final Sort & Projection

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

Query: "git" | Repo: my-project | CWD: /projects/my-project | Previous command: `git add .`

| Command                 | repo | cwd | recency | freq | fuzzy | markov | embed | **Total** |
| ----------------------- | ---- | --- | ------- | ---- | ----- | ------ | ----- | --------- |
| `git commit -m 'wip'`   | 3.0  | 2.0 | 1.35    | 0.6  | 0.97  | 1.67   | 0.0   | **9.59**  |
| `git push`              | 3.0  | 2.0 | 1.20    | 0.5  | 0.75  | 0.0    | 0.0   | **7.45**  |
| `git status`            | 3.0  | 0.0 | 0.90    | 1.0  | 0.75  | 0.83   | 0.0   | **6.48**  |
| `git log --oneline -10` | 0.0  | 0.0 | 0.10    | 0.2  | 0.60  | 0.0    | 0.0   | **0.90**  |

The strongest contributors: **repo_match** (3.0) ensures project-relevant commands rank first, **markov** (collaborative filtering) boosts `git commit` because it frequently follows `git add .`, and **cwd_match** (2.0) differentiates commands from the same directory vs. other directories in the same repo.

### Hybrid Search: Text + Vector

When both text search and vector search are available, the engine runs **two parallel pipelines** and merges results:

```
Pipeline 1: $text search → grouping → scoring → top 200
Pipeline 2: $vectorSearch → scoring → top 200
                    ↓
            Merge by command text
            (union, combine scores)
                    ↓
            Final sort by total_score
                    ↓
            Top 10 results
```

If the same command appears in both pipelines, their scores are combined — the text path contributes `text_score` and `frequency`, while the vector path contributes `embedding_similarity`.

---

## Summary of MongoDB Features Used

| MongoDB Feature                   | Usage in command-rec                                                                            |
| --------------------------------- | ----------------------------------------------------------------------------------------------- |
| **$vectorSearch**                 | Semantic similarity search — find commands by intent ("start containers" → `docker compose up`) |
| **$text / Text Index**            | Token-based text search for direct command matching                                             |
| **$lookup**                       | Cross-collection join for collaborative filtering (Markov chain transitions)                    |
| **$group + $sum**                 | Frequency counting (how often each command was run)                                             |
| **$setWindowFields**              | Frequency normalization across the candidate set                                                |
| **$exp**                          | Exponential decay for recency scoring                                                           |
| **$split + $filter + $indexOfCP** | Word-level fuzzy text matching entirely in aggregation                                          |
| **$addFields**                    | Computing all scoring signals in a single pipeline pass                                         |
| **Upsert ($inc + $setOnInsert)**  | Atomic transition count updates                                                                 |
| **Unique compound index**         | Deduplication of transition records                                                             |
