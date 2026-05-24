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
    /// Current git repo (used by scoring engine for repo_match signal, not as a DB filter).
    #[serde(default)]
    pub repo: Option<String>,
    /// Current working directory (used by scoring engine for cwd_match signal, not as a DB filter).
    #[serde(default)]
    pub cwd: Option<String>,
    /// The previously executed command (for Markov chain context).
    pub previous_command: Option<String>,
    /// Maximum number of results to return.
    pub limit: usize,
    /// Number of candidates to fetch from the database before scoring.
    /// None means use the default from config.
    #[serde(default)]
    pub candidate_pool_size: Option<usize>,
    /// When true, skip FTS5/embedding search and use a fast LIKE prefix scan instead.
    #[serde(default)]
    pub prefix_only: bool,
    /// Extra candidate commands (e.g., Markov transition targets) to hydrate
    /// from the `commands` table and union into the search candidate pool.
    /// In prefix_only mode, only those starting with `query` are kept.
    #[serde(default)]
    pub markov_candidates: Vec<String>,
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
    /// The git repo where the command was last run (for display in overlay).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub repo: Option<String>,
    /// The timestamp when the command was last run (RFC3339, for display in overlay).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub timestamp: Option<String>,
}

/// A search candidate with full command metadata and raw backend scores.
/// Used as an intermediate type between backend search and heuristic scoring.
#[derive(Debug, Clone)]
pub struct CommandCandidate {
    /// The full command record.
    pub command: Command,
    /// Raw scores from the backend (e.g., fts5_rank, text_score, embedding_similarity).
    pub raw_scores: HashMap<String, f64>,
}

/// Debug information about a search query, for the demo/debug UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchDebugInfo {
    /// Which backend handled the query ("sqlite" or "mongodb").
    pub backend: String,
    /// The raw query sent to the database (FTS5 SQL or MongoDB pipeline JSON).
    pub raw_query: String,
    /// Number of candidates returned by the database before scoring.
    pub candidates_found: usize,
}
