//! IPC request handlers — process_request dispatches to individual handlers.

use std::collections::HashMap;
use std::sync::Arc;

use command_rec_shared::{
    score_candidates, transitions_to_map, Command, IpcRequest, IpcResponse, Recommendation,
    ScoringContext, SearchQuery,
};
use tokio::sync::Mutex;

use command_rec_shared::validate_session_id;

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
    capture: command_rec_shared::CaptureCommand,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    session_tracker: &SessionTracker,
) -> IpcResponse {
    if let Err(e) = validate_session_id(&capture.session_id) {
        tracing::warn!("Invalid session ID in CaptureCommand: {e}");
        return IpcResponse::Error {
            message: format!("invalid session_id: {e}"),
        };
    }

    let command = Command {
        command: capture.command.clone(),
        cwd: capture.cwd.clone(),
        repo: capture.repo.clone(),
        timestamp: capture.timestamp,
        exit_code: capture.exit_code,
        session_id: capture.session_id.clone(),
    };

    if let Err(e) = store.save_command(&command).await {
        tracing::error!("Failed to save command: {e}");
        return IpcResponse::Error {
            message: format!("failed to save command: {e}"),
        };
    }

    let mut tracker = session_tracker.lock().await;
    if let Some(prev_command) = tracker.get(&capture.session_id) {
        let repo = capture.repo.as_deref().unwrap_or("");
        if let Err(e) = store
            .record_transition(repo, prev_command, &capture.command)
            .await
        {
            tracing::warn!("Failed to record transition: {e}");
        }
    }

    tracker.insert(capture.session_id.clone(), capture.command.clone());

    IpcResponse::Ack
}

pub async fn handle_search_request(
    req: command_rec_shared::SearchRequest,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    scoring_weights: &command_rec_shared::ScoringWeights,
) -> IpcResponse {
    let query_text = req.query.clone();
    let current_repo = req.repo.clone();
    let current_cwd = req.cwd.clone().unwrap_or_default();
    let previous_command = req.previous_command.clone();

    let query = SearchQuery {
        query: req.query,
        repo_filter: req.repo,
        cwd_filter: req.cwd,
        previous_command: previous_command.clone(),
        limit: req.limit,
        candidate_pool_size: scoring_weights.candidate_pool_size,
    };

    let markov_transitions = if let Some(ref prev_cmd) = previous_command {
        let repo = current_repo.as_deref().unwrap_or("");
        match store.get_transitions(repo, prev_cmd).await {
            Ok(transitions) => transitions_to_map(&transitions),
            Err(e) => {
                tracing::warn!("Failed to get Markov transitions: {e}");
                HashMap::new()
            }
        }
    } else {
        HashMap::new()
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
