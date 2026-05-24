//! MongoDB Aggregation Pipeline Scoring — all 7 signals computed inside MongoDB.
//!
//! Gated behind `#[cfg(feature = "mongo-pipeline")]`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use mongodb::bson::{doc, Bson, Document};

use crate::config::ScoringWeights;
use crate::storage::mongodb::{map_db_err, MongoDbStore};
use crate::storage::StorageError;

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
fn build_scoring_stages(ctx: &PipelineContext, _total_transition_count: i64) -> Vec<Document> {
    let w = &ctx.weights;
    let now_ms = ctx.now.timestamp_millis();
    // Use a large effective half-life when decay is disabled (half_life = 0) so
    // the exponential is ~1.0; the $max with floor still clamps cleanly.
    let half_life = if w.recency_half_life_hours <= 0.0 { 1e18 } else { w.recency_half_life_hours };
    let ln2 = std::f64::consts::LN_2;
    let decay_rate = ln2 / half_life;
    let recency_floor = w.recency_floor.clamp(0.0, 1.0);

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
        // recency_factor: max(floor, exp(-hours_ago * decay_rate)) — applied as
        // a global multiplier on relevance, not as an additive signal.
        "recency_factor": {
            "$max": [
                recency_floor,
                {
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
                }
            ]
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

    // -- Markov: $lookup to transitions with Bayesian cwd blending --
    // Formula: α * (c/C) + (1-α) * (r/R) where α = C/R
    // R = repo_total, C = cwd_total, r = repo_count for candidate, c = cwd_count for candidate
    if let Some(ref prev_cmd) = ctx.previous_command {
        let repo_str = ctx.current_repo.as_deref().unwrap_or("");
        let current_cwd = &ctx.current_cwd;

        // Lookup ALL transitions for (repo, from_command) — not filtered by to_command or cwd
        stages.push(doc! {
            "$lookup": {
                "from": "transitions",
                "let": { "cmd": "$command" },
                "pipeline": [
                    { "$match": { "$expr": { "$and": [
                        { "$eq": ["$repo", repo_str] },
                        { "$eq": ["$from_command", prev_cmd.as_str()] }
                    ] } } }
                ],
                "as": "all_transitions"
            }
        });

        // Compute blended markov score using Bayesian shrinkage
        stages.push(doc! {
            "$addFields": {
                "markov": {
                    "$let": {
                        "vars": {
                            // R = sum of all transition counts (all cwds, all to_commands)
                            "repo_total": { "$sum": "$all_transitions.count" },
                            // C = sum of transition counts from current cwd only
                            "cwd_total": { "$sum": { "$map": {
                                "input": { "$filter": {
                                    "input": "$all_transitions", "as": "t",
                                    "cond": { "$eq": ["$$t.cwd", current_cwd] }
                                } },
                                "as": "t", "in": "$$t.count"
                            } } },
                            // r = count to this candidate across all cwds
                            "repo_count": { "$sum": { "$map": {
                                "input": { "$filter": {
                                    "input": "$all_transitions", "as": "t",
                                    "cond": { "$eq": ["$$t.to_command", "$command"] }
                                } },
                                "as": "t", "in": "$$t.count"
                            } } },
                            // c = count to this candidate from current cwd
                            "cwd_count": { "$sum": { "$map": {
                                "input": { "$filter": {
                                    "input": "$all_transitions", "as": "t",
                                    "cond": { "$and": [
                                        { "$eq": ["$$t.to_command", "$command"] },
                                        { "$eq": ["$$t.cwd", current_cwd] }
                                    ] }
                                } },
                                "as": "t", "in": "$$t.count"
                            } } }
                        },
                        "in": {
                            "$cond": {
                                "if": { "$eq": ["$$repo_total", 0] },
                                "then": 0.0,
                                "else": {
                                    "$add": [
                                        // alpha * cwd_prob
                                        { "$multiply": [
                                            { "$divide": ["$$cwd_total", "$$repo_total"] },
                                            { "$cond": {
                                                "if": { "$eq": ["$$cwd_total", 0] },
                                                "then": 0.0,
                                                "else": { "$divide": ["$$cwd_count", "$$cwd_total"] }
                                            } }
                                        ] },
                                        // (1 - alpha) * repo_prob
                                        { "$multiply": [
                                            { "$subtract": [1.0, { "$divide": ["$$cwd_total", "$$repo_total"] }] },
                                            { "$divide": ["$$repo_count", "$$repo_total"] }
                                        ] }
                                    ]
                                }
                            }
                        }
                    }
                }
            }
        });
    } else {
        stages.push(doc! {
            "$addFields": { "markov": 0.0 }
        });
    }

    // -- Relevance + recency multiplier --
    stages.push(doc! {
        "$addFields": {
            "relevance": {
                "$add": [
                    { "$multiply": ["$repo_match", w.repo_weight] },
                    { "$multiply": ["$cwd_match", w.cwd_weight] },
                    { "$multiply": ["$frequency_norm", w.frequency_weight] },
                    { "$multiply": ["$fuzzy_match", w.fuzzy_match_weight] },
                    { "$multiply": ["$markov", w.markov_weight] },
                    { "$multiply": [
                        { "$ifNull": ["$embedding_similarity", 0.0] },
                        w.embedding_weight
                    ] },
                ]
            },
        }
    });
    stages.push(doc! {
        "$addFields": {
            "total_score": { "$multiply": ["$relevance", "$recency_factor"] },
            "breakdown": {
                "repo_match": { "$multiply": ["$repo_match", w.repo_weight] },
                "cwd_match": { "$multiply": ["$cwd_match", w.cwd_weight] },
                "frequency": { "$multiply": ["$frequency_norm", w.frequency_weight] },
                "fuzzy_match": { "$multiply": ["$fuzzy_match", w.fuzzy_match_weight] },
                "markov": { "$multiply": ["$markov", w.markov_weight] },
                "embedding_similarity": { "$multiply": [
                    { "$ifNull": ["$embedding_similarity", 0.0] },
                    w.embedding_weight
                ] },
                "relevance": "$relevance",
                "recency_factor": "$recency_factor",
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

fn parse_results(cursor_results: Vec<Document>) -> Vec<PipelineScoredResult> {
    cursor_results
        .into_iter()
        .map(|d| {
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
                    "repo_match", "cwd_match", "frequency", "fuzzy_match",
                    "markov", "embedding_similarity", "relevance", "recency_factor",
                ] {
                    breakdown.insert(key.to_string(), bd.get_f64(key).unwrap_or(0.0));
                }
            }

            PipelineScoredResult {
                command,
                repo,
                cwd,
                timestamp,
                breakdown,
                total_score,
            }
        })
        .collect()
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

        let mut docs = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            docs.push(doc_result.map_err(map_db_err)?);
        }

        Ok(parse_results(docs))
    }

    /// Return the raw pipeline stages as BSON documents (for debug UI display).
    pub async fn pipeline_search_raw(
        &self,
        ctx: &PipelineContext,
    ) -> Result<(Vec<PipelineScoredResult>, Vec<Document>), StorageError> {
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

        let pipeline_clone = pipeline.clone();

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut docs = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            docs.push(doc_result.map_err(map_db_err)?);
        }

        Ok((parse_results(docs), pipeline_clone))
    }
}

/// Integration tests for the aggregation pipeline. Gated by the `TEST_MONGODB`
/// env var (e.g., `TEST_MONGODB=mongodb://localhost:27017 cargo test ...`) —
/// without it, these tests no-op so CI without MongoDB stays green.
///
/// These exist primarily to catch pipeline-construction bugs that the type
/// checker can't see (e.g., a `$$cmd` reference to a variable that's out of
/// scope, which previously broke every pipeline query at runtime).
#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::storage::HistoryStore;
    use crate::types::Command;
    use chrono::Utc;
    use mongodb::bson::doc;

    async fn connect_and_clean() -> Option<MongoDbStore> {
        let uri = std::env::var("TEST_MONGODB").ok()?;
        let db_name = format!("command_rec_test_{}", uuid::Uuid::new_v4().simple());
        let store = MongoDbStore::connect(&uri, &db_name, None)
            .await
            .expect("connect to TEST_MONGODB");
        Some(store)
    }

    async fn drop_db(store: &MongoDbStore) {
        let _ = store
            .commands
            .client()
            .database(store.commands.namespace().db.as_str())
            .drop()
            .await;
    }

    fn make_cmd(text: &str, repo: &str, cwd: &str) -> Command {
        Command {
            command: text.to_string(),
            cwd: cwd.to_string(),
            repo: Some(repo.to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: "sess-test".to_string(),
        }
    }

    fn make_ctx(query: &str, previous_command: Option<&str>) -> PipelineContext {
        PipelineContext {
            query: query.to_string(),
            current_repo: Some("/repo".to_string()),
            current_cwd: "/repo".to_string(),
            previous_command: previous_command.map(String::from),
            now: Utc::now(),
            weights: ScoringWeights::default(),
            limit: 10,
            candidate_pool_size: 50,
        }
    }

    /// Smoke test: seed a few commands + one transition, then run the pipeline
    /// across the typical query shapes. The goal is "does the aggregation
    /// execute without an error from MongoDB" — would have caught the prior
    /// `$$cmd` undefined-variable bug, which broke every pipeline query.
    #[tokio::test]
    async fn pipeline_search_runs_across_query_shapes() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => {
                eprintln!("skipping: TEST_MONGODB not set");
                return;
            }
        };

        // Seed: two `cargo` commands and one `git status` → `git diff` transition.
        store.save_command(&make_cmd("cargo build", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("cargo test",  "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("git diff",    "/repo", "/repo")).await.unwrap();
        store.record_transition("/repo", "/repo", "git status", "git diff").await.unwrap();

        // (query, previous_command) — covers text path, empty-query path,
        // FTS miss, and the with/without `previous_command` branch in
        // `total_transition_count`.
        let cases: &[(&str, Option<&str>)] = &[
            ("cargo",   Some("git status")),
            ("cargo",   None),
            ("",        Some("git status")),
            ("zzzzzz",  None),  // FTS miss → empty result, not an error
        ];

        for (query, prev) in cases {
            let ctx = make_ctx(query, *prev);
            let results = store
                .pipeline_search(&ctx)
                .await
                .unwrap_or_else(|e| panic!("pipeline_search failed for (q={query:?}, prev={prev:?}): {e}"));

            // Every result must carry the score keys the demo UI expects.
            for r in &results {
                for key in ["repo_match", "cwd_match", "frequency", "fuzzy_match", "markov", "recency_factor"] {
                    assert!(
                        r.breakdown.contains_key(key),
                        "result for q={query:?} prev={prev:?} missing key {key}: {:?}",
                        r.breakdown
                    );
                }
            }
        }

        drop_db(&store).await;
    }

    /// Confirms the Markov blend actually rewards a transition target. Earlier
    /// the pipeline could return zero for `markov` because `$$cmd` was undefined;
    /// this asserts the value is positive when the candidate matches a known
    /// transition target.
    #[tokio::test]
    async fn pipeline_search_scores_markov_transition_target() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => {
                eprintln!("skipping: TEST_MONGODB not set");
                return;
            }
        };

        // git status was followed by git diff three times.
        store.save_command(&make_cmd("git diff", "/repo", "/repo")).await.unwrap();
        for _ in 0..3 {
            store.record_transition("/repo", "/repo", "git status", "git diff").await.unwrap();
        }

        let ctx = make_ctx("git diff", Some("git status"));
        let results = store.pipeline_search(&ctx).await.unwrap();

        let diff = results.iter().find(|r| r.command == "git diff").expect("git diff in results");
        let markov = diff.breakdown.get("markov").copied().unwrap_or(0.0);
        assert!(markov > 0.0, "expected positive markov score for transition target, got {markov} (breakdown: {:?})", diff.breakdown);

        drop_db(&store).await;
    }
}
