use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mongodb::bson::{self, doc, Bson, Document};
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, IndexModel};
use tracing::{info, warn};

use crate::embedder::Embedder;
use crate::storage::{HistoryStore, StorageError, Transition};
use crate::types::{Command, CommandCandidate, SearchDebugInfo, SearchQuery};

/// MongoDB-backed implementation of the HistoryStore trait.
/// Supports local MongoDB 8.2+ (with `$vectorSearch`) or earlier versions (text search only).
pub struct MongoDbStore {
    commands: Collection<Document>,
    transitions: Collection<Document>,
    embedder: Option<Arc<dyn Embedder>>,
}

fn map_db_err(e: impl std::fmt::Display) -> StorageError {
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
                .keys(doc! { "repo": 1, "from_command": 1, "to_command": 1 })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
            IndexModel::builder()
                .keys(doc! { "repo": 1, "from_command": 1 })
                .build(),
        ];

        self.transitions
            .create_indexes(transition_indexes)
            .await
            .map_err(map_db_err)?;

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

// ---------------------------------------------------------------------------
// MongoDB Aggregation Pipeline Scoring (behind `mongo-pipeline` feature)
// ---------------------------------------------------------------------------

#[cfg(feature = "mongo-pipeline")]
pub mod pipeline {
    use super::*;
    use crate::config::ScoringWeights;
    use std::collections::HashMap;

    /// Context needed to build and execute the scoring pipeline.
    #[derive(Debug, Clone)]
    pub struct PipelineContext {
        pub query: String,
        pub current_repo: Option<String>,
        pub current_cwd: String,
        pub previous_command: Option<String>,
        pub now: DateTime<Utc>,
        pub weights: ScoringWeights,
        pub limit: usize,
        pub candidate_pool_size: usize,
    }

    /// A single scored result from the pipeline.
    #[derive(Debug, Clone, serde::Serialize)]
    pub struct PipelineScoredResult {
        pub command: String,
        pub repo: Option<String>,
        pub cwd: String,
        pub timestamp: String,
        pub breakdown: HashMap<String, f64>,
        pub total_score: f64,
    }

    /// Build the common scoring stages that are appended after retrieval + grouping.
    /// Assumes the documents at this point have fields:
    ///   command, cwd, repo, timestamp, exit_code, session_id, frequency
    fn build_scoring_stages(ctx: &PipelineContext, total_transition_count: i64) -> Vec<Document> {
        let w = &ctx.weights;
        let now_ms = ctx.now.timestamp_millis();
        let half_life = w.recency_half_life_hours.max(0.01);
        let ln2 = std::f64::consts::LN_2;
        let decay_rate = ln2 / half_life;

        let repo_val: Bson = ctx.current_repo.as_deref()
            .map(|r| Bson::String(r.to_string()))
            .unwrap_or(Bson::Null);

        let query_lower = ctx.query.to_lowercase();

        let mut stages = Vec::new();

        // -- Normalize frequency using $setWindowFields --
        stages.push(doc! {
            "$setWindowFields": {
                "output": {
                    "max_frequency": { "$max": "$frequency" }
                }
            }
        });

        // -- Compute all signals --
        let mut add_fields = doc! {
            // repo_match
            "repo_match": {
                "$cond": {
                    "if": { "$eq": ["$repo", &repo_val] },
                    "then": 1.0,
                    "else": 0.0
                }
            },
            // cwd_match
            "cwd_match": {
                "$cond": {
                    "if": { "$eq": ["$cwd", &ctx.current_cwd] },
                    "then": 1.0,
                    "else": 0.0
                }
            },
            // recency: exp(-hours_ago * decay_rate)
            "recency": {
                "$exp": {
                    "$multiply": [
                        -1.0,
                        decay_rate,
                        { "$divide": [
                            { "$subtract": [now_ms, { "$toLong": "$timestamp" }] },
                            3_600_000.0  // ms per hour
                        ] }
                    ]
                }
            },
            // frequency (normalized)
            "frequency_norm": {
                "$divide": [
                    "$frequency",
                    { "$max": ["$max_frequency", 1] }
                ]
            },
        };

        // fuzzy_match: full word-prefix-overlap algorithm
        if !query_lower.is_empty() {
            add_fields.insert("fuzzy_match", doc! {
                "$let": {
                    "vars": {
                        "ql": query_lower.clone(),
                        "cl": { "$toLower": "$command" }
                    },
                    "in": {
                        "$cond": {
                            "if": { "$gte": [{ "$indexOfCP": ["$$cl", "$$ql"] }, 0] },
                            "then": {
                                "$min": [1.0, { "$add": [0.5, { "$multiply": [0.5,
                                    { "$divide": [
                                        { "$strLenCP": "$$ql" },
                                        { "$max": [{ "$strLenCP": "$$cl" }, 1] }
                                    ] }
                                ] }] }]
                            },
                            "else": {
                                "$let": {
                                    "vars": {
                                        "qw": { "$split": ["$$ql", " "] },
                                        "cw": { "$split": ["$$cl", " "] }
                                    },
                                    "in": {
                                        "$divide": [
                                            { "$size": {
                                                "$filter": {
                                                    "input": "$$qw",
                                                    "as": "q",
                                                    "cond": {
                                                        "$gt": [
                                                            { "$size": {
                                                                "$filter": {
                                                                    "input": "$$cw",
                                                                    "as": "c",
                                                                    "cond": { "$or": [
                                                                        { "$eq": [{ "$indexOfCP": ["$$c", "$$q"] }, 0] },
                                                                        { "$eq": [{ "$indexOfCP": ["$$q", "$$c"] }, 0] }
                                                                    ] }
                                                                }
                                                            } },
                                                            0
                                                        ]
                                                    }
                                                }
                                            } },
                                            { "$max": [{ "$size": "$$qw" }, 1] }
                                        ]
                                    }
                                }
                            }
                        }
                    }
                }
            });
        } else {
            add_fields.insert("fuzzy_match", Bson::Double(0.0));
        }

        stages.push(doc! { "$addFields": add_fields });

        // -- Markov: $lookup to transitions --
        if let Some(ref prev_cmd) = ctx.previous_command {
            let repo_str = ctx.current_repo.as_deref().unwrap_or("");
            stages.push(doc! {
                "$lookup": {
                    "from": "transitions",
                    "let": { "cmd": "$command" },
                    "pipeline": [
                        { "$match": { "$expr": { "$and": [
                            { "$eq": ["$repo", repo_str] },
                            { "$eq": ["$from_command", prev_cmd.as_str()] },
                            { "$eq": ["$to_command", "$$cmd"] }
                        ] } } }
                    ],
                    "as": "transition_match"
                }
            });

            let total = if total_transition_count > 0 {
                total_transition_count as f64
            } else {
                1.0
            };

            stages.push(doc! {
                "$addFields": {
                    "markov": {
                        "$cond": {
                            "if": { "$gt": [{ "$size": "$transition_match" }, 0] },
                            "then": { "$divide": [
                                { "$arrayElemAt": ["$transition_match.count", 0] },
                                total
                            ] },
                            "else": 0.0
                        }
                    }
                }
            });
        } else {
            stages.push(doc! {
                "$addFields": { "markov": 0.0 }
            });
        }

        // -- Weighted total score --
        stages.push(doc! {
            "$addFields": {
                "total_score": {
                    "$add": [
                        { "$multiply": ["$repo_match", w.repo_weight] },
                        { "$multiply": ["$cwd_match", w.cwd_weight] },
                        { "$multiply": ["$recency", w.recency_weight] },
                        { "$multiply": ["$frequency_norm", w.frequency_weight] },
                        { "$multiply": ["$fuzzy_match", w.fuzzy_match_weight] },
                        { "$multiply": ["$markov", w.markov_weight] },
                        { "$multiply": [
                            { "$ifNull": ["$embedding_similarity", 0.0] },
                            w.embedding_weight
                        ] },
                    ]
                },
                // Weighted breakdown for display
                "breakdown": {
                    "repo_match": { "$multiply": ["$repo_match", w.repo_weight] },
                    "cwd_match": { "$multiply": ["$cwd_match", w.cwd_weight] },
                    "recency": { "$multiply": ["$recency", w.recency_weight] },
                    "frequency": { "$multiply": ["$frequency_norm", w.frequency_weight] },
                    "fuzzy_match": { "$multiply": ["$fuzzy_match", w.fuzzy_match_weight] },
                    "markov": { "$multiply": ["$markov", w.markov_weight] },
                    "embedding_similarity": { "$multiply": [
                        { "$ifNull": ["$embedding_similarity", 0.0] },
                        w.embedding_weight
                    ] },
                }
            }
        });

        // -- Sort and limit --
        stages.push(doc! { "$sort": { "total_score": -1 } });
        stages.push(doc! { "$limit": ctx.limit as i64 });

        // -- Project final shape --
        stages.push(doc! {
            "$project": {
                "_id": 0,
                "command": 1,
                "repo": 1,
                "cwd": 1,
                "timestamp": 1,
                "total_score": 1,
                "breakdown": 1,
            }
        });

        stages
    }

    impl MongoDbStore {
        /// Pre-fetch the total transition count for a (repo, from_command) pair.
        async fn total_transition_count(
            &self,
            repo: &str,
            from_command: &str,
        ) -> Result<i64, StorageError> {
            use futures_util::StreamExt;

            let pipeline = vec![
                doc! { "$match": { "repo": repo, "from_command": from_command } },
                doc! { "$group": { "_id": Bson::Null, "total": { "$sum": "$count" } } },
            ];

            let mut cursor = self.transitions.aggregate(pipeline).await.map_err(map_db_err)?;
            if let Some(doc_result) = cursor.next().await {
                let d = doc_result.map_err(map_db_err)?;
                Ok(d.get_i64("total").unwrap_or(0))
            } else {
                Ok(0)
            }
        }

        /// Build the text search pipeline (retrieval + scoring).
        fn build_text_pipeline(ctx: &PipelineContext, total_transitions: i64) -> Vec<Document> {
            let mut stages = vec![
                doc! { "$match": { "$text": { "$search": &ctx.query } } },
                doc! { "$addFields": { "text_score": { "$meta": "textScore" } } },
                doc! { "$sort": { "timestamp": -1 } },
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
                } },
                doc! { "$sort": { "text_score": -1 } },
                doc! { "$limit": ctx.candidate_pool_size as i64 },
            ];

            stages.extend(build_scoring_stages(ctx, total_transitions));
            stages
        }

        /// Build the empty-query pipeline (recent commands + scoring).
        fn build_recent_pipeline(ctx: &PipelineContext, total_transitions: i64) -> Vec<Document> {
            let mut stages = vec![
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
                } },
                doc! { "$sort": { "timestamp": -1 } },
                doc! { "$limit": ctx.candidate_pool_size as i64 },
            ];

            stages.extend(build_scoring_stages(ctx, total_transitions));
            stages
        }

        /// Execute the full scoring pipeline and return scored results.
        pub async fn pipeline_search(
            &self,
            ctx: &PipelineContext,
        ) -> Result<Vec<PipelineScoredResult>, StorageError> {
            use futures_util::StreamExt;

            let total_transitions = if let Some(ref prev_cmd) = ctx.previous_command {
                let repo = ctx.current_repo.as_deref().unwrap_or("");
                self.total_transition_count(repo, prev_cmd).await?
            } else {
                0
            };

            let pipeline = if ctx.query.trim().is_empty() {
                Self::build_recent_pipeline(ctx, total_transitions)
            } else {
                Self::build_text_pipeline(ctx, total_transitions)
            };

            let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

            let mut results = Vec::new();
            while let Some(doc_result) = cursor.next().await {
                let d = doc_result.map_err(map_db_err)?;

                let command = d.get_str("command").unwrap_or("").to_string();
                let repo = d.get_str("repo").ok().map(|s| s.to_string());
                let cwd = d.get_str("cwd").unwrap_or("").to_string();
                let timestamp = if let Ok(dt) = d.get_datetime("timestamp") {
                    let millis = dt.timestamp_millis();
                    DateTime::<Utc>::from_timestamp_millis(millis)
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let total_score = d.get_f64("total_score").unwrap_or(0.0);

                let mut breakdown = HashMap::new();
                if let Ok(bd) = d.get_document("breakdown") {
                    for key in &[
                        "repo_match", "cwd_match", "recency", "frequency",
                        "fuzzy_match", "markov", "embedding_similarity",
                    ] {
                        breakdown.insert(key.to_string(), bd.get_f64(key).unwrap_or(0.0));
                    }
                }

                results.push(PipelineScoredResult {
                    command,
                    repo,
                    cwd,
                    timestamp,
                    breakdown,
                    total_score,
                });
            }

            Ok(results)
        }

        /// Return the raw pipeline stages as BSON documents (for debug UI display).
        pub async fn pipeline_search_raw(
            &self,
            ctx: &PipelineContext,
        ) -> Result<(Vec<PipelineScoredResult>, Vec<Document>), StorageError> {
            let total_transitions = if let Some(ref prev_cmd) = ctx.previous_command {
                let repo = ctx.current_repo.as_deref().unwrap_or("");
                self.total_transition_count(repo, prev_cmd).await?
            } else {
                0
            };

            let pipeline = if ctx.query.trim().is_empty() {
                Self::build_recent_pipeline(ctx, total_transitions)
            } else {
                Self::build_text_pipeline(ctx, total_transitions)
            };

            let pipeline_clone = pipeline.clone();

            use futures_util::StreamExt;
            let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

            let mut results = Vec::new();
            while let Some(doc_result) = cursor.next().await {
                let d = doc_result.map_err(map_db_err)?;

                let command = d.get_str("command").unwrap_or("").to_string();
                let repo = d.get_str("repo").ok().map(|s| s.to_string());
                let cwd = d.get_str("cwd").unwrap_or("").to_string();
                let timestamp = if let Ok(dt) = d.get_datetime("timestamp") {
                    let millis = dt.timestamp_millis();
                    DateTime::<Utc>::from_timestamp_millis(millis)
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let total_score = d.get_f64("total_score").unwrap_or(0.0);

                let mut breakdown = HashMap::new();
                if let Ok(bd) = d.get_document("breakdown") {
                    for key in &[
                        "repo_match", "cwd_match", "recency", "frequency",
                        "fuzzy_match", "markov", "embedding_similarity",
                    ] {
                        breakdown.insert(key.to_string(), bd.get_f64(key).unwrap_or(0.0));
                    }
                }

                results.push(PipelineScoredResult {
                    command,
                    repo,
                    cwd,
                    timestamp,
                    breakdown,
                    total_score,
                });
            }

            Ok((results, pipeline_clone))
        }
    }
}

#[cfg(feature = "mongo-pipeline")]
pub use pipeline::{PipelineContext, PipelineScoredResult};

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
        let search_limit = query.candidate_pool_size;

        // Empty query: return recent commands (no text search needed)
        if query.query.trim().is_empty() {
            return self.recent_commands(search_limit).await;
        }

        let text_results = match self.text_search(query, search_limit).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Text search failed: {e}");
                Vec::new()
            }
        };

        if self.embedder.is_none() {
            return Ok(text_results);
        }

        let vec_results = match self.vector_search(query, search_limit).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Vector search unavailable: {e}");
                return Ok(text_results);
            }
        };

        // Merge: union by command text, combine raw_scores from both sources
        let mut merged: std::collections::HashMap<String, CommandCandidate> =
            std::collections::HashMap::new();

        for c in text_results {
            merged.entry(c.command.command.clone()).or_insert(c);
        }
        for c in vec_results {
            merged
                .entry(c.command.command.clone())
                .and_modify(|existing| {
                    for (k, v) in &c.raw_scores {
                        existing.raw_scores.insert(k.clone(), *v);
                    }
                })
                .or_insert(c);
        }

        Ok(merged.into_values().collect())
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
                query.candidate_pool_size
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
                query.candidate_pool_size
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
        from_command: &str,
        to_command: &str,
    ) -> Result<(), StorageError> {
        let filter = doc! {
            "repo": repo,
            "from_command": from_command,
            "to_command": to_command,
        };
        let update = doc! {
            "$inc": { "count": 1_i64 },
            "$setOnInsert": {
                "repo": repo,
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
            transitions.push(Transition {
                from_command: doc.get_str("from_command").map_err(map_db_err)?.to_string(),
                to_command: doc.get_str("to_command").map_err(map_db_err)?.to_string(),
                count: doc.get_i64("count").map_err(map_db_err)? as u64,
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
