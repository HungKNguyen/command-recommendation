# Scoring Signals: How command-rec Ranks Recommendations

## The Big Picture

When you type a search query (or the system needs to predict your next command), the engine doesn't just do a simple text match. It runs a **two-phase pipeline**:

1. **Retrieval** — The database finds rough candidates using text search (and optionally vector search). This is fast but imprecise.
2. **Scoring** — Rust code re-ranks those candidates using 7 weighted signals. This is where the intelligence lives.

The final score is a weighted sum:

```
final_score = (repo_score × repo_weight)
            + (cwd_score × cwd_weight)
            + (recency_score × recency_weight)
            + (frequency_score × frequency_weight)
            + (fuzzy_score × fuzzy_match_weight)
            + (markov_score × markov_weight)
            + (embedding_score × embedding_weight)
```

Each signal produces a value between 0.0 and 1.0, then gets multiplied by its configurable weight. Higher total = better recommendation. The weights are set in `config.toml` under `[scoring]`.

---

## Phase 1: Retrieval (Database Layer)

Before scoring can happen, we need candidates. The database does a rough search to pull potential matches.

### How retrieval works

The store fetches a fixed **candidate pool** (default 200, configurable via `candidate_pool_size` in `[scoring]`) regardless of how many results the user requested. This gives the scoring engine a meaningful pool to work with — even ghost text (which only shows 1 result) gets 40 candidates scored before picking the best one.

Note: repo and cwd are **not** used as database filters. The retrieval phase returns commands from all repos and directories. The scoring engine's repo_match and cwd_match signals handle ranking same-context commands higher.

### Empty query (no input yet)

When the query is empty — e.g., when the search overlay first opens before you've typed anything — FTS5 has nothing to search for. Instead, the store switches to a **recent commands** path that bypasses text search entirely:

```rust
// crates/shared/src/sqlite_store.rs — search_commands()

// Empty query: return recent commands (no text search needed)
if query.query.trim().is_empty() {
    return SqliteStore::recent_commands(&conn, search_limit);
}
```

`recent_commands` groups all stored commands by command text, picks the most recent occurrence of each (via `MAX(id)`), includes a frequency count, and returns them ordered by most-recently-used. The scoring engine then re-ranks these by repo match, cwd match, recency, frequency, and Markov chain — so the overlay immediately shows contextually relevant commands before you type a single character.

### Non-empty query (text search + optional vector search)

```rust
// crates/shared/src/sqlite_store.rs — search_commands()

let search_limit = query.candidate_pool_size;

let fts_results = match SqliteStore::fts5_search(&conn, &query, search_limit) {
    Ok(r) => r,
    Err(e) => {
        tracing::warn!("FTS5 search failed (likely bad query): {e}");
        Vec::new()
    }
};

#[cfg(feature = "neural-embeddings")]
let vec_results = SqliteStore::vec_search(&conn, &query, search_limit, &embedder)?;
```

If both text and vector results exist, they're **merged by command text** — if the same command appears in both, their raw scores are combined into one candidate:

```rust
let mut merged: HashMap<String, CommandCandidate> = HashMap::new();
for c in fts_results {
    merged.entry(c.command.command.clone()).or_insert(c);
}
for c in vec_results {
    merged
        .entry(c.command.command.clone())
        .and_modify(|existing| {
            for (k, v) in &c.raw_scores {
                existing.raw_scores.insert(k.clone(), *v);
            }
        })
        .or_insert(c);
}
```

### What the database provides to the scorer

Each candidate comes with:

- The full `Command` record (command text, cwd, repo, timestamp, exit_code, session_id)
- `raw_scores` map — e.g., `{"fts5_rank": 0.8, "frequency": 3.0}` or `{"embedding_similarity": 0.92}`

The frequency count comes from `GROUP BY command` with `COUNT(*)` in the SQL query — the database counts how many times a command was recorded.

---

## Phase 2: Scoring (Rust Layer)

The daemon builds a `ScoringContext` with everything the scorer needs to know about the current moment — where you are, what you just did, what time it is — then passes every candidate through `score_single()`.

```rust
// crates/daemon/src/main.rs — handle_search_request()

let context = ScoringContext {
    current_repo,          // the git repo you're currently in
    current_cwd,           // your current working directory
    query: query_text,     // what you typed
    now: chrono::Utc::now(),
    markov_transitions,    // what usually follows your previous command
    weights: scoring_weights.clone(),  // from config.toml [scoring]
};
let mut recommendations = score_candidates(candidates, &context);
recommendations.truncate(query.limit);  // trim back to requested count
```

Now, the 7 signals:

---

## Signal 1: Repo Match

**In English:** "Was this command run in the same git repository I'm in right now?"

This is a binary signal — 1.0 if yes, 0.0 if no. The intuition is that `cargo build` from your current project is more relevant than `cargo build` from some other project you worked on last month.

**Default weight:** 1.0 (search overlay) · 2.0 (ghost text) · 2.0 (predict next)

```rust
// crates/shared/src/scoring.rs

let repo_score = if let (Some(ref current), Some(ref cmd_repo)) =
    (&context.current_repo, &candidate.command.repo)
{
    if current == cmd_repo {
        1.0
    } else {
        0.0
    }
} else {
    0.0
};
breakdown.insert("repo_match".to_string(), repo_score * w.repo_weight);
```

If you're not in a git repo, or the candidate command wasn't run in a repo, the score is 0 — it can't match what doesn't exist.

---

## Signal 2: CWD (Current Working Directory) Match

**In English:** "Was this command run in the exact same directory I'm in right now?"

Also binary — 1.0 or 0.0. This is more specific than repo match. You might have a monorepo with `frontend/` and `backend/` directories — CWD match helps distinguish `npm start` (run in frontend/) from `python manage.py runserver` (run in backend/).

**Default weight:** 1.0 (search overlay) · 2.0 (ghost text) · 2.0 (predict next)

```rust
let cwd_score = if candidate.command.cwd == context.current_cwd {
    1.0
} else {
    0.0
};
breakdown.insert("cwd_match".to_string(), cwd_score * w.cwd_weight);
```

---

## Signal 3: Recency

**In English:** "How recently was this command run?"

A command you ran 5 minutes ago is probably more relevant than one from 3 months ago. But it shouldn't be a cliff — a command from yesterday is still pretty relevant. So we use **exponential decay** with a configurable half-life.

The math: `score = e^(-hours_ago × ln(2) / half_life)`

With the default half-life of 24 hours:

- Just now: ~1.0
- 24 hours ago: ~0.5
- 48 hours ago: ~0.25
- 1 week ago: ~0.006

**Default half-life (hours):** 720 (search overlay, 30 days) · 168 (ghost text, 1 week) · 336 (predict next, 2 weeks). Recency is not a weighted signal — it multiplies the summed relevance.

```rust
let hours_ago = (context.now - candidate.command.timestamp).num_seconds() as f64 / 3600.0;
let half_life = w.recency_half_life_hours.max(0.01); // avoid division by zero
let recency_score = (-(hours_ago.max(0.0)) * (2.0_f64.ln() / half_life)).exp();
breakdown.insert("recency".to_string(), recency_score * w.recency_weight);
```

The `recency_half_life_hours` config lets you tune the decay. Set it to 1.0 and commands older than a few hours are basically invisible. Set it to 168.0 (one week) and old commands stay relevant much longer.

---

## Signal 4: Frequency

**In English:** "How often has this command been run, relative to other candidates?"

If you've run `cargo build` 50 times and `cargo doc` twice, `cargo build` is probably more useful to you. The database counts occurrences via `GROUP BY command, COUNT(*)`, and the scorer normalizes against the highest-frequency candidate in the current result set.

The math: `score = this_command_count / max_count_across_all_candidates`

So the most frequent candidate always gets 1.0, and everything else is proportional.

**Default weight:** 1.0 (search overlay) · 1.0 (ghost text) · 0.5 (predict next)

```rust
// First, find the max frequency across all candidates (done once before the loop)
let max_freq = candidates
    .iter()
    .filter_map(|c| c.raw_scores.get("frequency"))
    .copied()
    .fold(1.0_f64, f64::max);

// Then, for each candidate:
let freq = candidate.raw_scores.get("frequency").copied().unwrap_or(1.0);
let frequency_score = freq / max_freq;
breakdown.insert("frequency".to_string(), frequency_score * w.frequency_weight);
```

---

## Signal 5: Fuzzy Text Match

**In English:** "How well does my search query match this command's text?"

This catches what the database text search might rank poorly. It has two tiers:

1. **Exact substring match** — if your query appears verbatim inside the command, score is 0.5 + (coverage bonus). Typing "cargo" matches "cargo build --release" with a score based on how much of the command your query covers.

2. **Word-level prefix overlap** — if no substring match, it checks word-by-word. "car bui" would match "cargo build" because "car" is a prefix of "cargo" and "bui" is a prefix of "build".

**Default weight:** 4.0 (search overlay) · 2.0 (ghost text) · 0.0 (predict next — no typed query)

```rust
fn fuzzy_match_score(query: &str, command: &str) -> f64 {
    let query_lower = query.to_lowercase();
    let cmd_lower = command.to_lowercase();

    if query_lower.is_empty() || cmd_lower.is_empty() {
        return 0.0;
    }

    // Exact substring match gets highest score
    if cmd_lower.contains(&query_lower) {
        let coverage = query_lower.len() as f64 / cmd_lower.len().max(1) as f64;
        return (0.5 + 0.5 * coverage).min(1.0);
    }

    // Word-level overlap scoring
    let query_words: Vec<&str> = query_lower.split_whitespace().collect();
    let cmd_words: Vec<&str> = cmd_lower.split_whitespace().collect();

    let mut matches = 0;
    for qw in &query_words {
        for cw in &cmd_words {
            if cw.starts_with(qw) || qw.starts_with(cw) {
                matches += 1;
                break;
            }
        }
    }

    matches as f64 / query_words.len().max(1) as f64
}
```

---

## Signal 6: Markov Chain (Command Sequence)

**In English:** "Given the command I _just_ ran, what do I usually run next — especially in this directory?"

This is the "workflow memory." Every time you run command A followed by command B, the system records that transition scoped to `(repo, cwd)`. Over time, it builds probability tables per repository and per directory:

```
repo: my-project, cwd: /my-project/frontend
  npm install  →  npm run dev  (80%)
  npm install  →  npm test     (20%)

repo: my-project, cwd: /my-project/backend
  npm install  →  npm start    (60%)
  npm install  →  npm test     (40%)
```

The transitions are stored in a `transitions` table with `(repo, cwd, from_command, to_command, count)` and a unique constraint. The daemon tracks the previous command per session so it doesn't create cross-session transitions.

### 3-Level Bayesian Shrinkage: CWD → Repo → Global

Rather than hard-filtering by `cwd`, the scorer uses **3-level Bayesian shrinkage** to blend directory-specific, repo-wide, and cross-repo probabilities:

```
α_cwd  = C / R                                     (confidence in cwd vs repo)
α_repo = R / G                                     (confidence in repo vs global)

p_cwd         = c / C               (0 if C = 0)
p_repo_excl   = (r − c) / (R − C)  (other cwds only — independent prior for level 1)
p_global_excl = (g − r) / (G − R)  (other repos only — independent prior for level 2)

blended_local = α_cwd × p_cwd + (1 − α_cwd) × p_repo_excl
markov_score  = α_repo × blended_local + (1 − α_repo) × p_global_excl
```

Where:

- `R` = total transitions from the previous command in this repo (all cwds)
- `C` = total transitions from the previous command in this repo AND this cwd
- `G` = total transitions from the previous command across ALL repos (superset of R)
- `r` = transitions to this candidate across all cwds in the repo
- `c` = transitions to this candidate from this specific cwd
- `g` = transitions to this candidate across all repos

Each prior excludes the data of the level it anchors, keeping likelihood and prior independent as required by correct Bayesian shrinkage.

**How it behaves:**

| Situation                      | α_cwd | α_repo | Effective prior                            |
| ------------------------------ | ----- | ------ | ------------------------------------------ |
| New repo, new cwd (R=0, G>0)   | 0     | 0      | Pure `p_global_excl`                       |
| Known repo, new cwd (C=0, R>0) | 0     | R/G    | `p_repo_excl` blended with `p_global_excl` |
| Known repo, known cwd          | C/R   | R/G    | All three levels                           |
| No data anywhere (G=0)         | —     | —      | Score 0                                    |

**Default weight:** 1.0 (search overlay) · 1.5 (ghost text) · 4.0 (predict next — primary signal)

```rust
// crates/shared/src/scoring/mod.rs — score_single()

let repo_excl_total = repo_total - cwd_total;
let repo_excl_count = repo_count - cwd_count;

let alpha_cwd = if repo_total > 0 { cwd_total as f64 / repo_total as f64 } else { 0.0 };
let cwd_prob = if cwd_total > 0 { cwd_count as f64 / cwd_total as f64 } else { 0.0 };
let repo_excl_prob = if repo_excl_total > 0 { repo_excl_count as f64 / repo_excl_total as f64 } else { 0.0 };
let blended_local = alpha_cwd * cwd_prob + (1.0 - alpha_cwd) * repo_excl_prob;

let global_excl_total = global_total - repo_total;
let global_excl_count = global_count - repo_count;
let alpha_repo = repo_total as f64 / global_total as f64;
let global_excl_prob = if global_excl_total > 0 { global_excl_count as f64 / global_excl_total as f64 } else { 0.0 };
alpha_repo * blended_local + (1.0 - alpha_repo) * global_excl_prob
```

The handler fetches both repo-scoped and global transitions concurrently (`tokio::join!`) before scoring. The global query omits the repo filter: `WHERE from_command = ?` (vs repo query's `WHERE repo = ? AND from_command = ?`).

If there's no previous command (e.g., first command in a session, or the shell plugin didn't send it), the markov score is 0 for all candidates.

---

## Signal 7: Embedding Similarity

**In English:** "Does this command _mean_ something similar to what I typed, even if the words are different?"

This is the only signal that requires the `neural-embeddings` feature flag. It uses a sentence-transformer model (all-MiniLM-L6-v2) to convert both the query and stored commands into 384-dimensional vectors, then measures cosine similarity.

Why this matters: text search can't find `docker compose up` when you type "start containers." Embedding similarity can, because the model understands semantic meaning.

The embedding is computed at **storage time** (when a command is captured) and at **query time** (when you search). The sqlite-vec virtual table (`vec_commands`) does approximate nearest-neighbor lookup using cosine distance to find the most similar stored commands.

**Default weight:** 3.0 (search overlay) · 0.0 (ghost text) · 0.0 (predict next). Ghost text and predict-next disable embeddings by default — they need lexical or sequence matches, not semantic recall.

```rust
let embedding_score = candidate
    .raw_scores
    .get("embedding_similarity")
    .copied()
    .unwrap_or(0.0);
breakdown.insert(
    "embedding_similarity".to_string(),
    embedding_score * w.embedding_weight,
);
```

Without the `neural-embeddings` feature, `embedding_similarity` is never in `raw_scores`, so `unwrap_or(0.0)` means this signal is always 0. Even if you set `embedding_weight = 100.0` in your config, it contributes nothing — there's no embedder to produce the scores.

---

## Putting It All Together

A concrete example. You're in `/home/user/my-project` (a git repo), you just ran `git add .`, and you type "git" in the search overlay. A candidate `git commit -m "fix bug"` might score like this:

| Signal      | Raw Score                                        | Weight | Contribution |
| ----------- | ------------------------------------------------ | ------ | ------------ |
| repo_match  | 1.0 (same repo)                                  | 3.0    | 3.0          |
| cwd_match   | 1.0 (same dir)                                   | 2.0    | 2.0          |
| recency     | 0.9 (ran 2h ago)                                 | 1.5    | 1.35         |
| frequency   | 0.6 (ran often, but not the most)                | 1.0    | 0.6          |
| fuzzy_match | 0.65 ("git" is substring of "git commit -m ...") | 1.5    | 0.975        |
| markov      | 0.75 (usually follows `git add .`)               | 2.5    | 1.875        |
| embedding   | 0.0 (not compiled with feature)                  | 2.0    | 0.0          |
| **Total**   |                                                  |        | **9.8**      |

Meanwhile, `git log` from a different repo 3 weeks ago might score:

| Signal      | Raw Score | Weight | Contribution |
| ----------- | --------- | ------ | ------------ |
| repo_match  | 0.0       | 3.0    | 0.0          |
| cwd_match   | 0.0       | 2.0    | 0.0          |
| recency     | 0.05      | 1.5    | 0.075        |
| frequency   | 0.1       | 1.0    | 0.1          |
| fuzzy_match | 0.58      | 1.5    | 0.87         |
| markov      | 0.0       | 2.5    | 0.0          |
| **Total**   |           |        | **1.045**    |

`git commit` wins by a mile. The strongest contributors: it's from the same repo (3.0), same directory (2.0), and it's what usually comes after `git add .` (1.875).

---

## Tuning the Weights

All weights are in `config.toml` under `[scoring]`. Some guidelines:

- **Increase `markov_weight`** if you have very predictable workflows (always run the same sequences).
- **Increase `repo_weight`** if you work across many repos and want strong project isolation.
- **Decrease `recency_weight`** (or increase `recency_half_life_hours`) if you frequently need old commands.
- **Set `embedding_weight = 0.0`** to disable semantic scoring even if the feature is compiled in.
- **Increase `frequency_weight`** if you want the system to strongly favor your most-used commands.

The defaults are designed for a general developer workflow. Most people won't need to change them.

## Signal use by user interaction

All three modes now run through the same `score_candidates` engine, so every scoring signal fires in every mode. The differences are (a) which retrieval sources fill the candidate pool, and (b) which independent weight profile applies (`[scoring.search_overlay]`, `[scoring.ghost_text]`, or `[scoring.predict_next]` — see README for full defaults).

| Signal                                  | Ghost text                     | Predict next                             | Search overlay   |
| --------------------------------------- | ------------------------------ | ---------------------------------------- | ---------------- |
| **Retrieval**                           |                                |                                          |                  |
| Prefix LIKE scan                        | ✓                              | ✗                                        | ✗                |
| FTS5 full-text                          | ✗                              | ✗                                        | ✓                |
| Embeddings (semantic)                   | ✗                              | ✗                                        | ✓ (feature flag) |
| Markov transition table (pool seed)     | ✓ (filtered by typed prefix)   | ✓ (primary, query is empty)              | ✓                |
| Recent commands fallback                | ✗                              | ✓ (empty query path)                     | ✓ (empty query)  |
| **Scoring**                             |                                |                                          |                  |
| Recency, Frequency, Repo, CWD, Fuzzy    | ✓                              | ✓                                        | ✓                |
| Markov (3-level Bayesian blend¹)        | ✓                              | ✓                                        | ✓                |
| **Default weight profile (key fields)** | repo 2, cwd 2, fuzzy 2, markov 1.5, embed 0 | repo 2, cwd 2, fuzzy 0, markov 4, freq 0.5, embed 0 | repo 1, cwd 1, fuzzy 4, markov 1, embed 3 |

¹ The 3-level Bayesian shrinkage (CWD → repo → global) is shared by all three modes: the scoring engine receives the same `markov_transitions` + `global_markov_transitions` slices regardless of mode, and `markov_blend_score` computes the identical formula. Only the `markov_weight` (and the other weights in each profile) differ between modes.

Ghost text and predict next now rank the same way structurally; they differ in (a) what gets into the candidate pool (prefix-matched commands vs. recent commands + Markov targets) and (b) which weights dominate (fuzzy/recency for ghost text, Markov for predict next).
