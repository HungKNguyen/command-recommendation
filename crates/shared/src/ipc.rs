use serde::{Deserialize, Serialize};

use crate::types::{Command, Recommendation, SearchQuery};

/// The daemon's response to a SearchRequest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub recommendations: Vec<Recommendation>,
}

/// A request to predict the next likely command based on context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictNext {
    pub previous_command: String,
    pub repo: Option<String>,
    pub cwd: Option<String>,
    pub session_id: String,
}

/// The daemon's response to a PredictNext request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictNextResponse {
    pub recommendations: Vec<Recommendation>,
}

/// Request the daemon to purge a command from history and transitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteCommand {
    pub command: String,
}

/// The daemon's response to a DeleteCommand request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteCommandResponse {
    pub commands_removed: u64,
    pub transitions_removed: u64,
}

/// A status query to the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {}

/// The daemon's response to a Status query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub running: bool,
    pub backend: String,
    pub command_count: u64,
    /// `CARGO_PKG_VERSION` of the running daemon.
    #[serde(default)]
    pub version: String,
    /// Compile-time feature flags that were enabled in the running binary.
    #[serde(default)]
    pub features: Vec<String>,
    /// `true` if the daemon was built with debug_assertions (i.e. not `--release`).
    #[serde(default)]
    pub debug_build: bool,
}

/// All possible messages that can be sent to the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IpcRequest {
    CaptureCommand(Command),
    SearchRequest(SearchQuery),
    PredictNext(PredictNext),
    Status(Status),
    DeleteCommand(DeleteCommand),
}

/// All possible responses from the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IpcResponse {
    Ack,
    SearchResponse(SearchResponse),
    PredictNextResponse(PredictNextResponse),
    StatusResponse(StatusResponse),
    DeleteCommandResponse(DeleteCommandResponse),
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::collections::HashMap;

    #[test]
    fn test_capture_command_serialization() {
        let msg = IpcRequest::CaptureCommand(Command {
            command: "cargo build".to_string(),
            cwd: "/home/user/project".to_string(),
            repo: Some("/home/user/project".to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: "sess-123".to_string(),
        });
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: IpcRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcRequest::CaptureCommand(cmd) => {
                assert_eq!(cmd.command, "cargo build");
                assert_eq!(cmd.exit_code, 0);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_search_request_serialization() {
        let msg = IpcRequest::SearchRequest(SearchQuery {
            query: "cargo".to_string(),
            repo: Some("/home/user/project".to_string()),
            cwd: None,
            previous_command: Some("git status".to_string()),
            limit: 10,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
        });
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: IpcRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcRequest::SearchRequest(req) => {
                assert_eq!(req.query, "cargo");
                assert_eq!(req.limit, 10);
                assert_eq!(req.previous_command, Some("git status".to_string()));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_search_response_serialization() {
        let resp = IpcResponse::SearchResponse(SearchResponse {
            recommendations: vec![Recommendation {
                command: "cargo test".to_string(),
                score: 0.95,
                score_breakdown: HashMap::from([
                    ("fts5".to_string(), 0.8),
                    ("recency".to_string(), 0.15),
                ]),
                repo: None,
                timestamp: None,
            }],
        });
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: IpcResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcResponse::SearchResponse(sr) => {
                assert_eq!(sr.recommendations.len(), 1);
                assert_eq!(sr.recommendations[0].command, "cargo test");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_predict_next_serialization() {
        let msg = IpcRequest::PredictNext(PredictNext {
            previous_command: "git add .".to_string(),
            repo: Some("/home/user/project".to_string()),
            cwd: Some("/home/user/project/src".to_string()),
            session_id: "sess-456".to_string(),
        });
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: IpcRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcRequest::PredictNext(pn) => {
                assert_eq!(pn.previous_command, "git add .");
                assert_eq!(pn.session_id, "sess-456");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_predict_next_response_serialization() {
        let resp = IpcResponse::PredictNextResponse(PredictNextResponse {
            recommendations: vec![
                Recommendation {
                    command: "git commit -m 'feat'".to_string(),
                    score: 0.85,
                    score_breakdown: HashMap::from([("markov".to_string(), 0.85)]),
                    repo: None,
                    timestamp: None,
                },
                Recommendation {
                    command: "git status".to_string(),
                    score: 0.45,
                    score_breakdown: HashMap::from([("markov".to_string(), 0.45)]),
                    repo: None,
                    timestamp: None,
                },
            ],
        });
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: IpcResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcResponse::PredictNextResponse(pnr) => {
                assert_eq!(pnr.recommendations.len(), 2);
                assert_eq!(pnr.recommendations[0].command, "git commit -m 'feat'");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_status_serialization() {
        let msg = IpcRequest::Status(Status {});
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: IpcRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, IpcRequest::Status(_)));
    }

    #[test]
    fn test_status_response_serialization() {
        let resp = IpcResponse::StatusResponse(StatusResponse {
            running: true,
            backend: "sqlite".to_string(),
            command_count: 1234,
            version: "0.1.0".to_string(),
            features: vec!["neural-embeddings".to_string()],
            debug_build: false,
        });
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: IpcResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcResponse::StatusResponse(sr) => {
                assert!(sr.running);
                assert_eq!(sr.backend, "sqlite");
                assert_eq!(sr.command_count, 1234);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_ack_serialization() {
        let resp = IpcResponse::Ack;
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: IpcResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, IpcResponse::Ack));
    }

    #[test]
    fn test_error_serialization() {
        let resp = IpcResponse::Error {
            message: "invalid request".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: IpcResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            IpcResponse::Error { message } => {
                assert_eq!(message, "invalid request");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_newline_delimited_protocol() {
        // Messages are JSON with newline delimiter
        let messages = vec![
            IpcRequest::Status(Status {}),
            IpcRequest::SearchRequest(SearchQuery {
                query: "test".to_string(),
                repo: None,
                cwd: None,
                previous_command: None,
                limit: 5,
                candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
            }),
        ];

        let mut wire = String::new();
        for msg in &messages {
            wire.push_str(&serde_json::to_string(msg).unwrap());
            wire.push('\n');
        }

        let parsed: Vec<IpcRequest> = wire
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(parsed.len(), 2);
        assert!(matches!(parsed[0], IpcRequest::Status(_)));
        assert!(matches!(parsed[1], IpcRequest::SearchRequest(_)));
    }
}
