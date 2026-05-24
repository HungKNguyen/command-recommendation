use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, Json};
use axum::routing::get;
use axum::Router;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use command_rec_shared::{
    score_candidates, BackendChoice, CommandCandidate, Config, HistoryStore,
    MongoDbStore, ScoringContext, ScoringWeights, SearchDebugInfo, SearchQuery, SqliteStore,
    Transition,
};

struct AppState {
    store: Arc<dyn HistoryStore>,
    config: Config,
    /// Live, mutable per-mode weights. Seeded from config at startup; rescore mutates these
    /// so subsequent searches reflect UI slider state.
    live_weights: Mutex<LiveWeights>,
    /// Cached candidates from the last search (for instant re-scoring).
    last_candidates: Mutex<Option<CachedSearch>>,
    /// Separate reference to MongoDB store for pipeline scoring (only set when backend is MongoDB).
    #[cfg(feature = "mongo-pipeline")]
    mongo_store: Option<Arc<MongoDbStore>>,
}

struct LiveWeights {
    search_overlay: ScoringWeights,
    ghost_text: ScoringWeights,
    predict_next: ScoringWeights,
}

impl LiveWeights {
    fn get(&self, mode: Mode) -> &ScoringWeights {
        match mode {
            Mode::SearchOverlay => &self.search_overlay,
            Mode::GhostText => &self.ghost_text,
            Mode::PredictNext => &self.predict_next,
        }
    }

    fn get_mut(&mut self, mode: Mode) -> &mut ScoringWeights {
        match mode {
            Mode::SearchOverlay => &mut self.search_overlay,
            Mode::GhostText => &mut self.ghost_text,
            Mode::PredictNext => &mut self.predict_next,
        }
    }
}

struct CachedSearch {
    candidates: Vec<CommandCandidate>,
    markov_transitions: Vec<Transition>,
    global_markov_transitions: Vec<Transition>,
    query_text: String,
    current_repo: Option<String>,
    current_cwd: String,
}

#[derive(Debug, Deserialize)]
struct SearchParams {
    #[serde(default)]
    q: String,
    repo: Option<String>,
    cwd: Option<String>,
    previous_command: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    mode: Mode,
}

fn default_limit() -> usize {
    10
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    SearchOverlay,
    GhostText,
    PredictNext,
}

async fn live_weights_for(state: &AppState, mode: Mode) -> ScoringWeights {
    state.live_weights.lock().await.get(mode).clone()
}

#[derive(Debug, Deserialize)]
struct RescoreParams {
    #[serde(default = "default_limit")]
    limit: usize,
    repo_weight: Option<f64>,
    cwd_weight: Option<f64>,
    frequency_weight: Option<f64>,
    fuzzy_match_weight: Option<f64>,
    markov_weight: Option<f64>,
    embedding_weight: Option<f64>,
    recency_half_life_hours: Option<f64>,
    recency_floor: Option<f64>,
    #[serde(default)]
    mode: Mode,
}

#[derive(Serialize)]
struct SearchResponse {
    query: QueryInfo,
    db_query: SearchDebugInfo,
    raw_candidates: Vec<RawCandidateInfo>,
    scored_results: Vec<ScoredResult>,
    weights_used: WeightsInfo,
    config_default_weights: WeightsInfo,
    timing_ms: f64,
}

#[derive(Serialize)]
struct QueryInfo {
    text: String,
    repo: Option<String>,
    cwd: Option<String>,
    previous_command: Option<String>,
    limit: usize,
    candidate_pool_size: usize,
}

#[derive(Serialize)]
struct RawCandidateInfo {
    command: String,
    repo: Option<String>,
    cwd: String,
    timestamp: String,
    raw_scores: HashMap<String, f64>,
}

#[derive(Serialize)]
struct ScoredResult {
    rank: usize,
    command: String,
    total_score: f64,
    breakdown: HashMap<String, f64>,
    repo: Option<String>,
    timestamp: Option<String>,
}

#[derive(Serialize, Clone)]
struct WeightsInfo {
    repo_weight: f64,
    cwd_weight: f64,
    frequency_weight: f64,
    fuzzy_match_weight: f64,
    markov_weight: f64,
    embedding_weight: f64,
    recency_half_life_hours: f64,
    recency_floor: f64,
}

impl From<&ScoringWeights> for WeightsInfo {
    fn from(w: &ScoringWeights) -> Self {
        Self {
            repo_weight: w.repo_weight,
            cwd_weight: w.cwd_weight,
            frequency_weight: w.frequency_weight,
            fuzzy_match_weight: w.fuzzy_match_weight,
            markov_weight: w.markov_weight,
            embedding_weight: w.embedding_weight,
            recency_half_life_hours: w.recency_half_life_hours,
            recency_floor: w.recency_floor,
        }
    }
}

#[derive(Serialize)]
struct StatusResponse {
    backend: String,
    command_count: u64,
    pipeline_available: bool,
    cwd: String,
    repo: Option<String>,
}

fn detect_current_cwd() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_default()
}

fn detect_current_repo(cwd: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[derive(Serialize)]
struct RescoreResponse {
    scored_results: Vec<ScoredResult>,
    weights_used: WeightsInfo,
    config_default_weights: WeightsInfo,
    timing_ms: f64,
}

fn config_weights_for(config: &Config, mode: Mode) -> &ScoringWeights {
    match mode {
        Mode::SearchOverlay => &config.scoring.search_overlay,
        Mode::GhostText => &config.scoring.ghost_text,
        Mode::PredictNext => &config.scoring.predict_next,
    }
}

fn score_and_format(
    candidates: Vec<CommandCandidate>,
    context: &ScoringContext,
    limit: usize,
) -> Vec<ScoredResult> {
    let mut recs = score_candidates(candidates, context);
    recs.truncate(limit);
    recs.into_iter()
        .enumerate()
        .map(|(i, r)| ScoredResult {
            rank: i + 1,
            command: r.command,
            total_score: r.score,
            breakdown: r.score_breakdown,
            repo: r.repo,
            timestamp: r.timestamp,
        })
        .collect()
}

async fn handle_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, StatusCode> {
    let start = Instant::now();

    let cwd = params.cwd.clone().unwrap_or_default();
    let repo = params.repo.clone();

    // Mode shapes the request:
    //  - predict_next forces empty query (recent + Markov-seeded pool).
    //  - ghost_text restricts FTS to prefix-only matches.
    let effective_query = if params.mode == Mode::PredictNext {
        String::new()
    } else {
        params.q.clone()
    };
    let mode_weights = live_weights_for(&state, params.mode).await;
    let query = SearchQuery {
        query: effective_query.clone(),
        repo: repo.clone(),
        cwd: params.cwd.clone(),
        previous_command: params.previous_command.clone(),
        limit: params.limit,
        candidate_pool_size: Some(mode_weights.candidate_pool_size),
        prefix_only: params.mode == Mode::GhostText,
        markov_candidates: Vec::new(),
    };

    let (candidates, debug_info) = state
        .store
        .search_commands_debug(&query)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // Fetch Markov transitions (all cwds — scorer handles blending)
    let (markov_transitions, global_markov_transitions): (Vec<Transition>, Vec<Transition>) =
        if let Some(ref prev_cmd) = params.previous_command {
            let r = repo.as_deref().unwrap_or("");
            let repo_fut = state.store.get_transitions(r, prev_cmd);
            let global_fut = state.store.get_global_transitions(prev_cmd);
            let (repo_res, global_res) = tokio::join!(repo_fut, global_fut);
            (repo_res.unwrap_or_default(), global_res.unwrap_or_default())
        } else {
            (Vec::new(), Vec::new())
        };

    let weights = mode_weights.clone();
    let context = ScoringContext {
        current_repo: repo.clone(),
        current_cwd: cwd.clone(),
        query: effective_query.clone(),
        now: chrono::Utc::now(),
        markov_transitions: markov_transitions.clone(),
        global_markov_transitions: global_markov_transitions.clone(),
        weights: weights.clone(),
    };

    let raw_candidates: Vec<RawCandidateInfo> = candidates
        .iter()
        .map(|c| RawCandidateInfo {
            command: c.command.command.clone(),
            repo: c.command.repo.clone(),
            cwd: c.command.cwd.clone(),
            timestamp: c.command.timestamp.to_rfc3339(),
            raw_scores: c.raw_scores.clone(),
        })
        .collect();

    let scored_results = score_and_format(candidates.clone(), &context, params.limit);

    // Cache for rescore
    *state.last_candidates.lock().await = Some(CachedSearch {
        candidates,
        markov_transitions,
        global_markov_transitions,
        query_text: effective_query.clone(),
        current_repo: repo.clone(),
        current_cwd: cwd.clone(),
    });

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    Ok(Json(SearchResponse {
        query: QueryInfo {
            text: effective_query,
            repo,
            cwd: params.cwd,
            previous_command: params.previous_command,
            limit: params.limit,
            candidate_pool_size: mode_weights.candidate_pool_size,
        },
        db_query: debug_info,
        raw_candidates,
        scored_results,
        weights_used: WeightsInfo::from(&weights),
        config_default_weights: WeightsInfo::from(config_weights_for(&state.config, params.mode)),
        timing_ms: (elapsed * 100.0).round() / 100.0,
    }))
}

async fn handle_rescore(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RescoreParams>,
) -> Result<Json<RescoreResponse>, StatusCode> {
    let start = Instant::now();

    let cached = state.last_candidates.lock().await;
    let cached = cached.as_ref().ok_or(StatusCode::BAD_REQUEST)?;

    // Persist any provided overrides into AppState so subsequent searches reflect them.
    let weights = {
        let mut lw = state.live_weights.lock().await;
        let w = lw.get_mut(params.mode);
        if let Some(v) = params.repo_weight {
            w.repo_weight = v;
        }
        if let Some(v) = params.cwd_weight {
            w.cwd_weight = v;
        }
        if let Some(v) = params.frequency_weight {
            w.frequency_weight = v;
        }
        if let Some(v) = params.fuzzy_match_weight {
            w.fuzzy_match_weight = v;
        }
        if let Some(v) = params.markov_weight {
            w.markov_weight = v;
        }
        if let Some(v) = params.embedding_weight {
            w.embedding_weight = v;
        }
        if let Some(v) = params.recency_half_life_hours {
            w.recency_half_life_hours = v;
        }
        if let Some(v) = params.recency_floor {
            w.recency_floor = v;
        }
        w.clone()
    };

    let context = ScoringContext {
        current_repo: cached.current_repo.clone(),
        current_cwd: cached.current_cwd.clone(),
        query: cached.query_text.clone(),
        now: chrono::Utc::now(),
        markov_transitions: cached.markov_transitions.clone(),
        global_markov_transitions: cached.global_markov_transitions.clone(),
        weights: weights.clone(),
    };

    let scored_results = score_and_format(cached.candidates.clone(), &context, params.limit);

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    Ok(Json(RescoreResponse {
        scored_results,
        weights_used: WeightsInfo::from(&weights),
        config_default_weights: WeightsInfo::from(config_weights_for(&state.config, params.mode)),
        timing_ms: (elapsed * 100.0).round() / 100.0,
    }))
}

async fn handle_status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<StatusResponse>, StatusCode> {
    let backend = match state.config.backend {
        BackendChoice::Sqlite => "sqlite",
        BackendChoice::Mongodb => "mongodb",
    };
    let count = state
        .store
        .count_commands()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let pipeline_available = {
        #[cfg(feature = "mongo-pipeline")]
        { state.mongo_store.is_some() }
        #[cfg(not(feature = "mongo-pipeline"))]
        { false }
    };

    let cwd = detect_current_cwd();
    let repo = if cwd.is_empty() { None } else { detect_current_repo(&cwd) };

    Ok(Json(StatusResponse {
        backend: backend.to_string(),
        command_count: count,
        pipeline_available,
        cwd,
        repo,
    }))
}

#[cfg(feature = "mongo-pipeline")]
#[derive(Serialize)]
struct PipelineSearchResponse {
    scored_results: Vec<ScoredResult>,
    pipeline_json: String,
    weights_used: WeightsInfo,
    timing_ms: f64,
}

#[cfg(feature = "mongo-pipeline")]
async fn handle_pipeline_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Result<Json<PipelineSearchResponse>, StatusCode> {
    use command_rec_shared::PipelineContext;

    let mongo = state.mongo_store.as_ref().ok_or(StatusCode::BAD_REQUEST)?;
    let start = Instant::now();

    let weights = live_weights_for(&state, params.mode).await;
    let effective_query = if params.mode == Mode::PredictNext {
        String::new()
    } else {
        params.q.clone()
    };
    let ctx = PipelineContext {
        query: effective_query,
        current_repo: params.repo.clone(),
        current_cwd: params.cwd.clone().unwrap_or_default(),
        previous_command: params.previous_command.clone(),
        now: chrono::Utc::now(),
        weights: weights.clone(),
        limit: params.limit,
        candidate_pool_size: weights.candidate_pool_size,
    };

    let (results, pipeline_docs) = mongo
        .pipeline_search_raw(&ctx)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let pipeline_json = pipeline_docs
        .iter()
        .map(|d| serde_json::to_string_pretty(d).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",\n");
    let pipeline_json = format!("[\n{pipeline_json}\n]");

    let scored_results: Vec<ScoredResult> = results
        .into_iter()
        .enumerate()
        .map(|(i, r)| ScoredResult {
            rank: i + 1,
            command: r.command,
            total_score: r.total_score,
            breakdown: r.breakdown,
            repo: r.repo,
            timestamp: Some(r.timestamp),
        })
        .collect();

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    Ok(Json(PipelineSearchResponse {
        scored_results,
        pipeline_json,
        weights_used: WeightsInfo::from(&weights),
        timing_ms: (elapsed * 100.0).round() / 100.0,
    }))
}

async fn handle_index() -> Html<&'static str> {
    Html(include_str!("demo.html"))
}

pub fn run(config: Config, port: u16) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create tokio runtime");

    rt.block_on(async move {
        let store: Arc<dyn HistoryStore> = match config.backend {
            BackendChoice::Sqlite => {
                #[allow(unused_mut)]
                let mut embedder_opt: Option<Arc<dyn command_rec_shared::Embedder>> = None;
                #[cfg(feature = "neural-embeddings")]
                {
                    use command_rec_shared::{Embedder, SentenceEmbedder};
                    match SentenceEmbedder::new() {
                        Ok(e) => embedder_opt = Some(Arc::new(e) as Arc<dyn Embedder>),
                        Err(e) => {
                            eprintln!("Warning: could not load embedder: {e}");
                        }
                    }
                }
                Arc::new(
                    SqliteStore::open(&config.sqlite_db_path, embedder_opt)
                        .expect("Failed to open SQLite database"),
                )
            }
            BackendChoice::Mongodb => {
                let conn = config
                    .mongodb_connection_string
                    .as_deref()
                    .unwrap_or("mongodb://localhost:27017");
                Arc::new(
                    MongoDbStore::connect(conn, &config.mongodb_database_name, None)
                        .await
                        .expect("Failed to connect to MongoDB"),
                )
            }
        };

        // Keep a typed reference to the MongoDB store for pipeline scoring.
        #[cfg(feature = "mongo-pipeline")]
        let mongo_store: Option<Arc<MongoDbStore>> = if matches!(config.backend, BackendChoice::Mongodb) {
            let conn = config
                .mongodb_connection_string
                .as_deref()
                .unwrap_or("mongodb://localhost:27017");
            Some(Arc::new(
                MongoDbStore::connect(conn, &config.mongodb_database_name, None)
                    .await
                    .expect("Failed to connect to MongoDB for pipeline"),
            ))
        } else {
            None
        };

        let live_weights = LiveWeights {
            search_overlay: config.scoring.search_overlay.clone(),
            ghost_text: config.scoring.ghost_text.clone(),
            predict_next: config.scoring.predict_next.clone(),
        };

        let state = Arc::new(AppState {
            store,
            config,
            live_weights: Mutex::new(live_weights),
            last_candidates: Mutex::new(None),
            #[cfg(feature = "mongo-pipeline")]
            mongo_store,
        });

        let app = {
            let r = Router::new()
                .route("/", get(handle_index))
                .route("/api/search", get(handle_search))
                .route("/api/rescore", get(handle_rescore))
                .route("/api/status", get(handle_status));

            #[cfg(feature = "mongo-pipeline")]
            let r = r.route("/api/search-pipeline", get(handle_pipeline_search));

            r.with_state(state)
        };

        let addr = format!("127.0.0.1:{port}");
        println!("Debug server running at http://localhost:{port}");
        println!("Press Ctrl+C to stop.");

        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .expect("Failed to bind port");
        axum::serve(listener, app)
            .await
            .expect("Server error");
    });
}
