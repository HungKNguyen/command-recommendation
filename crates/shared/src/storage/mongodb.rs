use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mongodb::bson::{self, doc, Bson, Document};
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, IndexModel};
use tracing::{info, warn};

use crate::embedder::Embedder;
use crate::storage::{DeleteOutcome, HistoryStore, StorageError, Transition};
use crate::types::{Command, CommandCandidate, SearchDebugInfo, SearchQuery};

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
            IndexModel::builder()
                .keys(doc! { "command": "text" })
                .build(),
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
    /// Search using `$vectorSearch` on the embedding field.
    ///
    /// Requires MongoDB 8.2+ and a vector search index named "embedding_index"
    /// on the `embedding` field of the commands collection.
    async fn vector_search(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        use futures_util::StreamExt;

        let emb = self.embedder.as_ref().ok_or_else(|| {
            StorageError::Database("vector search requires an embedder".to_string())
        })?;

        let query_embedding = emb.embed(&query.query).map_err(|e| {
            StorageError::Database(format!("failed to embed query: {e}"))
        })?;
        let query_embedding_bson: Vec<Bson> =
            query_embedding.into_iter().map(|v| Bson::Double(v as f64)).collect();

        // No repo/cwd filtering — the scoring engine handles ranking instead.
        let vector_search_doc = doc! {
            "index": "embedding_index",
            "path": "embedding",
            "queryVector": query_embedding_bson,
            "numCandidates": (limit as i64) * 10,
            "limit": limit as i64,
        };

        let pipeline = vec![
            doc! { "$vectorSearch": vector_search_doc },
            doc! { "$addFields": {
                "vector_score": { "$meta": "vectorSearchScore" }
            }},
            doc! { "$limit": limit as i64 },
        ];

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut results = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc_to_command(&doc)?;
            let vector_score = doc.get_f64("vector_score").unwrap_or(0.0);

            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("embedding_similarity".to_string(), vector_score);

            results.push(CommandCandidate {
                command,
                raw_scores,
            });
        }

        Ok(results)
    }

    /// Return recent unique commands when no search query is provided.
    /// Groups by command text, returns the most recent occurrence of each,
    /// ordered by most-recently-used first.
    async fn recent_commands(
        &self,
        limit: usize,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        use futures_util::StreamExt;

        let pipeline = vec![
            // Sort by timestamp DESC so $first picks the most recent doc per command
            doc! { "$sort": { "timestamp": -1 } },
            doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "frequency": { "$sum": 1_i64 },
            }},
            doc! { "$sort": { "timestamp": -1 } },
            doc! { "$limit": limit as i64 },
        ];

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut results = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc_to_command(&doc)?;
            let frequency = doc.get_i64("frequency").unwrap_or(1) as f64;

            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("frequency".to_string(), frequency);

            results.push(CommandCandidate {
                command,
                raw_scores,
            });
        }

        Ok(results)
    }

    async fn prefix_search(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        use futures_util::StreamExt;

        // Escape regex metacharacters so the prefix is treated as a literal string
        let escaped: String = query.query.chars().flat_map(|c| {
            if r"\.+*?()[]{}|^$".contains(c) {
                vec!['\\', c]
            } else {
                vec![c]
            }
        }).collect();
        let pattern = format!("^{}", escaped);
        let pipeline = vec![
            doc! { "$match": { "command": { "$regex": &pattern } } },
            doc! { "$sort": { "timestamp": -1 } },
            doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "frequency": { "$sum": 1_i64 },
            }},
            doc! { "$sort": { "timestamp": -1 } },
            doc! { "$limit": limit as i64 },
        ];

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut results = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc_to_command(&doc)?;
            let frequency = doc.get_i64("frequency").unwrap_or(1) as f64;
            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("frequency".to_string(), frequency);
            results.push(CommandCandidate { command, raw_scores });
        }

        Ok(results)
    }

    /// Hydrate `CommandCandidate`s for a given list of command texts.
    /// Used to merge Markov transition targets into the candidate pool.
    async fn hydrate_commands_by_text(
        &self,
        commands: &[String],
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        use futures_util::StreamExt;
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let pipeline = vec![
            doc! { "$match": { "command": { "$in": commands } } },
            doc! { "$sort": { "timestamp": -1 } },
            doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "frequency": { "$sum": 1_i64 },
            }},
        ];
        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;
        let mut results = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc_to_command(&doc)?;
            let frequency = doc.get_i64("frequency").unwrap_or(1) as f64;
            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("frequency".to_string(), frequency);
            raw_scores.insert("markov_candidate".to_string(), 1.0);
            results.push(CommandCandidate { command, raw_scores });
        }
        Ok(results)
    }

    /// Fallback text search using MongoDB $text index.
    async fn text_search(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        use futures_util::StreamExt;

        // No repo/cwd filtering — the scoring engine handles ranking by
        // repo_match and cwd_match signals instead.
        let filter = doc! {
            "$text": { "$search": &query.query }
        };

        let pipeline = vec![
            doc! { "$match": &filter },
            doc! { "$addFields": { "text_score": { "$meta": "textScore" } } },
            // Sort by timestamp DESC so $first picks the most recent doc per command
            doc! { "$sort": { "timestamp": -1 } },
            // Group by command text to get frequency count, keep most recent occurrence
            doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "text_score": { "$max": "$text_score" },
                "frequency": { "$sum": 1_i64 },
            }},
            doc! { "$sort": { "text_score": -1 } },
            doc! { "$limit": limit as i64 },
        ];

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut results = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            let doc = doc_result.map_err(map_db_err)?;
            let command = doc_to_command(&doc)?;
            let text_score = doc.get_f64("text_score").unwrap_or(0.0);
            let frequency = doc.get_i64("frequency").unwrap_or(1) as f64;

            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("text_score".to_string(), text_score);
            raw_scores.insert("frequency".to_string(), frequency);

            results.push(CommandCandidate {
                command,
                raw_scores,
            });
        }

        Ok(results)
    }
}

#[async_trait]
impl HistoryStore for MongoDbStore {
    async fn save_command(&self, command: &Command) -> Result<(), StorageError> {
        let doc = command_to_doc(command, &self.embedder);
        self.commands.insert_one(doc).await.map_err(map_db_err)?;
        Ok(())
    }

    async fn search_commands(
        &self,
        query: &SearchQuery,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        let search_limit = query.candidate_pool_size.unwrap_or(200);

        // Filter Markov candidates: in prefix mode, only those that start with the typed query.
        let markov_filtered: Vec<String> = if query.markov_candidates.is_empty() {
            Vec::new()
        } else if query.prefix_only {
            let q = query.query.as_str();
            query.markov_candidates.iter().filter(|c| c.starts_with(q)).cloned().collect()
        } else {
            query.markov_candidates.clone()
        };

        // The Markov hydration is independent of any other retrieval source — kick it off
        // concurrently with the primary search below so it doesn't add to serial latency.
        // When there are no Markov candidates this resolves instantly to an empty Vec.
        let hydrate_fut = async {
            if markov_filtered.is_empty() {
                Vec::new()
            } else {
                self.hydrate_commands_by_text(&markov_filtered).await.unwrap_or_default()
            }
        };

        let merge =
            |sources: Vec<Vec<CommandCandidate>>| -> Vec<CommandCandidate> {
                let mut merged: std::collections::HashMap<String, CommandCandidate> =
                    std::collections::HashMap::new();
                for source in sources {
                    for c in source {
                        merged
                            .entry(c.command.command.clone())
                            .and_modify(|existing| {
                                for (k, v) in &c.raw_scores {
                                    existing.raw_scores.entry(k.clone()).or_insert(*v);
                                }
                            })
                            .or_insert(c);
                    }
                }
                merged.into_values().collect()
            };

        // Prefix-only: fast regex prefix scan, skip text index and embeddings.
        if query.prefix_only {
            let (prefix_res, markov_hydrated) =
                tokio::join!(self.prefix_search(query, search_limit), hydrate_fut);
            return Ok(merge(vec![prefix_res?, markov_hydrated]));
        }

        // Empty query: return recent commands (no text search needed).
        if query.query.trim().is_empty() {
            let (recent_res, markov_hydrated) =
                tokio::join!(self.recent_commands(search_limit), hydrate_fut);
            return Ok(merge(vec![recent_res?, markov_hydrated]));
        }

        // Text path: run text search, vector search, and Markov hydration concurrently.
        // All three are independent network round-trips against MongoDB; without this
        // join they'd serialize and dominate end-to-end search latency.
        let text_fut = self.text_search(query, search_limit);
        let vec_fut = async {
            if self.embedder.is_some() {
                self.vector_search(query, search_limit).await
            } else {
                Ok(Vec::new())
            }
        };
        let (text_res, vec_res, markov_hydrated) = tokio::join!(text_fut, vec_fut, hydrate_fut);

        let text_results = text_res.unwrap_or_else(|e| {
            warn!("Text search failed: {e}");
            Vec::new()
        });
        let vec_results = vec_res.unwrap_or_else(|e| {
            warn!("Vector search unavailable: {e}");
            Vec::new()
        });

        Ok(merge(vec![text_results, vec_results, markov_hydrated]))
    }

    async fn search_commands_debug(
        &self,
        query: &SearchQuery,
    ) -> Result<(Vec<CommandCandidate>, SearchDebugInfo), StorageError> {
        let raw_query = if query.query.trim().is_empty() {
            format!(
                r#"db.commands.aggregate([
  {{ "$sort": {{ "timestamp": -1 }} }},
  {{ "$group": {{ "_id": "$command", "frequency": {{ "$sum": 1 }}, ... }} }},
  {{ "$sort": {{ "timestamp": -1 }} }},
  {{ "$limit": {} }}
])"#,
                query.candidate_pool_size.unwrap_or(200)
            )
        } else {
            format!(
                r#"db.commands.aggregate([
  {{ "$match": {{ "$text": {{ "$search": "{}" }} }} }},
  {{ "$addFields": {{ "text_score": {{ "$meta": "textScore" }} }} }},
  {{ "$sort": {{ "timestamp": -1 }} }},
  {{ "$group": {{ "_id": "$command", "frequency": {{ "$sum": 1 }}, "text_score": {{ "$max": "$text_score" }}, ... }} }},
  {{ "$sort": {{ "text_score": -1 }} }},
  {{ "$limit": {} }}
])"#,
                query.query.replace('"', r#"\""#),
                query.candidate_pool_size.unwrap_or(200)
            )
        };

        let candidates = self.search_commands(query).await?;
        let info = SearchDebugInfo {
            backend: "mongodb".to_string(),
            raw_query,
            candidates_found: candidates.len(),
        };
        Ok((candidates, info))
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
