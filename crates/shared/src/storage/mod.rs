pub mod mongodb;
pub mod sqlite;

use crate::types::{Command, CommandCandidate, SearchDebugInfo, SearchQuery};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashSet;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("database error: {0}")]
    Database(String),
    #[error("connection error: {0}")]
    Connection(String),
}

/// Result of a delete-command-by-text operation across the commands and
/// transitions tables. Counts deleted rows for each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteOutcome {
    pub commands_removed: u64,
    pub transitions_removed: u64,
}

/// Transition record representing a from_command -> to_command pair with a count.
/// Scoped to a `(repo, cwd)` pair for directory-specific workflow patterns.
#[derive(Debug, Clone)]
pub struct Transition {
    /// The command that was executed before.
    pub from_command: String,
    /// The command that followed.
    pub to_command: String,
    /// Working directory where this transition was observed.
    pub cwd: String,
    /// Number of times this transition has been observed.
    pub count: u64,
    /// Timestamp of the most recent observation. Used by retention pruning to
    /// rank cold transitions; the scoring engine does NOT read this field.
    pub last_seen: DateTime<Utc>,
}

/// Trait defining the storage interface for command history backends.
///
/// Both SQLite and MongoDB backends implement this trait so the daemon
/// can work with either backend interchangeably.
#[async_trait]
pub trait HistoryStore: Send + Sync {
    /// Save a captured command to the store.
    async fn save_command(&self, command: &Command) -> Result<(), StorageError>;

    /// Search for commands matching the given query.
    /// Returns candidates with full command metadata and raw backend scores.
    async fn search_commands(&self, query: &SearchQuery) -> Result<Vec<CommandCandidate>, StorageError>;

    /// Get all commands for a given session, ordered by timestamp.
    async fn get_session_history(&self, session_id: &str) -> Result<Vec<Command>, StorageError>;

    /// Record a transition from one command to another within a repo and cwd.
    async fn record_transition(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
    ) -> Result<(), StorageError>;

    /// Bulk-record `count` occurrences of a single (from -> to) transition in a single
    /// upsert. Used by data migration paths where the source already has aggregated counts.
    /// Default implementation falls back to N calls to `record_transition`.
    async fn record_transition_bulk(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
        count: u64,
    ) -> Result<(), StorageError> {
        for _ in 0..count {
            self.record_transition(repo, cwd, from_command, to_command).await?;
        }
        Ok(())
    }

    /// Delete every command row whose text matches exactly, and every transition row
    /// that references the command as either endpoint. Returns the deleted counts.
    async fn delete_command_by_text(
        &self,
        command: &str,
    ) -> Result<DeleteOutcome, StorageError>;

    /// Get all known transitions from a given command in a repo (across all cwds).
    /// Returns transitions from all cwds so the scorer can blend cwd-specific
    /// and repo-level probabilities.
    async fn get_transitions(
        &self,
        repo: &str,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError>;

    /// Get all known transitions from a given command across ALL repos and cwds.
    /// Used as the global prior for Bayesian shrinkage when a repo has sparse history.
    async fn get_global_transitions(
        &self,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError>;

    /// Count the total number of stored commands.
    async fn count_commands(&self) -> Result<u64, StorageError>;

    /// Get (command_text, timestamp_rfc3339) pairs for previously imported commands.
    /// Imported commands are identified by having an empty cwd field.
    async fn get_imported_commands(&self) -> Result<HashSet<(String, String)>, StorageError>;

    /// Get (command_text, timestamp_rfc3339) pairs for every stored command, used
    /// by SQLite-source migration to dedup against any prior import. Default impl
    /// falls back to `get_imported_commands()` for backends that don't override.
    async fn get_all_command_keys(&self) -> Result<HashSet<(String, String)>, StorageError> {
        self.get_imported_commands().await
    }

    /// Prune old commands based on retention policy.
    /// - `max_commands`: keep at most this many (0 = unlimited)
    /// - `max_age_days`: delete commands older than this (0 = unlimited)
    /// Returns the number of deleted records.
    async fn prune_commands(&self, max_commands: u64, max_age_days: u64) -> Result<u64, StorageError>;

    /// Cap the unique transitions pool. When the row count exceeds
    /// `max_transitions`, evict the weakest by
    /// `count * max(floor, exp(-Δt * ln2 / half_life_hours))`
    /// where `Δt` is `now - last_seen` in hours — same formula scoring uses,
    /// so a high-count ancient edge is treated like a high-relevance stale
    /// candidate (kept around at the floor). `max_transitions = 0` is a no-op.
    /// Returns the number of deleted transition rows.
    async fn prune_transitions(
        &self,
        max_transitions: u64,
        half_life_hours: f64,
        floor: f64,
    ) -> Result<u64, StorageError>;

    /// Search with debug info — returns candidates plus metadata about the
    /// query that was sent to the database. Used by the demo/debug UI.
    /// Default implementation delegates to `search_commands()` with minimal debug info.
    async fn search_commands_debug(
        &self,
        query: &SearchQuery,
    ) -> Result<(Vec<CommandCandidate>, SearchDebugInfo), StorageError> {
        let candidates = self.search_commands(query).await?;
        let info = SearchDebugInfo {
            backend: "unknown".to_string(),
            raw_query: String::new(),
            candidates_found: candidates.len(),
        };
        Ok((candidates, info))
    }
}
