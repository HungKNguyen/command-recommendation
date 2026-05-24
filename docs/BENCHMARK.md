# Benchmarks

Performance benchmarks use [Criterion](https://bheisler.github.io/criterion.rs/book/) and live in `crates/shared/benches/benchmarks.rs`.

## Running benchmarks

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

After running benches, refresh the [Reference numbers](#reference-numbers) tables below by running:

```bash
cargo run --release --bin update_bench_docs
```

The binary reads `target/criterion/*/new/estimates.json` and rewrites the section between the sentinel HTML comments in this file. Re-running without re-running benches is a no-op (idempotent). Cells with no recent measurement render as `—`.

HTML reports are generated in `target/criterion/`. Open `target/criterion/report/index.html` to browse results.

## What's benchmarked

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

## Query types in search benchmarks

| Name            | Example             | Purpose                                                                                                                                      |
| --------------- | ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `single_word`   | `cargo`             | Broad FTS5 match, many hits                                                                                                                  |
| `short_prefix`  | `gi`                | Prefix expansion, tests FTS5 wildcard                                                                                                        |
| `multi_word`    | `git commit`        | Multi-token AND query                                                                                                                        |
| `long_query`    | `docker compose up` | Specific multi-token query                                                                                                                   |
| `fts5_miss`     | `zyxwvut`           | Zero FTS5 hits (measures index-miss cost)                                                                                                    |
| `semantic_only` | `start containers`  | Zero FTS5 hits, but would match via embeddings. Without `neural-embeddings`, same as `fts5_miss`. With it, exercises the vector search path. |

## DB sizes

SQLite benchmarks seed in-memory databases with realistic command distributions:

- **1,000 rows** — light usage
- **10,000 rows** — moderate usage
- **50,000 rows** — matches the default `max_commands` retention limit

Commands are drawn from a weighted pool of ~50 real commands (e.g., `git status` appears 50x more often than `df -h`), distributed across multiple repos and directories.

Embedding benchmarks use smaller sizes (500/2,000) because seeding with model inference is ~5ms per command.

## Interpreting results

### Reading the output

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

### Comparing against previous runs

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

### What the benchmark names mean

The naming convention is `group/variant/parameter`:

```
score_candidates/200          — score 200 candidates (pure CPU)
fts5_search/q=single_word/10000  — FTS5 search for "cargo" in 10k-row DB
empty_query/db_size/50000     — empty query on 50k-row DB
search_and_score/q=multi_word/1000 — full pipeline for "git commit" in 1k-row DB
hybrid_search/q=semantic_only/2000 — FTS5+vector search for "compile the project" in 2k-row DB
embedding_inference/query/short   — embed() call for a short query
```

### HTML reports

Criterion generates HTML reports with plots in `target/criterion/`. Open the index:

```bash
open target/criterion/report/index.html   # macOS
xdg-open target/criterion/report/index.html  # Linux
```

Each benchmark gets a page with:

- **PDF/CDF plots** — distribution of iteration times
- **Regression plot** — iteration time vs. sample size (should be flat)
- **Comparison violin plot** — current vs. previous run (if available)

### Tips for stable results

- Close browsers, Slack, Docker, etc. — background CPU usage adds noise.
- Run twice: the first run establishes a baseline, the second gives you a meaningful comparison.
- Use `-- 'pattern'` to run only the benchmarks you care about instead of the full suite.
- If numbers are noisy, increase measurement time: edit the `group.measurement_time(Duration::from_secs(N))` calls in the benchmark source.

## Reference numbers

The tables below are produced by `cargo run --release --bin update_bench_docs` from the latest `target/criterion/` data on the machine that ran the benches. Your numbers will vary.

<!-- BENCHMARK_RESULTS_START -->
_Last updated: 2026-05-24 02:48 UTC · macos aarch64_

**Search latency (retrieval + scoring):**

| Operation                 | SQLite 1k | SQLite 10k | SQLite 50k | MongoDB 5k | Mongo pipeline 5k |
| ------------------------- | --------- | ---------- | ---------- | ---------- | ----------------- |
| Single word (`cargo`)     | 154us | 883us | 4.5ms | 3.3ms | 5.4ms |
| Multi word (`git commit`) | 79us | 340us | 1.6ms | 4.4ms | 5.4ms |
| Empty query               | 90us | 407us | 1.8ms | 5.2ms | 5.2ms |
| No-match query            | 23us | 22us | 23us | 115us | 413us |

**Write operations:**

| Operation         | SQLite | MongoDB |
| ----------------- | ------ | ------- |
| Save command      | 26us | 66us |
| Record transition | 11us | 75us |

**Scoring engine (pure CPU, no DB):**

| Candidates | Time |
| ---------- | ---- |
| 10         | 16us |
| 200        | 283us |
| 1000       | 1.5ms |

**Pipeline vs Rust scoring (MongoDB 5k, same query):**

| Path                                 | Time |
| ------------------------------------ | ---- |
| MongoDB pipeline (all scoring in DB) | 5.7ms |
| MongoDB retrieval + Rust scoring     | 4.4ms |

**Embedding inference (+ `accelerate` on macOS):**

| Query length                              | Time |
| ----------------------------------------- | ---- |
| Short (`cargo`)                           | 2.6ms |
| Medium (`git commit -m 'fix'`)            | 4.9ms |
| Long (`docker compose ... up -d --build`) | 6.3ms |
<!-- BENCHMARK_RESULTS_END -->

All search paths complete well under 10ms at typical data sizes. The 100ms ghost-text debounce provides ample headroom. Embedding model inference (~3-6ms) is the largest single cost when enabled.
