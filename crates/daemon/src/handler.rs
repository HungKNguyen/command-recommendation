//! IPC request handlers — process_request dispatches to individual handlers.

use std::collections::HashMap;
use std::sync::Arc;

use command_rec_shared::{
    score_candidates, Command, IpcRequest, IpcResponse, ScoringConfig, ScoringContext,
    ScoringWeights, SearchQuery,
};
use tokio::sync::Mutex;

use command_rec_shared::validate_session_id;

const MAX_COMMAND_LEN: usize = 8192;
const MAX_PATH_LEN: usize = 4096;
const MAX_SESSION_ID_LEN: usize = 256;
const MAX_LIMIT: usize = 200;
const MAX_POOL_SIZE: usize = 2000;
const MAX_SESSION_TRACKER_ENTRIES: usize = 10_000;

/// Tracks the previous command per session for Markov transition recording.
pub type SessionTracker = Arc<Mutex<HashMap<String, String>>>;

/// Compile-time feature flags enabled in this daemon binary. Kept in sync by
/// hand with `crates/daemon/Cargo.toml [features]`.
fn enabled_features() -> Vec<String> {
    let mut f = Vec::new();
    if cfg!(feature = "neural-embeddings") {
        f.push("neural-embeddings".to_string());
    }
    if cfg!(feature = "accelerate") {
        f.push("accelerate".to_string());
    }
    if cfg!(feature = "mongo-pipeline") {
        f.push("mongo-pipeline".to_string());
    }
    f
}

pub async fn process_request(
    request: IpcRequest,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    backend_name: &str,
    session_tracker: &SessionTracker,
    scoring: &ScoringConfig,
) -> IpcResponse {
    match request {
        IpcRequest::Status(_) => {
            let command_count = match store.count_commands().await {
                Ok(count) => count,
                Err(e) => {
                    tracing::warn!("Failed to count commands: {e}");
                    0
                }
            };
            IpcResponse::StatusResponse(command_rec_shared::StatusResponse {
                running: true,
                backend: backend_name.to_string(),
                command_count,
                version: env!("CARGO_PKG_VERSION").to_string(),
                features: enabled_features(),
                debug_build: cfg!(debug_assertions),
            })
        }
        IpcRequest::CaptureCommand(capture) => {
            handle_capture_command(capture, store, session_tracker).await
        }
        IpcRequest::SearchRequest(req) => {
            let weights = if req.prefix_only {
                scoring.ghost_text_weights()
            } else {
                scoring.search_overlay_weights()
            };
            handle_search_request(req, store, weights).await
        }
        IpcRequest::PredictNext(req) => handle_predict_next(req, store, scoring).await,
        IpcRequest::DeleteCommand(req) => handle_delete_command(req, store).await,
    }
}

async fn handle_delete_command(
    req: command_rec_shared::DeleteCommand,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
) -> IpcResponse {
    if req.command.is_empty() {
        return IpcResponse::Error {
            message: "command is empty".into(),
        };
    }
    if req.command.len() > MAX_COMMAND_LEN {
        return IpcResponse::Error {
            message: "command too long".into(),
        };
    }
    match store.delete_command_by_text(&req.command).await {
        Ok(outcome) => IpcResponse::DeleteCommandResponse(
            command_rec_shared::DeleteCommandResponse {
                commands_removed: outcome.commands_removed,
                transitions_removed: outcome.transitions_removed,
            },
        ),
        Err(e) => {
            tracing::error!("Failed to delete command: {e}");
            IpcResponse::Error {
                message: format!("failed to delete command: {e}"),
            }
        }
    }
}

async fn handle_capture_command(
    command: Command,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    session_tracker: &SessionTracker,
) -> IpcResponse {
    if let Err(e) = validate_session_id(&command.session_id) {
        tracing::warn!("Invalid session ID in CaptureCommand: {e}");
        return IpcResponse::Error {
            message: format!("invalid session_id: {e}"),
        };
    }
    if command.session_id.len() > MAX_SESSION_ID_LEN {
        return IpcResponse::Error { message: "session_id too long".into() };
    }
    if command.command.len() > MAX_COMMAND_LEN {
        return IpcResponse::Error { message: "command too long".into() };
    }
    if command.cwd.len() > MAX_PATH_LEN {
        return IpcResponse::Error { message: "cwd too long".into() };
    }
    if command.repo.as_deref().unwrap_or("").len() > MAX_PATH_LEN {
        return IpcResponse::Error { message: "repo too long".into() };
    }

    if let Err(e) = store.save_command(&command).await {
        tracing::error!("Failed to save command: {e}");
        return IpcResponse::Error {
            message: format!("failed to save command: {e}"),
        };
    }

    let mut tracker = session_tracker.lock().await;
    if let Some(prev_command) = tracker.get(&command.session_id) {
        let repo = command.repo.as_deref().unwrap_or("");
        let cwd = &command.cwd;
        if let Err(e) = store
            .record_transition(repo, cwd, prev_command, &command.command)
            .await
        {
            tracing::warn!("Failed to record transition: {e}");
        }
    }

    // Evict oldest entry if the tracker has grown too large.
    if tracker.len() >= MAX_SESSION_TRACKER_ENTRIES {
        if let Some(key) = tracker.keys().next().cloned() {
            tracker.remove(&key);
        }
    }
    tracker.insert(command.session_id.clone(), command.command.clone());

    IpcResponse::Ack
}

pub async fn handle_search_request(
    mut query: SearchQuery,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    scoring_weights: &ScoringWeights,
) -> IpcResponse {
    let pool_size = query
        .candidate_pool_size
        .unwrap_or(scoring_weights.candidate_pool_size)
        .min(MAX_POOL_SIZE);
    query.candidate_pool_size = Some(pool_size);
    query.limit = query.limit.min(MAX_LIMIT);

    let query_text = query.query.clone();
    let current_repo = query.repo.clone();
    let current_cwd = query.cwd.clone().unwrap_or_default();

    let (markov_transitions, global_markov_transitions) =
        if let Some(ref prev_cmd) = query.previous_command {
            let repo = current_repo.as_deref().unwrap_or("");
            let repo_fut = store.get_transitions(repo, prev_cmd);
            let global_fut = store.get_global_transitions(prev_cmd);
            let (repo_res, global_res) = tokio::join!(repo_fut, global_fut);
            let repo_t = repo_res.unwrap_or_else(|e| {
                tracing::warn!("Failed to get Markov transitions: {e}");
                Vec::new()
            });
            let global_t = global_res.unwrap_or_else(|e| {
                tracing::warn!("Failed to get global Markov transitions: {e}");
                Vec::new()
            });
            (repo_t, global_t)
        } else {
            (Vec::new(), Vec::new())
        };

    // Seed retrieval with Markov transition targets so high-probability next-commands
    // can compete in the candidate pool even when text search wouldn't have found them.
    if !markov_transitions.is_empty() || !global_markov_transitions.is_empty() {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cands: Vec<String> = Vec::new();
        for t in markov_transitions.iter().chain(global_markov_transitions.iter()) {
            if seen.insert(t.to_command.clone()) {
                cands.push(t.to_command.clone());
            }
        }
        query.markov_candidates = cands;
    }

    match store.search_commands(&query).await {
        Ok(candidates) => {
            let context = ScoringContext {
                current_repo,
                current_cwd,
                query: query_text,
                now: chrono::Utc::now(),
                markov_transitions,
                global_markov_transitions,
                weights: scoring_weights.clone(),
            };
            let mut recommendations = score_candidates(candidates, &context);
            recommendations.truncate(query.limit);
            IpcResponse::SearchResponse(command_rec_shared::SearchResponse { recommendations })
        }
        Err(e) => {
            tracing::error!("Search failed: {e}");
            IpcResponse::Error {
                message: format!("search failed: {e}"),
            }
        }
    }
}

/// Predict the next likely command after `previous_command` using the full scoring
/// engine. Retrieval seeds the pool with Markov transition targets so they can
/// surface even without a text query, and the predict-next weight profile (high
/// `markov_weight`) elevates them above ambient recent commands.
async fn handle_predict_next(
    req: command_rec_shared::PredictNext,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    scoring: &ScoringConfig,
) -> IpcResponse {
    let weights = scoring.predict_next_weights();
    let query = SearchQuery {
        query: String::new(),
        repo: req.repo.clone(),
        cwd: req.cwd.clone(),
        previous_command: Some(req.previous_command.clone()),
        limit: 3,
        candidate_pool_size: Some(weights.candidate_pool_size),
        prefix_only: false,
        markov_candidates: Vec::new(),
    };
    match handle_search_request(query, store, weights).await {
        IpcResponse::SearchResponse(sr) => {
            IpcResponse::PredictNextResponse(command_rec_shared::PredictNextResponse {
                recommendations: sr.recommendations,
            })
        }
        other => other,
    }
}
