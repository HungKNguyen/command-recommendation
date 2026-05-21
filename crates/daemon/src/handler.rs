//! IPC request handlers — process_request dispatches to individual handlers.

use std::collections::HashMap;
use std::sync::Arc;

use command_rec_shared::{
    score_candidates, Command, IpcRequest, IpcResponse, Recommendation, ScoringContext, SearchQuery,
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

pub async fn process_request(
    request: IpcRequest,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    backend_name: &str,
    session_tracker: &SessionTracker,
    scoring_weights: &command_rec_shared::ScoringWeights,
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
            })
        }
        IpcRequest::CaptureCommand(capture) => {
            handle_capture_command(capture, store, session_tracker).await
        }
        IpcRequest::SearchRequest(req) => {
            handle_search_request(req, store, scoring_weights).await
        }
        IpcRequest::PredictNext(req) => handle_predict_next(req, store).await,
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
    scoring_weights: &command_rec_shared::ScoringWeights,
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

    let markov_transitions = if let Some(ref prev_cmd) = query.previous_command {
        let repo = current_repo.as_deref().unwrap_or("");
        match store.get_transitions(repo, prev_cmd).await {
            Ok(transitions) => transitions,
            Err(e) => {
                tracing::warn!("Failed to get Markov transitions: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    match store.search_commands(&query).await {
        Ok(candidates) => {
            let context = ScoringContext {
                current_repo,
                current_cwd,
                query: query_text,
                now: chrono::Utc::now(),
                markov_transitions,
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

/// Returns the top 3 most likely next commands based on Markov transition
/// probabilities. Unlike search, this uses raw transition counts and does
/// not apply configurable scoring weights.
async fn handle_predict_next(
    req: command_rec_shared::PredictNext,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
) -> IpcResponse {
    let repo = req.repo.as_deref().unwrap_or("");

    match store.get_transitions(repo, &req.previous_command).await {
        Ok(transitions) => {
            let total_count: u64 = transitions.iter().map(|t| t.count).sum();
            let mut recommendations: Vec<Recommendation> = transitions
                .into_iter()
                .map(|t| {
                    let score = if total_count > 0 {
                        t.count as f64 / total_count as f64
                    } else {
                        0.0
                    };
                    Recommendation {
                        command: t.to_command,
                        score,
                        score_breakdown: HashMap::from([("markov".to_string(), score)]),
                        repo: None,
                        timestamp: None,
                    }
                })
                .collect();

            recommendations
                .sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            recommendations.truncate(3);

            IpcResponse::PredictNextResponse(command_rec_shared::PredictNextResponse {
                recommendations,
            })
        }
        Err(e) => {
            tracing::error!("Predict next failed: {e}");
            IpcResponse::Error {
                message: format!("predict next failed: {e}"),
            }
        }
    }
}
