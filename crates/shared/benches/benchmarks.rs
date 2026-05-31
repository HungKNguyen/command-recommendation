use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};
use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use command_rec_shared::config::ScoringWeights;
use command_rec_shared::scoring::{fuzzy_match_score, score_candidates, ScoringContext};
use command_rec_shared::SqliteStore;
use command_rec_shared::storage::{HistoryStore, Transition};
use command_rec_shared::types::{Command, CommandCandidate, SearchQuery};

/// Generate a unique database name with timestamp + random suffix to avoid
/// collisions when running multiple benchmark processes in parallel.
fn unique_db_name(prefix: &str) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let pid = std::process::id();
    format!("{prefix}_{ts}_{pid}")
}

// ---------------------------------------------------------------------------
// Realistic command corpus
// ---------------------------------------------------------------------------

/// Commands with approximate relative frequency weights.
/// Higher weight = more likely to appear (simulates real shell usage).
const COMMAND_POOL: &[(&str, u32)] = &[
    // High frequency — daily drivers
    ("git status", 50),
    ("git add .", 40),
    ("git commit -m 'wip'", 35),
    ("git push", 30),
    ("git pull", 25),
    ("git diff", 20),
    ("git log --oneline -10", 15),
    ("cargo build", 45),
    ("cargo test", 40),
    ("cargo run", 30),
    ("cargo clippy", 20),
    ("cargo fmt", 15),
    ("cargo build --release", 10),
    ("ls", 35),
    ("ls -la", 25),
    ("cd src", 20),
    ("cd ..", 18),
    ("cat README.md", 10),
    // Medium frequency
    ("npm install", 12),
    ("npm run build", 10),
    ("npm run dev", 15),
    ("npm test", 8),
    ("docker compose up -d", 10),
    ("docker compose down", 8),
    ("docker ps", 12),
    ("docker logs -f web", 6),
    ("python3 manage.py runserver", 8),
    ("python3 -m pytest", 6),
    ("make", 10),
    ("make clean", 5),
    ("grep -rn TODO src/", 8),
    ("curl -s localhost:8080/health", 5),
    // Low frequency — occasional commands
    ("kubectl get pods", 4),
    ("kubectl logs -f deployment/api", 3),
    ("ssh user@server.example.com", 3),
    ("tar czf backup.tar.gz ./data", 2),
    ("find . -name '*.rs' -type f", 3),
    ("cargo doc --open", 2),
    ("git stash", 5),
    ("git stash pop", 5),
    ("git checkout -b feature/new-thing", 3),
    ("git merge main", 2),
    ("echo $PATH", 2),
    ("env | grep RUST", 1),
    ("htop", 2),
    ("df -h", 1),
    ("du -sh .", 1),
    ("vim Cargo.toml", 3),
    ("code .", 4),
];

const REPOS: &[&str] = &[
    "my-project",
    "my-project",       // weighted: more commands from primary repo
    "my-project",
    "api-service",
    "api-service",
    "frontend-app",
    "shared-libs",
    "infra-config",
];

const CWDS: &[&str] = &[
    "/home/user/projects/my-project",
    "/home/user/projects/my-project/src",
    "/home/user/projects/my-project/tests",
    "/home/user/projects/api-service",
    "/home/user/projects/api-service/src",
    "/home/user/projects/frontend-app",
    "/home/user/projects/shared-libs",
    "/tmp",
];

/// Build a weighted command list that can be indexed by `i % len`.
/// Commands appear proportional to their frequency weight.
fn build_weighted_commands() -> Vec<&'static str> {
    let mut pool = Vec::new();
    for &(cmd, weight) in COMMAND_POOL {
        for _ in 0..weight {
            pool.push(cmd);
        }
    }
    pool
}

/// Generate a realistic command for DB seeding.
/// Uses weighted distribution so common commands repeat heavily.
fn make_command(i: usize, weighted_pool: &[&str]) -> Command {
    let cmd = weighted_pool[i % weighted_pool.len()];
    let repo = REPOS[i % REPOS.len()];
    let cwd = CWDS[i % CWDS.len()];
    let hours_ago = (i % 720) as i64; // spread over 30 days

    Command {
        command: cmd.to_string(),
        cwd: cwd.to_string(),
        repo: Some(repo.to_string()),
        timestamp: Utc::now() - chrono::Duration::hours(hours_ago),
        exit_code: if i.is_multiple_of(20) { 1 } else { 0 }, // occasional failures
        session_id: format!("session-{}", i % 8),
    }
}

/// Generate scoring candidates (for pure-scoring benchmarks, no DB involved).
fn generate_candidates(n: usize) -> Vec<CommandCandidate> {
    let weighted = build_weighted_commands();
    let now = Utc::now();

    (0..n)
        .map(|i| {
            let cmd = weighted[i % weighted.len()];
            let cwd = CWDS[i % CWDS.len()];
            let repo = REPOS[i % REPOS.len()];
            let hours_ago = (i as i64) % 168;
            let freq = ((i % 50) + 1) as f64;

            let mut raw_scores = HashMap::new();
            raw_scores.insert("fts5_rank".to_string(), 0.5 + (i % 10) as f64 * 0.05);
            raw_scores.insert("frequency".to_string(), freq);

            CommandCandidate {
                command: Command {
                    command: cmd.to_string(),
                    cwd: cwd.to_string(),
                    repo: Some(repo.to_string()),
                    timestamp: now - chrono::Duration::hours(hours_ago),
                    exit_code: 0,
                    session_id: "bench-session".to_string(),
                },
                raw_scores,
            }
        })
        .collect()
}

fn scoring_context(query: &str) -> ScoringContext {
    let cwd = "/home/user/projects/my-project/src".to_string();
    ScoringContext {
        current_repo: Some("my-project".to_string()),
        current_cwd: cwd.clone(),
        query: query.to_string(),
        now: Utc::now(),
        markov_transitions: vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: cwd.clone(), count: 8, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "cargo run".into(), cwd: cwd.clone(), count: 3, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "git commit -m 'wip'".into(), cwd: cwd.clone(), count: 5, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "cargo clippy".into(), cwd, count: 2, last_seen: chrono::Utc::now() },
        ],
        global_markov_transitions: Vec::new(),
        weights: ScoringWeights::default(),
    }
}

fn build_tokio_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Seed a fresh in-memory SQLite store with `n` realistic commands.
fn seed_sqlite_store(rt: &tokio::runtime::Runtime, n: usize) -> SqliteStore {
    let store = SqliteStore::open_in_memory().unwrap();
    let weighted = build_weighted_commands();
    for i in 0..n {
        let cmd = make_command(i, &weighted);
        rt.block_on(store.save_command(&cmd)).unwrap();
    }
    store
}

fn make_query(query: &str) -> SearchQuery {
    SearchQuery {
        query: query.to_string(),
        repo: None,
        cwd: None,
        previous_command: None,
        limit: 10,
        candidate_pool_size: Some(200),
        prefix_only: false,
        markov_candidates: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// DB sizes used across benchmarks
// ---------------------------------------------------------------------------

const SQLITE_DB_SIZES: &[usize] = &[1_000, 10_000, 50_000];

// ---------------------------------------------------------------------------
// Scoring benchmarks (no DB, pure CPU)
// ---------------------------------------------------------------------------

fn bench_score_candidates(c: &mut Criterion) {
    let mut group = c.benchmark_group("score_candidates");

    for &size in &[10, 50, 200, 500, 1000] {
        let candidates = generate_candidates(size);
        let ctx = scoring_context("cargo");

        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, _| {
            b.iter(|| {
                let c = candidates.clone();
                score_candidates(black_box(c), black_box(&ctx))
            });
        });
    }

    group.finish();
}

// ---------------------------------------------------------------------------
// Fuzzy match benchmarks
// ---------------------------------------------------------------------------

fn bench_fuzzy_match(c: &mut Criterion) {
    let mut group = c.benchmark_group("fuzzy_match_score");

    let cases = [
        ("exact_substring", "cargo", "cargo build --release"),
        ("prefix_match", "car bui", "cargo build --release"),
        ("zero_overlap", "python flask", "cargo build --release"),
        ("long_query", "cargo build release target", "cargo build --release --target x86_64"),
        ("single_char", "c", "cargo build --release"),
        ("multi_word_hit", "git commit", "git commit -m 'wip'"),
        ("partial_overlap", "dock comp", "docker compose up -d"),
    ];

    for (name, query, command) in cases {
        group.bench_with_input(
            BenchmarkId::new("case", name),
            &(query, command),
            |b, (q, cmd)| {
                b.iter(|| fuzzy_match_score(black_box(q), black_box(cmd)));
            },
        );
    }

    group.finish();
}

// ---------------------------------------------------------------------------
// SQLite save_command benchmarks
// ---------------------------------------------------------------------------

fn bench_save_command(c: &mut Criterion) {
    let rt = build_tokio_runtime();
    let weighted = build_weighted_commands();

    c.bench_function("save_command", |b| {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut i = 0usize;
        b.iter(|| {
            let cmd = make_command(i, &weighted);
            rt.block_on(store.save_command(&cmd)).unwrap();
            i += 1;
        });
    });
}

// ---------------------------------------------------------------------------
// SQLite FTS5 search — varied queries × DB sizes
// ---------------------------------------------------------------------------

fn bench_fts5_search(c: &mut Criterion) {
    let rt = build_tokio_runtime();
    let mut group = c.benchmark_group("fts5_search");
    // Larger DBs take longer to seed and bench; give Criterion more time
    group.measurement_time(Duration::from_secs(8));

    // Query categories:
    // - single_word/short_prefix/multi_word/long_query: FTS5 hits expected
    // - fts5_miss: nonsense query, zero FTS5 hits (fast — index says "nothing")
    // - semantic_only: natural language that *would* match via embeddings but
    //   has zero token overlap with stored commands. Without neural-embeddings,
    //   this returns 0 results (same as fts5_miss). With neural-embeddings,
    //   vec_search would find semantically similar commands, adding its latency.
    let queries = [
        ("single_word", "cargo"),
        ("short_prefix", "gi"),
        ("multi_word", "git commit"),
        ("long_query", "docker compose up"),
        ("fts5_miss", "zyxwvut"),
        ("semantic_only", "start containers"),
    ];

    for &db_size in SQLITE_DB_SIZES {
        let store = seed_sqlite_store(&rt, db_size);

        for (query_name, query_text) in &queries {
            let query = make_query(query_text);

            group.bench_with_input(
                BenchmarkId::new(format!("q={query_name}"), db_size),
                &db_size,
                |b, _| {
                    b.iter(|| {
                        rt.block_on(store.search_commands(black_box(&query))).unwrap()
                    });
                },
            );
        }
    }

    group.finish();
}

// ---------------------------------------------------------------------------
// Empty query (recent commands) — DB sizes
// ---------------------------------------------------------------------------

fn bench_empty_query(c: &mut Criterion) {
    let rt = build_tokio_runtime();
    let mut group = c.benchmark_group("empty_query");
    group.measurement_time(Duration::from_secs(8));

    let query = make_query("");

    for &db_size in SQLITE_DB_SIZES {
        let store = seed_sqlite_store(&rt, db_size);

        group.bench_with_input(
            BenchmarkId::new("db_size", db_size),
            &db_size,
            |b, _| {
                b.iter(|| {
                    rt.block_on(store.search_commands(black_box(&query))).unwrap()
                });
            },
        );
    }

    group.finish();
}

// ---------------------------------------------------------------------------
// End-to-end: search + score pipeline — varied queries × DB sizes
// ---------------------------------------------------------------------------

fn bench_search_and_score(c: &mut Criterion) {
    let rt = build_tokio_runtime();
    let mut group = c.benchmark_group("search_and_score");
    group.measurement_time(Duration::from_secs(8));

    let queries = [
        ("single_word", "cargo"),
        ("multi_word", "git commit"),
        ("fts5_miss", "zyxwvut"),
        ("semantic_only", "list running processes"),
    ];

    let bench_cwd = "/home/user/projects/my-project/src".to_string();
    let ctx = ScoringContext {
        current_repo: Some("my-project".to_string()),
        current_cwd: bench_cwd.clone(),
        query: "cargo".to_string(), // overridden per query below
        now: Utc::now(),
        markov_transitions: vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: bench_cwd.clone(), count: 8, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "cargo build".into(), cwd: bench_cwd.clone(), count: 5, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "git commit -m 'wip'".into(), cwd: bench_cwd.clone(), count: 4, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "cargo run".into(), cwd: bench_cwd, count: 2, last_seen: chrono::Utc::now() },
        ],
        global_markov_transitions: Vec::new(),
        weights: ScoringWeights::default(),
    };

    for &db_size in SQLITE_DB_SIZES {
        let store = seed_sqlite_store(&rt, db_size);

        for (query_name, query_text) in &queries {
            let query = make_query(query_text);
            let mut ctx = ctx.clone();
            ctx.query = query_text.to_string();

            group.bench_with_input(
                BenchmarkId::new(format!("q={query_name}"), db_size),
                &db_size,
                |b, _| {
                    b.iter(|| {
                        let candidates = rt
                            .block_on(store.search_commands(black_box(&query)))
                            .unwrap();
                        let mut results = score_candidates(candidates, black_box(&ctx));
                        results.truncate(query.limit);
                        results
                    });
                },
            );
        }
    }

    group.finish();
}

// ---------------------------------------------------------------------------
// Record transition benchmark
// ---------------------------------------------------------------------------

fn bench_record_transition(c: &mut Criterion) {
    let rt = build_tokio_runtime();

    c.bench_function("record_transition", |b| {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut i = 0usize;
        b.iter(|| {
            let from = format!("cmd-from-{}", i % 50);
            let to = format!("cmd-to-{}", i % 50);
            rt.block_on(store.record_transition("repo", "/repo/src", &from, &to))
                .unwrap();
            i += 1;
        });
    });
}

// ---------------------------------------------------------------------------
// MongoDB benchmarks (gated behind BENCH_MONGODB env var)
// ---------------------------------------------------------------------------

fn bench_mongodb(c: &mut Criterion) {
    let conn_string = match std::env::var("BENCH_MONGODB") {
        Ok(s) if !s.is_empty() => s,
        _ => {
            eprintln!(
                "Skipping MongoDB benchmarks. Set BENCH_MONGODB=mongodb://localhost:27017 to enable."
            );
            return;
        }
    };

    let rt = build_tokio_runtime();
    let weighted = build_weighted_commands();

    // Use separate databases for read vs write benchmarks so save_command
    // (which inserts ~150k docs during its measurement window) can't inflate
    // the collection that search benchmarks query.
    let db_read: &str = &unique_db_name("bench_read");
    let db_write: &str = &unique_db_name("bench_write");

    let client = rt.block_on(async {
        mongodb::Client::with_uri_str(&conn_string).await.unwrap()
    });

    // Seed the read database with exactly 5000 commands
    let read_store = rt.block_on(async {
        use command_rec_shared::MongoDbStore;
        client.database(db_read).drop().await.ok();
        MongoDbStore::connect(&conn_string, db_read, None)
            .await
            .expect("Failed to connect to MongoDB for read benchmarks")
    });
    let mongo_db_size = 5000;
    for i in 0..mongo_db_size {
        let cmd = make_command(i, &weighted);
        rt.block_on(read_store.save_command(&cmd)).unwrap();
    }

    // Seed a separate write database for save/transition benchmarks
    let write_store = rt.block_on(async {
        use command_rec_shared::MongoDbStore;
        client.database(db_write).drop().await.ok();
        MongoDbStore::connect(&conn_string, db_write, None)
            .await
            .expect("Failed to connect to MongoDB for write benchmarks")
    });

    // --- Read benchmarks (fixed 5000-doc collection) ---
    // MongoDB scores in-database via recommend() (the aggregation pipeline);
    // text queries require mongot ($search), the empty query does not.
    {
        let mut group = c.benchmark_group("mongodb");
        group.measurement_time(Duration::from_secs(10));
        group.sample_size(30);

        let weights = ScoringWeights::default();
        let queries = [
            ("single_word", "cargo"),
            ("multi_word", "git commit"),
            ("fts5_miss", "zyxwvut"),
            ("semantic_only", "start containers"),
        ];
        for (query_name, query_text) in &queries {
            let query = make_query(query_text);
            group.bench_function(format!("recommend/q={query_name}/5000"), |b| {
                b.iter(|| {
                    rt.block_on(read_store.recommend(black_box(&query), black_box(&weights)))
                        .unwrap()
                });
            });
        }

        let query = make_query("");
        group.bench_function("recommend/empty_query/5000", |b| {
            b.iter(|| {
                rt.block_on(read_store.recommend(black_box(&query), black_box(&weights)))
                    .unwrap()
            });
        });

        group.finish();
    }

    // --- Write benchmarks (separate database, won't inflate read collection) ---
    {
        let mut group = c.benchmark_group("mongodb_write");
        group.measurement_time(Duration::from_secs(10));
        group.sample_size(30);

        let mut i = 0usize;
        group.bench_function("save_command", |b| {
            b.iter(|| {
                let cmd = make_command(i, &weighted);
                rt.block_on(write_store.save_command(&cmd)).unwrap();
                i += 1;
            });
        });

        let mut j = 0usize;
        group.bench_function("record_transition", |b| {
            b.iter(|| {
                let from = format!("cmd-from-{}", j % 50);
                let to = format!("cmd-to-{}", j % 50);
                rt.block_on(write_store.record_transition("repo", "/repo/src", &from, &to))
                    .unwrap();
                j += 1;
            });
        });

        group.finish();
    }

    // Cleanup
    rt.block_on(async {
        client.database(db_read).drop().await.ok();
        client.database(db_write).drop().await.ok();
    });
}

// ---------------------------------------------------------------------------
// MongoDB pipeline scoring benchmarks (gated behind feature flag + env var)
// ---------------------------------------------------------------------------

fn bench_mongo_pipeline(c: &mut Criterion) {
    use command_rec_shared::{MongoDbStore, PipelineContext};

    let conn_string = match std::env::var("BENCH_MONGODB") {
        Ok(s) if !s.is_empty() => s,
        _ => {
            eprintln!(
                "Skipping MongoDB pipeline benchmarks. Set BENCH_MONGODB=mongodb://localhost:27017 to enable."
            );
            return;
        }
    };

    let rt = build_tokio_runtime();
    let mut group = c.benchmark_group("mongo_pipeline");
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(30);

    // Embedder for the hybrid vector branch — only with the neural-embeddings
    // feature. Without it, seeded docs carry no embedding and the pipeline runs
    // $search-only (still a real benchmark, just no $vectorSearch union).
    #[allow(unused_mut, unused_assignments)]
    let mut embedder: Option<std::sync::Arc<dyn command_rec_shared::Embedder>> = None;
    #[cfg(feature = "neural-embeddings")]
    {
        embedder = Some(std::sync::Arc::new(
            command_rec_shared::SentenceEmbedder::new()
                .expect("load embedder for pipeline benchmarks"),
        ));
        eprintln!("Embedder loaded — benchmarking the full hybrid ($search + $vectorSearch) pipeline.");
    }
    #[cfg(not(feature = "neural-embeddings"))]
    eprintln!("No embedder (build with --features neural-embeddings for the vector branch) — $search-only.");

    let db_name: &str = &unique_db_name("bench_pipeline");
    let store = rt.block_on(async {
        let client = mongodb::Client::with_uri_str(&conn_string).await.unwrap();
        client.database(db_name).drop().await.ok();
        MongoDbStore::connect(&conn_string, db_name, embedder.clone())
            .await
            .expect("Failed to connect to MongoDB for pipeline benchmarks")
    });

    // Seed 5000 commands
    let weighted = build_weighted_commands();
    let db_size = 5000;
    eprintln!("Seeding {db_size} commands into MongoDB for pipeline benchmarks...");
    for i in 0..db_size {
        let cmd = make_command(i, &weighted);
        rt.block_on(store.save_command(&cmd)).unwrap();
    }

    // Seed Markov transitions (simulate realistic command sequences)
    let transition_pairs = [
        ("git add .", "git commit -m 'wip'", 30),
        ("git add .", "git status", 15),
        ("git commit -m 'wip'", "git push", 25),
        ("cargo build", "cargo test", 20),
        ("cargo build", "cargo run", 10),
        ("cargo test", "cargo build", 8),
        ("npm install", "npm run dev", 12),
        ("docker compose up -d", "docker ps", 10),
    ];
    for (from, to, count) in &transition_pairs {
        for _ in 0..*count {
            rt.block_on(store.record_transition("my-project", "/home/user/projects/my-project", from, to)).unwrap();
        }
    }

    let weights = ScoringWeights::default();

    // Create the Search indexes on this throwaway DB (requires mongot), then wait
    // until mongot has indexed the seeded docs so $search/$vectorSearch return hits.
    rt.block_on(async {
        use mongodb::bson::doc;
        let db = mongodb::Client::with_uri_str(&conn_string)
            .await
            .unwrap()
            .database(db_name);
        let res = db
            .run_command(doc! {
                "createSearchIndexes": "commands",
                "indexes": [
                    { "name": "command_search", "type": "search",
                      "definition": { "mappings": { "dynamic": false,
                          "fields": { "command": { "type": "string" } } } } },
                    { "name": "embedding_index", "type": "vectorSearch",
                      "definition": { "fields": [ { "type": "vector", "path": "embedding",
                          "numDimensions": 384, "similarity": "cosine" } ] } },
                ]
            })
            .await;
        if let Err(e) = res {
            eprintln!("createSearchIndexes failed (is mongot running on this deployment?): {e}");
        }
    });

    eprintln!("Waiting for mongot to index the seeded documents...");
    {
        let probe = PipelineContext {
            query: "cargo".to_string(),
            current_repo: Some("my-project".to_string()),
            current_cwd: "/home/user/projects/my-project".to_string(),
            previous_command: None,
            prefix_only: false,
            now: Utc::now(),
            weights: weights.clone(),
            limit: 10,
            candidate_pool_size: 200,
        };
        let mut ready = false;
        for i in 0..120 {
            if rt
                .block_on(store.pipeline_search(&probe))
                .map(|r| !r.is_empty())
                .unwrap_or(false)
            {
                ready = true;
                eprintln!("Search index ready after ~{i}s.");
                break;
            }
            if i % 10 == 0 {
                eprintln!("  …still indexing ({i}s)");
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !ready {
            eprintln!("WARNING: search index not ready after 120s; text_query results may be empty.");
        }
    }

    // --- Pipeline search: text queries ---
    let queries = [
        ("single_word", "cargo"),
        ("multi_word", "git commit"),
        ("fts5_miss", "zyxwvut"),
        ("semantic_only", "start containers"),
    ];

    for (query_name, query_text) in &queries {
        let ctx = PipelineContext {
            query: query_text.to_string(),
            current_repo: Some("my-project".to_string()),
            current_cwd: "/home/user/projects/my-project".to_string(),
            previous_command: Some("git add .".to_string()),
            prefix_only: false,
            now: Utc::now(),
            weights: weights.clone(),
            limit: 10,
            candidate_pool_size: 200,
        };

        group.bench_function(format!("search/q={query_name}/5000"), |b| {
            b.iter(|| {
                rt.block_on(store.pipeline_search(black_box(&ctx))).unwrap()
            });
        });
    }

    // --- Pipeline search: empty query ---
    {
        let ctx = PipelineContext {
            query: String::new(),
            current_repo: Some("my-project".to_string()),
            current_cwd: "/home/user/projects/my-project".to_string(),
            previous_command: Some("git add .".to_string()),
            prefix_only: false,
            now: Utc::now(),
            weights: weights.clone(),
            limit: 10,
            candidate_pool_size: 200,
        };

        group.bench_function("search/empty_query/5000", |b| {
            b.iter(|| {
                rt.block_on(store.pipeline_search(black_box(&ctx))).unwrap()
            });
        });
    }

    // --- Pipeline text-query latency (hybrid $search + $vectorSearch) ---
    {
        let pipeline_ctx = PipelineContext {
            query: "cargo".to_string(),
            current_repo: Some("my-project".to_string()),
            current_cwd: "/home/user/projects/my-project/src".to_string(),
            previous_command: Some("git add .".to_string()),
            prefix_only: false,
            now: Utc::now(),
            weights: weights.clone(),
            limit: 10,
            candidate_pool_size: 200,
        };

        group.bench_function("text_query/cargo/5000", |b| {
            b.iter(|| {
                rt.block_on(store.pipeline_search(black_box(&pipeline_ctx))).unwrap()
            });
        });
    }

    // --- Pipeline with no markov context (previous_command = None) ---
    {
        let ctx = PipelineContext {
            query: "cargo".to_string(),
            current_repo: Some("my-project".to_string()),
            current_cwd: "/home/user/projects/my-project".to_string(),
            previous_command: None,
            prefix_only: false,
            now: Utc::now(),
            weights: weights.clone(),
            limit: 10,
            candidate_pool_size: 200,
        };

        group.bench_function("search/no_markov/5000", |b| {
            b.iter(|| {
                rt.block_on(store.pipeline_search(black_box(&ctx))).unwrap()
            });
        });
    }

    group.finish();

    // Cleanup
    rt.block_on(async {
        let client = mongodb::Client::with_uri_str(&conn_string).await.unwrap();
        client.database(db_name).drop().await.ok();
    });
}

// ---------------------------------------------------------------------------
// Neural embeddings benchmarks (gated behind feature flag)
// ---------------------------------------------------------------------------

// When compiled without neural-embeddings, this is a no-op.
#[cfg(not(feature = "neural-embeddings"))]
fn bench_embeddings(c: &mut Criterion) {
    let _ = c;
    eprintln!(
        "Skipping embedding benchmarks. Build with --features neural-embeddings to enable."
    );
}

#[cfg(feature = "neural-embeddings")]
fn bench_embeddings(c: &mut Criterion) {
    use command_rec_shared::embedder::{Embedder, SentenceEmbedder};
    use std::sync::Arc;

    eprintln!("Loading sentence-transformers model for embedding benchmarks...");
    let embedder = Arc::new(
        SentenceEmbedder::new().expect("Failed to load embedding model"),
    );
    let embedder_trait: Arc<dyn Embedder> = embedder.clone();

    let rt = build_tokio_runtime();

    // ----- Bench: single embed() call (model inference) -----
    {
        let mut group = c.benchmark_group("embedding_inference");
        group.sample_size(50); // model inference is ~5-15ms, fewer samples needed

        let queries = [
            ("short", "cargo"),
            ("medium", "git commit -m 'fix bug'"),
            ("long", "docker compose -f docker-compose.prod.yml up -d --build"),
            ("natural_language", "start the development server"),
        ];

        for (name, text) in &queries {
            group.bench_with_input(
                BenchmarkId::new("query", name),
                text,
                |b, text| {
                    b.iter(|| embedder.embed(black_box(text)).unwrap());
                },
            );
        }

        group.finish();
    }

    // ----- Bench: save_command with embedding (insert + vec_commands) -----
    {
        let store =
            SqliteStore::open_in_memory_with_embedder(Some(embedder_trait.clone())).unwrap();
        let weighted = build_weighted_commands();

        c.bench_function("save_command_with_embedding", |b| {
            let mut i = 0usize;
            b.iter(|| {
                let cmd = make_command(i, &weighted);
                rt.block_on(store.save_command(&cmd)).unwrap();
                i += 1;
            });
        });
    }

    // ----- Bench: hybrid search (FTS5 + vec_search) at different DB sizes -----
    {
        let mut group = c.benchmark_group("hybrid_search");
        group.measurement_time(Duration::from_secs(10));
        group.sample_size(30); // each iteration includes model inference

        // Use smaller DB sizes since seeding with embeddings is slow (~10ms per insert)
        let embedding_db_sizes: &[usize] = &[500, 2_000];

        let queries = [
            ("text_hit", "cargo build"),          // FTS5 hit + vector hit
            ("semantic_only", "compile the project"), // FTS5 miss, vector should find cargo build
            ("multi_word", "git commit"),          // FTS5 hit + vector hit
        ];

        for &db_size in embedding_db_sizes {
            eprintln!("Seeding {db_size} commands with embeddings (this takes a moment)...");
            let store =
                SqliteStore::open_in_memory_with_embedder(Some(embedder_trait.clone())).unwrap();
            let weighted = build_weighted_commands();
            for i in 0..db_size {
                let cmd = make_command(i, &weighted);
                rt.block_on(store.save_command(&cmd)).unwrap();
            }

            for (query_name, query_text) in &queries {
                let query = make_query(query_text);

                group.bench_with_input(
                    BenchmarkId::new(format!("q={query_name}"), db_size),
                    &db_size,
                    |b, _| {
                        b.iter(|| {
                            rt.block_on(store.search_commands(black_box(&query))).unwrap()
                        });
                    },
                );
            }

            // Also bench the full pipeline: hybrid search + scoring
            {
                let query = make_query("compile the project");
                let ctx = scoring_context("compile the project");

                group.bench_with_input(
                    BenchmarkId::new("e2e_semantic", db_size),
                    &db_size,
                    |b, _| {
                        b.iter(|| {
                            let candidates = rt
                                .block_on(store.search_commands(black_box(&query)))
                                .unwrap();
                            let mut results = score_candidates(candidates, black_box(&ctx));
                            results.truncate(10);
                            results
                        });
                    },
                );
            }
        }

        group.finish();
    }
}

// ---------------------------------------------------------------------------
// Groups
// ---------------------------------------------------------------------------

criterion_group!(
    benches,
    bench_score_candidates,
    bench_fuzzy_match,
    bench_save_command,
    bench_fts5_search,
    bench_empty_query,
    bench_search_and_score,
    bench_record_transition,
    bench_mongodb,
    bench_mongo_pipeline,
    bench_embeddings,
);
criterion_main!(benches);
