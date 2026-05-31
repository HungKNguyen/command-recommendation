//! MongoDB Aggregation Pipeline Scoring — the canonical scoring path for the
//! MongoDB backend. All six weighted signals plus the recency multiplier are
//! computed inside a single aggregation: hybrid retrieval (`$search` +
//! `$unionWith($vectorSearch)`) followed by the shared scoring stages. Requires
//! `mongot` (MongoDB Community 8.2+ Search / Atlas).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use mongodb::bson::{doc, Bson, Document};

use crate::config::ScoringWeights;
use crate::storage::mongodb::{map_db_err, MongoDbStore};
use crate::storage::StorageError;

/// Name of the Atlas-style full-text search index on `commands.command`.
const SEARCH_INDEX: &str = "command_search";
/// Name of the vector search index on `commands.embedding`.
const VECTOR_INDEX: &str = "embedding_index";

/// Context needed to build and execute the scoring pipeline.
#[derive(Debug, Clone)]
pub struct PipelineContext {
    pub query: String,
    pub current_repo: Option<String>,
    pub current_cwd: String,
    pub previous_command: Option<String>,
    /// Ghost-text mode: retrieve only commands that START WITH `query` (inline
    /// completion), mirroring the SQLite `LIKE 'query%'` prefix path. When set,
    /// retrieval is an anchored-regex scan instead of `$search`.
    pub prefix_only: bool,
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
fn build_scoring_stages(ctx: &PipelineContext) -> Vec<Document> {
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

    // -- Markov: 3-level Bayesian blend (cwd → repo → global) computed in-pipeline,
    //    mirroring `scoring::markov_blend_score`. A single $lookup pulls EVERY
    //    transition for `from_command` across all repos (global ⊇ repo ⊇ cwd);
    //    the three levels are derived by filtering that array, with exclusive
    //    priors (repo-excl-cwd, global-excl-repo).
    if let Some(ref prev_cmd) = ctx.previous_command {
        let repo_str = ctx.current_repo.as_deref().unwrap_or("");
        let current_cwd = ctx.current_cwd.as_str();

        // Pull all transitions for this from_command — every repo and cwd.
        // Matching `from_command` alone uses the { from_command: 1 } index.
        stages.push(doc! {
            "$lookup": {
                "from": "transitions",
                "pipeline": [
                    { "$match": { "from_command": prev_cmd.as_str() } }
                ],
                "as": "txns"
            }
        });

        // Six base sums over the looked-up array.
        let sum_repo_total = doc! { "$sum": { "$map": {
            "input": { "$filter": { "input": "$txns", "as": "t",
                "cond": { "$eq": ["$$t.repo", repo_str] } } },
            "as": "t", "in": "$$t.count"
        } } };
        let sum_cwd_total = doc! { "$sum": { "$map": {
            "input": { "$filter": { "input": "$txns", "as": "t", "cond": { "$and": [
                { "$eq": ["$$t.repo", repo_str] },
                { "$eq": ["$$t.cwd", current_cwd] }
            ] } } },
            "as": "t", "in": "$$t.count"
        } } };
        let sum_repo_count = doc! { "$sum": { "$map": {
            "input": { "$filter": { "input": "$txns", "as": "t", "cond": { "$and": [
                { "$eq": ["$$t.repo", repo_str] },
                { "$eq": ["$$t.to_command", "$command"] }
            ] } } },
            "as": "t", "in": "$$t.count"
        } } };
        let sum_cwd_count = doc! { "$sum": { "$map": {
            "input": { "$filter": { "input": "$txns", "as": "t", "cond": { "$and": [
                { "$eq": ["$$t.repo", repo_str] },
                { "$eq": ["$$t.cwd", current_cwd] },
                { "$eq": ["$$t.to_command", "$command"] }
            ] } } },
            "as": "t", "in": "$$t.count"
        } } };
        let sum_global_total = doc! { "$sum": "$txns.count" };
        let sum_global_count = doc! { "$sum": { "$map": {
            "input": { "$filter": { "input": "$txns", "as": "t",
                "cond": { "$eq": ["$$t.to_command", "$command"] } } },
            "as": "t", "in": "$$t.count"
        } } };

        stages.push(doc! {
            "$addFields": {
                "markov": {
                    "$let": {
                        "vars": {
                            "repo_total": sum_repo_total,
                            "cwd_total": sum_cwd_total,
                            "repo_count": sum_repo_count,
                            "cwd_count": sum_cwd_count,
                            "global_total": sum_global_total,
                            "global_count": sum_global_count,
                        },
                        // Level 1 intermediates (cwd → repo, prior = repo excl. cwd).
                        "in": { "$let": {
                            "vars": {
                                "alpha_cwd": { "$cond": [
                                    { "$gt": ["$$repo_total", 0] },
                                    { "$divide": ["$$cwd_total", "$$repo_total"] },
                                    0.0
                                ] },
                                "cwd_prob": { "$cond": [
                                    { "$gt": ["$$cwd_total", 0] },
                                    { "$divide": ["$$cwd_count", "$$cwd_total"] },
                                    0.0
                                ] },
                                "repo_excl_total": { "$subtract": ["$$repo_total", "$$cwd_total"] },
                                "repo_excl_count": { "$subtract": ["$$repo_count", "$$cwd_count"] },
                            },
                            "in": { "$let": {
                                "vars": {
                                    "blended_local": { "$add": [
                                        { "$multiply": ["$$alpha_cwd", "$$cwd_prob"] },
                                        { "$multiply": [
                                            { "$subtract": [1.0, "$$alpha_cwd"] },
                                            { "$cond": [
                                                { "$gt": ["$$repo_excl_total", 0] },
                                                { "$divide": ["$$repo_excl_count", "$$repo_excl_total"] },
                                                0.0
                                            ] }
                                        ] }
                                    ] }
                                },
                                // Level 2 (repo → global, prior = global excl. repo).
                                // global_total == 0 also covers the all-zero case → 0.
                                "in": { "$cond": {
                                    "if": { "$eq": ["$$global_total", 0] },
                                    "then": "$$blended_local",
                                    "else": { "$let": {
                                        "vars": {
                                            "alpha_repo": { "$divide": ["$$repo_total", "$$global_total"] },
                                            "global_excl_total": { "$subtract": ["$$global_total", "$$repo_total"] },
                                            "global_excl_count": { "$subtract": ["$$global_count", "$$repo_count"] },
                                        },
                                        "in": { "$add": [
                                            { "$multiply": ["$$alpha_repo", "$$blended_local"] },
                                            { "$multiply": [
                                                { "$subtract": [1.0, "$$alpha_repo"] },
                                                { "$cond": [
                                                    { "$gt": ["$$global_excl_total", 0] },
                                                    { "$divide": ["$$global_excl_count", "$$global_excl_total"] },
                                                    0.0
                                                ] }
                                            ] }
                                        ] }
                                    } }
                                } }
                            } }
                        } }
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

/// Escape PCRE metacharacters so a user-typed prefix is matched literally by a
/// MongoDB `$regex`. Without this, a prefix like `git (` or `a.b` would be
/// interpreted as a regular expression.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(c, '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A `$unionWith` stage that seeds the candidate pool with the Markov successors
/// of `prev_cmd`, hydrated from the `commands` collection into the standard
/// candidate shape (`command, cwd, repo, timestamp, exit_code, session_id,
/// frequency` — latest occurrence's metadata + full frequency count). This
/// mirrors SQLite's `markov_candidates` seed-and-merge so a high-probability
/// next command can surface even when text/recency retrieval would not have
/// found it. The caller MUST follow this stage with a `$group` merge by command
/// (so a successor already present in the pool isn't duplicated). Successors
/// with no matching `commands` row are dropped by `$unwind`, matching SQLite's
/// hydrate-by-text (only commands that actually exist are seeded).
fn markov_seed_union(prev_cmd: &str) -> Document {
    doc! {
        "$unionWith": {
            "coll": "transitions",
            "pipeline": [
                { "$match": { "from_command": prev_cmd } },
                // Distinct successors, then hydrate each from the commands collection.
                { "$group": { "_id": "$to_command" } },
                { "$lookup": {
                    "from": "commands",
                    "localField": "_id",
                    "foreignField": "command",
                    "as": "cmd",
                } },
                { "$unwind": "$cmd" },
                { "$replaceWith": "$cmd" },
                // Collapse to one candidate per command: latest metadata + full frequency.
                { "$sort": { "timestamp": -1 } },
                { "$group": {
                    "_id": "$command",
                    "command": { "$first": "$command" },
                    "cwd": { "$first": "$cwd" },
                    "repo": { "$first": "$repo" },
                    "timestamp": { "$first": "$timestamp" },
                    "exit_code": { "$first": "$exit_code" },
                    "session_id": { "$first": "$session_id" },
                    "frequency": { "$sum": 1_i64 },
                } },
            ]
        }
    }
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
    /// Build the text-search pipeline (retrieval + scoring). When `query_vector`
    /// is provided, a `$unionWith($vectorSearch)` branch contributes semantic
    /// candidates with `embedding_similarity`, merged with the `$search` results
    /// by command text. Both `$search` and `$vectorSearch` require `mongot`.
    fn build_text_pipeline(ctx: &PipelineContext, query_vector: Option<&[f32]>) -> Vec<Document> {
        let pool = ctx.candidate_pool_size as i64;

        // Stage 1: full-text retrieval via Atlas-style $search (mongot).
        let mut stages = vec![
            doc! { "$search": {
                "index": SEARCH_INDEX,
                "text": { "query": &ctx.query, "path": "command" }
            } },
            doc! { "$addFields": { "text_score": { "$meta": "searchScore" } } },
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
            doc! { "$limit": pool },
        ];

        // Optional vector branch: $unionWith a sub-pipeline that STARTS with
        // $vectorSearch (a required first-stage), grouped by command.
        if let Some(vec) = query_vector {
            let qvec: Vec<Bson> = vec.iter().map(|v| Bson::Double(*v as f64)).collect();
            stages.push(doc! {
                "$unionWith": {
                    "coll": "commands",
                    "pipeline": [
                        { "$vectorSearch": {
                            "index": VECTOR_INDEX,
                            "path": "embedding",
                            "queryVector": qvec,
                            "numCandidates": pool * 10,
                            "limit": pool,
                        } },
                        { "$addFields": { "embedding_similarity": { "$meta": "vectorSearchScore" } } },
                        { "$sort": { "timestamp": -1 } },
                        { "$group": {
                            "_id": "$command",
                            "command": { "$first": "$command" },
                            "cwd": { "$first": "$cwd" },
                            "repo": { "$first": "$repo" },
                            "timestamp": { "$first": "$timestamp" },
                            "exit_code": { "$first": "$exit_code" },
                            "session_id": { "$first": "$session_id" },
                            "embedding_similarity": { "$max": "$embedding_similarity" },
                            "frequency": { "$sum": 1_i64 },
                        } },
                    ]
                }
            });
        }

        // Optional Markov-seed branch: pull the successors of `previous_command`
        // into the pool so a strongly-predicted next command competes even when
        // $search/$vectorSearch wouldn't have surfaced it (parity with SQLite).
        if let Some(ref prev_cmd) = ctx.previous_command {
            stages.push(markov_seed_union(prev_cmd));
        }

        // If either branch ran, merge by command: max scores, max frequency
        // ($max avoids double-counting a doc matched by multiple branches),
        // first metadata. Missing score fields are null → ignored by $max.
        if query_vector.is_some() || ctx.previous_command.is_some() {
            stages.push(doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "text_score": { "$max": "$text_score" },
                "embedding_similarity": { "$max": "$embedding_similarity" },
                "frequency": { "$max": "$frequency" },
            } });
        }

        stages.extend(build_scoring_stages(ctx));
        stages
    }

    /// Build the empty-query pipeline (recent commands + scoring). No vector
    /// union: empty queries can't be embedded meaningfully, and the modes that
    /// use them (predict_next/ghost_text) have `embedding_weight = 0`. When a
    /// `previous_command` is present (predict_next), a Markov-seed `$unionWith`
    /// injects its successors so a strongly-predicted next command can surface
    /// even if it aged out of the recent window — parity with the SQLite path.
    fn build_recent_pipeline(ctx: &PipelineContext) -> Vec<Document> {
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

        if let Some(ref prev_cmd) = ctx.previous_command {
            stages.push(markov_seed_union(prev_cmd));
            // Merge the recent + Markov-seed branches by command: first metadata,
            // max frequency ($max, not $sum — both branches compute the command's
            // full frequency, so summing would double-count a shared command).
            stages.push(doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "frequency": { "$max": "$frequency" },
            } });
        }

        stages.extend(build_scoring_stages(ctx));
        stages
    }

    /// Build the prefix (ghost-text) pipeline: retrieve only commands that START
    /// WITH `query` via an anchored, case-insensitive `$regex` `$match` — the
    /// MongoDB equivalent of SQLite's `command LIKE 'query%'`. No `$search` or
    /// vector branch (mirrors SQLite skipping FTS5/embeddings in prefix mode), so
    /// this path does not require `mongot`. Markov successors are still seeded
    /// (a predicted next command that also starts with the prefix should surface),
    /// but a post-union prefix `$match` guarantees every candidate matches.
    fn build_prefix_pipeline(ctx: &PipelineContext) -> Vec<Document> {
        let anchored = format!("^{}", regex_escape(&ctx.query));

        let mut stages = vec![
            doc! { "$match": { "command": { "$regex": &anchored, "$options": "i" } } },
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

        if let Some(ref prev_cmd) = ctx.previous_command {
            stages.push(markov_seed_union(prev_cmd));
            stages.push(doc! { "$group": {
                "_id": "$command",
                "command": { "$first": "$command" },
                "cwd": { "$first": "$cwd" },
                "repo": { "$first": "$repo" },
                "timestamp": { "$first": "$timestamp" },
                "exit_code": { "$first": "$exit_code" },
                "session_id": { "$first": "$session_id" },
                "frequency": { "$max": "$frequency" },
            } });
            // Guard: a Markov-seeded successor must also satisfy the typed prefix.
            stages.push(doc! { "$match": { "command": { "$regex": &anchored, "$options": "i" } } });
        }

        stages.extend(build_scoring_stages(ctx));
        stages
    }

    /// Choose and build the right pipeline for `ctx`, embedding the query for the
    /// vector branch when an embedder is available.
    fn build_pipeline_for(&self, ctx: &PipelineContext) -> Vec<Document> {
        if ctx.query.trim().is_empty() {
            Self::build_recent_pipeline(ctx)
        } else if ctx.prefix_only {
            // Ghost-text inline completion: prefix match only, no $search/vectors.
            Self::build_prefix_pipeline(ctx)
        } else {
            let qvec = self.embed_query(&ctx.query);
            Self::build_text_pipeline(ctx, qvec.as_deref())
        }
    }

    /// Execute the full scoring pipeline and return scored results.
    pub async fn pipeline_search(
        &self,
        ctx: &PipelineContext,
    ) -> Result<Vec<PipelineScoredResult>, StorageError> {
        use futures_util::StreamExt;

        let pipeline = self.build_pipeline_for(ctx);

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

        let pipeline = self.build_pipeline_for(ctx);
        let pipeline_clone = pipeline.clone();

        let mut cursor = self.commands.aggregate(pipeline).await.map_err(map_db_err)?;

        let mut docs = Vec::new();
        while let Some(doc_result) = cursor.next().await {
            docs.push(doc_result.map_err(map_db_err)?);
        }

        Ok((parse_results(docs), pipeline_clone))
    }
}

/// Pure pipeline-construction tests — no MongoDB required, so they always run.
/// They lock in the *shape* of the generated aggregation (hybrid stages, 3-level
/// Markov) which the type checker can't verify.
#[cfg(test)]
mod construction_tests {
    use super::*;

    fn ctx(query: &str, prev: Option<&str>) -> PipelineContext {
        PipelineContext {
            query: query.to_string(),
            current_repo: Some("/repo".to_string()),
            current_cwd: "/repo/src".to_string(),
            previous_command: prev.map(String::from),
            prefix_only: false,
            now: DateTime::<Utc>::from_timestamp_millis(1_700_000_000_000).unwrap(),
            weights: ScoringWeights::default(),
            limit: 10,
            candidate_pool_size: 50,
        }
    }

    /// Render every stage to a single string for substring assertions.
    fn dump(stages: &[Document]) -> String {
        stages.iter().map(|d| format!("{d:?}")).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn text_pipeline_uses_search_and_no_vector_without_embedding() {
        let stages = MongoDbStore::build_text_pipeline(&ctx("cargo build", None), None);
        let s = dump(&stages);
        assert!(s.contains("$search"), "text pipeline must use $search: {s}");
        assert!(!s.contains("$vectorSearch"), "no vector branch without an embedding");
        assert!(!s.contains("$unionWith"), "no union without an embedding");
    }

    #[test]
    fn text_pipeline_adds_vector_union_with_embedding() {
        let qvec = vec![0.1_f32; 384];
        let stages = MongoDbStore::build_text_pipeline(&ctx("cargo build", None), Some(&qvec));
        let s = dump(&stages);
        assert!(s.contains("$search"), "still has the text branch");
        assert!(s.contains("$unionWith"), "hybrid must $unionWith the vector branch");
        assert!(s.contains("$vectorSearch"), "union sub-pipeline must $vectorSearch");
    }

    #[test]
    fn recent_pipeline_has_no_search_or_vector() {
        let stages = MongoDbStore::build_recent_pipeline(&ctx("", Some("git add .")));
        let s = dump(&stages);
        assert!(!s.contains("$search"), "empty-query path is recent-scan, no $search");
        assert!(!s.contains("$vectorSearch"), "empty-query path has no vector branch");
    }

    #[test]
    fn recent_pipeline_seeds_markov_with_previous_command() {
        // With a previous command, the recent pool is augmented by a Markov-seed
        // $unionWith on the transitions collection (parity with SQLite).
        let with_prev = dump(&MongoDbStore::build_recent_pipeline(&ctx("", Some("git add ."))));
        assert!(with_prev.contains("$unionWith"), "predict_next must seed Markov successors");
        assert!(with_prev.contains("transitions"), "seed unions the transitions collection");
        assert!(with_prev.contains("from_command"), "seed matches the previous command");

        // Without one, the empty-query path is a plain recent scan — no union.
        let no_prev = dump(&MongoDbStore::build_recent_pipeline(&ctx("", None)));
        assert!(!no_prev.contains("$unionWith"), "no Markov seed without a previous command");
    }

    #[test]
    fn prefix_pipeline_filters_to_anchored_regex_no_search() {
        let stages = MongoDbStore::build_prefix_pipeline(&ctx("git c", None));
        let s = dump(&stages);
        assert!(!s.contains("$search"), "prefix path must not use $search (mongot)");
        assert!(!s.contains("$vectorSearch"), "prefix path has no vector branch");
        assert!(s.contains("$regex"), "prefix path retrieves via $regex");
        assert!(s.contains("^git c"), "regex must be anchored to the typed prefix");
    }

    #[test]
    fn prefix_pipeline_escapes_regex_metacharacters() {
        // A prefix containing regex metacharacters must be matched literally.
        assert_eq!(regex_escape("git (a."), r"git \(a\.");
        assert_eq!(regex_escape("a|b*c+"), r"a\|b\*c\+");
        assert_eq!(regex_escape("plain text"), "plain text");
    }

    #[test]
    fn prefix_pipeline_guards_markov_seed_with_prefix() {
        // With a previous command the Markov seed runs, but a trailing prefix
        // $match must follow it so seeded successors still satisfy the prefix.
        let stages = MongoDbStore::build_prefix_pipeline(&ctx("git c", Some("git add .")));
        let s = dump(&stages);
        assert!(s.contains("transitions"), "prefix path still seeds Markov successors");
        // The anchored regex appears at least twice: initial retrieval + post-seed guard.
        assert!(s.matches("^git c").count() >= 2, "Markov seed must be guarded by the prefix match");
    }

    #[test]
    fn text_pipeline_seeds_markov_with_previous_command() {
        // The typed-search path also seeds Markov successors so a predicted next
        // command competes even when $search wouldn't have surfaced it.
        let stages = MongoDbStore::build_text_pipeline(&ctx("cargo", Some("git add .")), None);
        let s = dump(&stages);
        assert!(s.contains("$search"), "still retrieves via $search");
        assert!(s.contains("transitions"), "seeds the transitions collection");
        assert!(s.contains("from_command"), "seed matches the previous command");
    }

    #[test]
    fn scoring_stages_markov_is_three_level() {
        let stages = build_scoring_stages(&ctx("cargo", Some("git add .")));
        let s = dump(&stages);
        // Global $lookup (no repo filter) + the global-level blend vars.
        assert!(s.contains("\"$lookup\"") || s.contains("$lookup"), "markov needs a $lookup");
        assert!(s.contains("txns"), "looked-up transitions array is named txns");
        assert!(s.contains("global_total"), "3-level blend references global_total");
        assert!(s.contains("global_excl_total"), "3-level blend uses an exclusive global prior");
    }

    #[test]
    fn scoring_stages_markov_zero_without_previous_command() {
        let stages = build_scoring_stages(&ctx("cargo", None));
        let s = dump(&stages);
        assert!(!s.contains("txns"), "no transition lookup when there is no previous command");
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
    use crate::scoring::markov_blend_score;
    use crate::storage::{HistoryStore, Transition};
    use crate::types::Command;
    use chrono::Utc;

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
            prefix_only: false,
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

        // Empty-query (recent-scan) cases only — these exercise the in-DB
        // scoring + 3-level Markov $lookup without needing `mongot`. The text /
        // hybrid `$search` shapes are covered by `pipeline_hybrid_*` under
        // TEST_MONGODB_SEARCH.
        let cases: &[(&str, Option<&str>)] = &[
            ("", Some("git status")),
            ("", None),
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

        // Empty query → recent-scan path (no mongot needed); markov via $lookup.
        let ctx = make_ctx("", Some("git status"));
        let results = store.pipeline_search(&ctx).await.unwrap();

        let diff = results.iter().find(|r| r.command == "git diff").expect("git diff in results");
        let markov = diff.breakdown.get("markov").copied().unwrap_or(0.0);
        assert!(markov > 0.0, "expected positive markov score for transition target, got {markov} (breakdown: {:?})", diff.breakdown);

        drop_db(&store).await;
    }

    /// Ghost-text prefix mode must return ONLY commands that start with the typed
    /// prefix (parity with SQLite's `LIKE 'prefix%'`). Runs on plain mongod — the
    /// prefix path uses `$regex`, not `$search`, so no `mongot` is required.
    #[tokio::test]
    async fn pipeline_prefix_returns_only_prefix_matches() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => { eprintln!("skipping: TEST_MONGODB not set"); return; }
        };

        store.save_command(&make_cmd("git commit", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("git checkout main", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("git push", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("docker ps", "/repo", "/repo")).await.unwrap();

        let mut ctx = make_ctx("git c", None);
        ctx.prefix_only = true;

        let results = store.pipeline_search(&ctx).await.unwrap();
        let cmds: Vec<&str> = results.iter().map(|r| r.command.as_str()).collect();

        assert!(cmds.contains(&"git commit"), "expected 'git commit', got {cmds:?}");
        assert!(cmds.contains(&"git checkout main"), "expected 'git checkout main', got {cmds:?}");
        // Everything returned must start with the prefix — no $search-style token matches.
        assert!(
            results.iter().all(|r| r.command.starts_with("git c")),
            "prefix mode leaked non-prefix commands: {cmds:?}"
        );
        assert!(!cmds.contains(&"git push"), "'git push' does not start with 'git c'");
        assert!(!cmds.contains(&"docker ps"), "'docker ps' does not start with 'git c'");

        drop_db(&store).await;
    }

    /// Parity with SQLite: a strongly-predicted successor must surface even when
    /// it has aged out of the recent candidate window. Without the Markov-seed
    /// `$unionWith`, the in-DB recent scan alone could never return it.
    #[tokio::test]
    async fn pipeline_markov_seeds_successor_absent_from_recent_pool() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => { eprintln!("skipping: TEST_MONGODB not set"); return; }
        };

        // "git commit" exists in history but is the OLDEST command; the newer
        // "ls" fills a recent pool of size 1, evicting "git commit" entirely.
        store.save_command(&make_cmd("git commit", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("ls",         "/repo", "/repo")).await.unwrap();
        store.record_transition_bulk("/repo", "/repo", "git add .", "git commit", 5).await.unwrap();

        let mut ctx = make_ctx("", Some("git add ."));
        ctx.candidate_pool_size = 1; // recent scan alone would return only "ls"

        let results = store.pipeline_search(&ctx).await.unwrap();
        let commit = results.iter().find(|r| r.command == "git commit").expect(
            "Markov successor must be seeded into the pool even when absent from the recent window",
        );
        assert!(
            commit.breakdown.get("markov").copied().unwrap_or(0.0) > 0.0,
            "seeded successor must carry its markov score, got breakdown {:?}",
            commit.breakdown
        );

        drop_db(&store).await;
    }

    /// The in-pipeline 3-level Markov blend must match the Rust scorer
    /// (`markov_blend_score`) bit-for-bit on the same data. Uses the empty-query
    /// path so no `mongot` is required. Default weights → markov_weight = 1.0, so
    /// `breakdown["markov"]` equals the raw blend.
    #[tokio::test]
    async fn pipeline_markov_matches_rust_scorer() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => { eprintln!("skipping: TEST_MONGODB not set"); return; }
        };

        store.save_command(&make_cmd("git commit", "/repoA", "/repoA/src")).await.unwrap();
        store.save_command(&make_cmd("git push",   "/repoA", "/repoA/src")).await.unwrap();

        // Transitions across two repos + two cwds, all from "git add .".
        store.record_transition_bulk("/repoA", "/repoA/src",   "git add .", "git commit", 5).await.unwrap();
        store.record_transition_bulk("/repoA", "/repoA/tests", "git add .", "git commit", 2).await.unwrap();
        store.record_transition_bulk("/repoA", "/repoA/src",   "git add .", "git push",   1).await.unwrap();
        store.record_transition_bulk("/repoB", "/repoB",       "git add .", "git commit", 3).await.unwrap();
        store.record_transition_bulk("/repoB", "/repoB",       "git add .", "git push",   4).await.unwrap();

        let mut ctx = make_ctx("", Some("git add ."));
        ctx.current_repo = Some("/repoA".to_string());
        ctx.current_cwd = "/repoA/src".to_string();

        let results = store.pipeline_search(&ctx).await.unwrap();
        let commit = results.iter().find(|r| r.command == "git commit").expect("git commit present");
        let pipeline_markov = commit.breakdown.get("markov").copied().unwrap_or(0.0);

        // Reconstruct the same view the Rust scorer sees: repo-scoped + global.
        let now = Utc::now();
        let t = |to: &str, cwd: &str, count: u64| Transition {
            from_command: "git add .".into(), to_command: to.into(), cwd: cwd.into(), count, last_seen: now,
        };
        let repo_transitions = vec![
            t("git commit", "/repoA/src", 5),
            t("git commit", "/repoA/tests", 2),
            t("git push",   "/repoA/src", 1),
        ];
        let global_transitions = vec![
            t("git commit", "/repoA/src", 5),
            t("git commit", "/repoA/tests", 2),
            t("git push",   "/repoA/src", 1),
            t("git commit", "/repoB", 3),
            t("git push",   "/repoB", 4),
        ];
        let expected = markov_blend_score("git commit", "/repoA/src", &repo_transitions, &global_transitions);

        assert!(
            (pipeline_markov - expected).abs() < 1e-6,
            "pipeline markov {pipeline_markov} != rust scorer {expected}"
        );

        drop_db(&store).await;
    }

    /// A brand-new repo (no local transitions) must fall back to the pure global
    /// prior, exactly like the Rust scorer's 3-level blend.
    #[tokio::test]
    async fn pipeline_markov_global_fallback_for_new_repo() {
        let store = match connect_and_clean().await {
            Some(s) => s,
            None => { eprintln!("skipping: TEST_MONGODB not set"); return; }
        };

        store.save_command(&make_cmd("git commit", "/new", "/new")).await.unwrap();
        store.save_command(&make_cmd("git push",   "/new", "/new")).await.unwrap();
        // Transitions only in a different repo.
        store.record_transition_bulk("/other", "/other", "git add .", "git commit", 8).await.unwrap();
        store.record_transition_bulk("/other", "/other", "git add .", "git push",   2).await.unwrap();

        let mut ctx = make_ctx("", Some("git add ."));
        ctx.current_repo = Some("/new".to_string());
        ctx.current_cwd = "/new".to_string();

        let results = store.pipeline_search(&ctx).await.unwrap();
        let commit = results.iter().find(|r| r.command == "git commit").expect("git commit present");
        let push = results.iter().find(|r| r.command == "git push").expect("git push present");
        let m_commit = commit.breakdown.get("markov").copied().unwrap_or(0.0);
        let m_push = push.breakdown.get("markov").copied().unwrap_or(0.0);

        // New repo → pure global prior: 8/10 vs 2/10.
        assert!((m_commit - 0.8).abs() < 1e-6, "commit markov should be 8/10, got {m_commit}");
        assert!((m_push - 0.2).abs() < 1e-6, "push markov should be 2/10, got {m_push}");

        drop_db(&store).await;
    }

    /// Hybrid text + vector path. Requires `mongot` (Community 8.2 Search) plus
    /// the `command_search` + `embedding_index` indexes, and the embedder
    /// (`neural-embeddings`). Gated by TEST_MONGODB_SEARCH so it no-ops otherwise.
    #[cfg(feature = "neural-embeddings")]
    #[tokio::test]
    async fn pipeline_hybrid_populates_embedding() {
        use std::sync::Arc;
        let uri = match std::env::var("TEST_MONGODB_SEARCH") {
            Ok(u) if !u.is_empty() => u,
            _ => { eprintln!("skipping: TEST_MONGODB_SEARCH not set"); return; }
        };
        let embedder: Arc<dyn crate::embedder::Embedder> =
            Arc::new(crate::embedder::SentenceEmbedder::new().expect("load embedder"));
        // Self-contained: own throwaway DB with its own Search indexes (dropped at
        // the end), so the test doesn't depend on any externally-created indexes.
        let db_name = format!("command_rec_hybrid_test_{}", uuid::Uuid::new_v4().simple());
        let store = MongoDbStore::connect(&uri, &db_name, Some(embedder))
            .await
            .expect("connect to TEST_MONGODB_SEARCH");

        // Seed first (creates the collection + writes embeddings), then create the
        // Search indexes so mongot initial-syncs the existing docs.
        store.save_command(&make_cmd("docker compose up -d", "/repo", "/repo")).await.unwrap();
        store.save_command(&make_cmd("cargo build --release", "/repo", "/repo")).await.unwrap();

        let idx = mongodb::Client::with_uri_str(&uri).await.unwrap()
            .database(&db_name)
            .run_command(doc! {
                "createSearchIndexes": "commands",
                "indexes": [
                    { "name": "command_search", "type": "search",
                      "definition": { "mappings": { "dynamic": false,
                          "fields": { "command": { "type": "string" } } } } },
                    { "name": "embedding_index", "type": "vectorSearch",
                      "definition": { "fields": [ { "type": "vector", "path": "embedding",
                          "numDimensions": 384, "similarity": "cosine" } ] } },
                ]
            })
            .await;
        if let Err(e) = idx {
            eprintln!("createSearchIndexes failed (mongot required for this test): {e}");
        }

        let mut ctx = make_ctx("start containers", None);
        ctx.weights.embedding_weight = 3.0;

        // mongot indexes via change streams / initial sync with lag, so poll until
        // the seeded docs are searchable (or give up).
        let mut found = false;
        for _ in 0..40 {
            let results = store.pipeline_search(&ctx).await.unwrap();
            if results.iter().any(|r| r.breakdown.get("embedding_similarity").copied().unwrap_or(0.0) > 0.0) {
                found = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        drop_db(&store).await;
        assert!(found, "hybrid pipeline should surface a non-zero embedding_similarity within the indexing window");
    }
}
