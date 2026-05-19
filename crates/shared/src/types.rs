use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A captured command from the shell.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// The full command text as entered by the user.
    pub command: String,
    /// Working directory when the command was executed.
    pub cwd: String,
    /// Git repository root, if the command was run inside a repo.
    pub repo: Option<String>,
    /// When the command was executed.
    pub timestamp: DateTime<Utc>,
    /// Exit code of the command (0 = success).
    pub exit_code: i32,
    /// Unique identifier for the shell session.
    pub session_id: String,
}

/// Query parameters for searching command history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchQuery {
    /// The search text to match against commands.
    pub query: String,
    /// Filter results to commands run in this git repo.
    pub repo_filter: Option<String>,
    /// Filter results to commands run in this directory.
    pub cwd_filter: Option<String>,
    /// The previously executed command (for Markov chain context).
    pub previous_command: Option<String>,
    /// Maximum number of results to return.
    pub limit: usize,
}

/// A scored command recommendation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recommendation {
    /// The recommended command text.
    pub command: String,
    /// Overall recommendation score (higher is better).
    pub score: f64,
    /// Breakdown of how the score was computed.
    pub score_breakdown: HashMap<String, f64>,
}
