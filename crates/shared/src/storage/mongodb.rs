use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mongodb::bson::{self, doc, Bson, Document};
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, IndexModel};
use tracing::info;

use crate::config::ScoringWeights;
use crate::embedder::Embedder;
use crate::scoring::pipeline::PipelineContext;
use crate::storage::{DeleteOutcome, HistoryStore, StorageError, Transition};
use crate::types::{Command, Recommendation, SearchQuery};

/// MongoDB-backed implementation of the HistoryStore trait.
/// Supports local MongoDB 8.2+ (with `$vectorSearch`) or earlier versions (text search only).
pub struct MongoDbStore {
    pub(crate) commands: Collection<Document>,
    pub(crate) transitions: Collection<Document>,
    embedder: Option<Arc<dyn Embedder>>,
}

pub(crate) fn map_db_err(e: impl std::fmt::Display) -> StorageError {
    StorageError::Database(e.to_string())
}

impl MongoDbStore {
    /// Connect to MongoDB and initialize the store.
    pub async fn connect(
        connection_string: &str,
        database_name: &str,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Result<Self, StorageError> {
        let client_options = ClientOptions::parse(connection_string)
            .await
            .map_err(|e| StorageError::Connection(format!("failed to parse MongoDB connection string: {e}")))?;

        let client = Client::with_options(client_options)
            .map_err(|e| StorageError::Connection(format!("failed to create MongoDB client: {e}")))?;

        let db = client.database(database_name);
        let commands = db.collection::<Document>("commands");
        let transitions = db.collection::<Document>("transitions");

        let store = Self {
            commands,
            transitions,
            embedder,
        };

        store.ensure_indexes().await?;

        info!("Connected to MongoDB database '{database_name}'");
        Ok(store)
    }

    /// Create a store from existing collections (useful for testing).
    #[cfg(test)]
    pub fn from_collections(
        commands: Collection<Document>,
        transitions: Collection<Document>,
    ) -> Self {
        Self {
            commands,
            transitions,
            embedder: None,
        }
    }

    async fn ensure_indexes(&self) -> Result<(), StorageError> {
        // Commands indexes
        let command_indexes = vec![
            IndexModel::builder()
                .keys(doc! { "repo": 1 })
                .build(),
            IndexModel::builder()
                .keys(doc! { "cwd": 1 })
                .build(),
            IndexModel::builder()
                .keys(doc! { "timestamp": -1 })
                .build(),
            IndexModel::builder()
                .keys(doc! { "session_id": 1 })
                .build(),
            // The `command_search` ($search) and `embedding_index` ($vectorSearch)
            // mongot indexes are created out-of-band — see docker/ or the README.
        ];

        self.commands
            .create_indexes(command_indexes)
            .await
            .map_err(map_db_err)?;

        // Transitions indexes
        let transition_indexes = vec![
            IndexModel::builder()
                .keys(doc! { "repo": 1, "cwd": 1, "from_command": 1, "to_command": 1 })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
            IndexModel::builder()
                .keys(doc! { "repo": 1, "from_command": 1 })
                .build(),
            // Supports the global (cross-repo) transition lookup used by the
            // 3-level Markov blend — both the Rust scorer's get_global_transitions
            // and the aggregation pipeline's global $lookup match on from_command alone.
            IndexModel::builder()
                .keys(doc! { "from_command": 1 })
                .build(),
            IndexModel::builder()
                .keys(doc! { "last_seen": 1 })
                .build(),
        ];

        self.transitions
            .create_indexes(transition_indexes)
            .await
            .map_err(map_db_err)?;

        // Backfill `last_seen` on any pre-existing rows that lack it.
        let now_bson = bson::DateTime::from_millis(chrono::Utc::now().timestamp_millis());
        let _ = self
            .transitions
            .update_many(
                doc! { "last_seen": { "$exists": false } },
                doc! { "$set": { "last_seen": now_bson } },
            )
            .await;

        Ok(())
    }
}

fn command_to_doc(command: &Command, embedder: &Option<Arc<dyn Embedder>>) -> Document {
    let mut doc = doc! {
        "command": &command.command,
        "cwd": &command.cwd,
        "repo": command.repo.as_deref(),
        "timestamp": bson::DateTime::from_millis(command.timestamp.timestamp_millis()),
        "exit_code": command.exit_code,
        "session_id": &command.session_id,
    };

    if let Some(ref emb) = embedder {
        match emb.embed(&command.command) {
            Ok(embedding) => {
                let embedding_bson: Vec<Bson> = embedding.into_iter().map(|v| Bson::Double(v as f64)).collect();
                doc.insert("embedding", embedding_bson);
            }
            Err(e) => {
                tracing::warn!("Failed to generate embedding for command: {e}");
            }
        }
    }

    doc
}

fn doc_to_command(doc: &Document) -> Result<Command, StorageError> {
    let command = doc.get_str("command").map_err(map_db_err)?.to_string();
    let cwd = doc.get_str("cwd").map_err(map_db_err)?.to_string();
    let repo = doc.get_str("repo").ok().map(|s| s.to_string());
    let bson_ts = doc.get_datetime("timestamp").map_err(map_db_err)?;
    let millis = bson_ts.timestamp_millis();
    let timestamp = DateTime::<Utc>::from_timestamp_millis(millis)
        .ok_or_else(|| StorageError::Database(format!("invalid timestamp millis: {millis}")))?;
    let exit_code = doc.get_i32("exit_code").map_err(map_db_err)?;
    let session_id = doc.get_str("session_id").map_err(map_db_err)?.to_string();

    Ok(Command {
        command,
        cwd,
        repo,
        timestamp,
        exit_code,
        session_id,
    })
}

impl MongoDbStore {
    /// Embed a query string for the in-pipeline `$vectorSearch` stage. Returns
    /// `None` when no embedder is configured (text-only scoring) or embedding
    /// fails — the pipeline then runs `$search`-only with no vector union.
    pub(crate) fn embed_query(&self, text: &str) -> Option<Vec<f32>> {
        self.embedder.as_ref()?.embed(text).ok()
    }
}

#[async_trait]
impl HistoryStore for MongoDbStore {
    async fn save_command(&self, command: &Command) -> Result<(), StorageError> {
        let doc = command_to_doc(command, &self.embedder);
        self.commands.insert_one(doc).await.map_err(map_db_err)?;
        Ok(())
    }

    /// MongoDB scores entirely in-database: build the aggregation pipeline
    /// (`scoring::pipeline`) and map its results to `Recommendation`s. Markov,
    /// recency, fuzzy, repo/cwd and (when an embedder is present) vector
    /// similarity are all computed in the pipeline — there is no Rust re-rank.
    async fn recommend(
        &self,
        query: &SearchQuery,
        weights: &ScoringWeights,
    ) -> Result<Vec<Recommendation>, StorageError> {
        let ctx = PipelineContext {
            query: query.query.clone(),
            current_repo: query.repo.clone(),
            current_cwd: query.cwd.clone().unwrap_or_default(),
            previous_command: query.previous_command.clone(),
            prefix_only: query.prefix_only,
            now: chrono::Utc::now(),
            weights: weights.clone(),
            limit: query.limit,
            candidate_pool_size: query
                .candidate_pool_size
                .unwrap_or(weights.candidate_pool_size),
        };

        let results = self.pipeline_search(&ctx).await?;
        Ok(results
            .into_iter()
            .map(|r| Recommendation {
                command: r.command,
                score: r.total_score,
                score_breakdown: r.breakdown,
                repo: r.repo,
                timestamp: Some(r.timestamp),
            })
            .collect())
    }

    async fn get_session_history(&self, session_id: &str) -> Result<Vec<Command>, StorageError> {
        use futures_util::StreamExt;
        use mongodb::options::FindOptions;

        let filter = doc! { "session_id": session_id };
        let options = FindOptions::builder()
            .sort(doc! { "timestamp": 1 })
            .build();

        let mut cursor = self.commands.find(filter).with_options(options).await.map_err(map_db_err)?;

        let mut commands = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            commands.push(doc_to_command(&doc)?);
        }

        Ok(commands)
    }

    async fn record_transition(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
    ) -> Result<(), StorageError> {
        let filter = doc! {
            "repo": repo,
            "cwd": cwd,
            "from_command": from_command,
            "to_command": to_command,
        };
        let now_bson = bson::DateTime::from_millis(chrono::Utc::now().timestamp_millis());
        let update = doc! {
            "$inc": { "count": 1_i64 },
            "$set": { "last_seen": now_bson },
            "$setOnInsert": {
                "repo": repo,
                "cwd": cwd,
                "from_command": from_command,
                "to_command": to_command,
            }
        };
        let options = mongodb::options::UpdateOptions::builder()
            .upsert(true)
            .build();

        self.transitions
            .update_one(filter, update)
            .with_options(options)
            .await
            .map_err(map_db_err)?;

        Ok(())
    }

    async fn record_transition_bulk(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
        count: u64,
    ) -> Result<(), StorageError> {
        if count == 0 {
            return Ok(());
        }
        let filter = doc! {
            "repo": repo,
            "cwd": cwd,
            "from_command": from_command,
            "to_command": to_command,
        };
        let now_bson = bson::DateTime::from_millis(chrono::Utc::now().timestamp_millis());
        let update = doc! {
            "$inc": { "count": count as i64 },
            "$set": { "last_seen": now_bson },
            "$setOnInsert": {
                "repo": repo,
                "cwd": cwd,
                "from_command": from_command,
                "to_command": to_command,
            }
        };
        let options = mongodb::options::UpdateOptions::builder()
            .upsert(true)
            .build();

        self.transitions
            .update_one(filter, update)
            .with_options(options)
            .await
            .map_err(map_db_err)?;

        Ok(())
    }

    async fn delete_command_by_text(
        &self,
        command: &str,
    ) -> Result<DeleteOutcome, StorageError> {
        let cmd_result = self
            .commands
            .delete_many(doc! { "command": command })
            .await
            .map_err(map_db_err)?;
        let trans_result = self
            .transitions
            .delete_many(doc! {
                "$or": [
                    { "from_command": command },
                    { "to_command": command },
                ]
            })
            .await
            .map_err(map_db_err)?;
        Ok(DeleteOutcome {
            commands_removed: cmd_result.deleted_count,
            transitions_removed: trans_result.deleted_count,
        })
    }

    async fn get_transitions(
        &self,
        repo: &str,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError> {
        use futures_util::StreamExt;
        use mongodb::options::FindOptions;

        let filter = doc! {
            "repo": repo,
            "from_command": from_command,
        };
        let options = FindOptions::builder()
            .sort(doc! { "count": -1 })
            .build();

        let mut cursor = self.transitions.find(filter).with_options(options).await.map_err(map_db_err)?;

        let mut transitions = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let last_seen = match doc.get_datetime("last_seen") {
                Ok(ts) => DateTime::<Utc>::from_timestamp_millis(ts.timestamp_millis())
                    .unwrap_or_else(chrono::Utc::now),
                Err(_) => chrono::Utc::now(),
            };
            transitions.push(Transition {
                from_command: doc.get_str("from_command").map_err(map_db_err)?.to_string(),
                to_command: doc.get_str("to_command").map_err(map_db_err)?.to_string(),
                cwd: doc.get_str("cwd").unwrap_or("").to_string(),
                count: doc.get_i64("count").map_err(map_db_err)? as u64,
                last_seen,
            });
        }

        Ok(transitions)
    }

    async fn get_global_transitions(
        &self,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError> {
        use futures_util::StreamExt;
        use mongodb::options::FindOptions;

        let filter = doc! { "from_command": from_command };
        let options = FindOptions::builder()
            .sort(doc! { "count": -1 })
            .build();

        let mut cursor = self.transitions.find(filter).with_options(options).await.map_err(map_db_err)?;

        let mut transitions = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let last_seen = match doc.get_datetime("last_seen") {
                Ok(ts) => DateTime::<Utc>::from_timestamp_millis(ts.timestamp_millis())
                    .unwrap_or_else(chrono::Utc::now),
                Err(_) => chrono::Utc::now(),
            };
            transitions.push(Transition {
                from_command: doc.get_str("from_command").map_err(map_db_err)?.to_string(),
                to_command: doc.get_str("to_command").map_err(map_db_err)?.to_string(),
                cwd: doc.get_str("cwd").unwrap_or("").to_string(),
                count: doc.get_i64("count").map_err(map_db_err)? as u64,
                last_seen,
            });
        }

        Ok(transitions)
    }

    async fn count_commands(&self) -> Result<u64, StorageError> {
        let count = self
            .commands
            .count_documents(doc! {})
            .await
            .map_err(map_db_err)?;
        Ok(count)
    }

    async fn get_imported_commands(&self) -> Result<HashSet<(String, String)>, StorageError> {
        use futures_util::StreamExt;

        let filter = doc! { "cwd": "" };
        let mut cursor = self.commands.find(filter).await.map_err(map_db_err)?;

        let mut set = HashSet::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc.get_str("command").map_err(map_db_err)?.to_string();
            let bson_ts = doc.get_datetime("timestamp").map_err(map_db_err)?;
            let millis = bson_ts.timestamp_millis();
            let timestamp = DateTime::<Utc>::from_timestamp_millis(millis)
                .ok_or_else(|| StorageError::Database(format!("invalid timestamp millis: {millis}")))?;
            set.insert((command, timestamp.to_rfc3339()));
        }

        Ok(set)
    }

    async fn get_all_command_keys(&self) -> Result<HashSet<(String, String)>, StorageError> {
        use futures_util::StreamExt;
        let mut cursor = self.commands.find(doc! {}).await.map_err(map_db_err)?;
        let mut set = HashSet::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc.get_str("command").map_err(map_db_err)?.to_string();
            let bson_ts = doc.get_datetime("timestamp").map_err(map_db_err)?;
            let millis = bson_ts.timestamp_millis();
            let timestamp = DateTime::<Utc>::from_timestamp_millis(millis)
                .ok_or_else(|| StorageError::Database(format!("invalid timestamp millis: {millis}")))?;
            set.insert((command, timestamp.to_rfc3339()));
        }
        Ok(set)
    }

    async fn prune_commands(&self, max_commands: u64, max_age_days: u64) -> Result<u64, StorageError> {
        let mut total_deleted = 0u64;

        // Phase 1: age-based pruning
        if max_age_days > 0 {
            let cutoff = chrono::Utc::now() - chrono::Duration::days(max_age_days as i64);
            let cutoff_bson = bson::DateTime::from_millis(cutoff.timestamp_millis());
            let result = self
                .commands
                .delete_many(doc! { "timestamp": { "$lt": cutoff_bson } })
                .await
                .map_err(map_db_err)?;
            total_deleted += result.deleted_count;
        }

        // Phase 2: count-based pruning (keep most recent, delete by _id for precision)
        if max_commands > 0 {
            let count = self
                .commands
                .count_documents(doc! {})
                .await
                .map_err(map_db_err)?;

            if count > max_commands {
                use futures_util::StreamExt;
                use mongodb::options::FindOptions;

                let to_delete = count - max_commands;
                let options = FindOptions::builder()
                    .sort(doc! { "timestamp": 1 }) // oldest first
                    .limit(to_delete as i64)
                    .projection(doc! { "_id": 1 })
                    .build();

                let mut cursor = self
                    .commands
                    .find(doc! {})
                    .with_options(options)
                    .await
                    .map_err(map_db_err)?;

                let mut ids: Vec<bson::Bson> = Vec::new();
                while let Some(doc_result) = cursor.next().await {
                    let doc = doc_result.map_err(map_db_err)?;
                    if let Some(id) = doc.get("_id") {
                        ids.push(id.clone());
                    }
                }

                if !ids.is_empty() {
                    let result = self
                        .commands
                        .delete_many(doc! { "_id": { "$in": ids } })
                        .await
                        .map_err(map_db_err)?;
                    total_deleted += result.deleted_count;
                }
            }
        }

        // Phase 3: clean up orphaned transitions
        if total_deleted > 0 {
            if let Ok(command_values) = self.commands.distinct("command", doc! {}).await {
                let command_strings: Vec<Bson> = command_values;
                let _ = self
                    .transitions
                    .delete_many(doc! {
                        "$or": [
                            { "from_command": { "$nin": &command_strings } },
                            { "to_command": { "$nin": &command_strings } },
                        ]
                    })
                    .await;
            }
        }

        Ok(total_deleted)
    }

    async fn prune_transitions(
        &self,
        max_transitions: u64,
        half_life_hours: f64,
        floor: f64,
    ) -> Result<u64, StorageError> {
        if max_transitions == 0 {
            return Ok(0);
        }
        use futures_util::StreamExt;
        let total = self
            .transitions
            .count_documents(doc! {})
            .await
            .map_err(map_db_err)?;
        if total <= max_transitions {
            return Ok(0);
        }
        let to_drop = (total - max_transitions) as usize;

        let mut cursor = self
            .transitions
            .find(doc! {})
            .await
            .map_err(map_db_err)?;
        let now = chrono::Utc::now();
        let half_life = half_life_hours.max(0.01);
        let floor = floor.clamp(0.0, 1.0);
        let ln2 = std::f64::consts::LN_2;
        let mut weighted: Vec<(Bson, f64)> = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let id = match doc.get("_id") {
                Some(b) => b.clone(),
                None => continue,
            };
            let count = doc.get_i64("count").unwrap_or(0) as f64;
            let last_seen = match doc.get_datetime("last_seen") {
                Ok(ts) => DateTime::<Utc>::from_timestamp_millis(ts.timestamp_millis())
                    .unwrap_or(now),
                Err(_) => now,
            };
            let dt_hours = ((now - last_seen).num_seconds() as f64 / 3600.0).max(0.0);
            let factor = ((-(dt_hours) * ln2 / half_life).exp()).max(floor);
            let w = count * factor;
            weighted.push((id, w));
        }
        weighted.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        weighted.truncate(to_drop);

        let mut deleted = 0u64;
        for batch in weighted.chunks(500) {
            let ids: Vec<Bson> = batch.iter().map(|(id, _)| id.clone()).collect();
            let res = self
                .transitions
                .delete_many(doc! { "_id": { "$in": ids } })
                .await
                .map_err(map_db_err)?;
            deleted += res.deleted_count;
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn make_command(cmd: &str, cwd: &str, repo: Option<&str>, session: &str) -> Command {
        Command {
            command: cmd.to_string(),
            cwd: cwd.to_string(),
            repo: repo.map(|s| s.to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: session.to_string(),
        }
    }

    #[test]
    fn test_command_to_doc() {
        let cmd = make_command("cargo build", "/project", Some("/project"), "s1");
        let doc = command_to_doc(&cmd, &None);

        assert_eq!(doc.get_str("command").unwrap(), "cargo build");
        assert_eq!(doc.get_str("cwd").unwrap(), "/project");
        assert_eq!(doc.get_str("repo").unwrap(), "/project");
        assert_eq!(doc.get_i32("exit_code").unwrap(), 0);
        assert_eq!(doc.get_str("session_id").unwrap(), "s1");
        assert!(doc.get_datetime("timestamp").is_ok());
    }

    #[test]
    fn test_command_to_doc_no_embedding_without_embedder() {
        let cmd = make_command("cargo build", "/project", Some("/project"), "s1");
        let doc = command_to_doc(&cmd, &None);

        // Without an embedder, no embedding field should be present
        assert!(doc.get_array("embedding").is_err());
    }

    #[test]
    fn test_command_to_doc_no_repo() {
        let cmd = make_command("ls", "/home", None, "s1");
        let doc = command_to_doc(&cmd, &None);

        assert_eq!(doc.get_str("command").unwrap(), "ls");
        assert!(doc.get_str("repo").is_err()); // null, not a string
    }

    #[test]
    fn test_doc_to_command_roundtrip() {
        let cmd = make_command("cargo test", "/project", Some("/project"), "s1");
        let doc = command_to_doc(&cmd, &None);
        let restored = doc_to_command(&doc).unwrap();

        assert_eq!(restored.command, cmd.command);
        assert_eq!(restored.cwd, cmd.cwd);
        assert_eq!(restored.repo, cmd.repo);
        assert_eq!(restored.exit_code, cmd.exit_code);
        assert_eq!(restored.session_id, cmd.session_id);
        // Timestamps may lose sub-millisecond precision in BSON
        let diff = (restored.timestamp - cmd.timestamp).num_milliseconds().abs();
        assert!(diff <= 1, "Timestamp drift too large: {diff}ms");
    }

    #[test]
    fn test_doc_to_command_no_repo_roundtrip() {
        let cmd = make_command("pwd", "/home", None, "s2");
        let doc = command_to_doc(&cmd, &None);
        let restored = doc_to_command(&doc).unwrap();

        assert_eq!(restored.command, "pwd");
        assert_eq!(restored.repo, None);
    }

    #[test]
    fn test_doc_to_command_missing_field() {
        let doc = doc! { "command": "ls" };
        let result = doc_to_command(&doc);
        assert!(result.is_err());
    }
}
