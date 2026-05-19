use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::storage::Transition;
use crate::types::{CommandCandidate, Recommendation};

/// Context for the current search session, used by the scoring engine.
pub struct ScoringContext {
    /// The current git repository root, if any.
    pub current_repo: Option<String>,
    /// The current working directory.
    pub current_cwd: String,
    /// The search query text.
    pub query: String,
    /// The current time (for recency scoring).
    pub now: DateTime<Utc>,
    /// Markov transition data from the previous command (if any).
    /// Maps to_command -> transition count.
    pub markov_transitions: HashMap<String, u64>,
    /// Weight for embedding similarity signal (configurable, 0.0 when SQLite backend).
    pub embedding_weight: f64,
}

// Scoring weights
const REPO_WEIGHT: f64 = 3.0;
const CWD_WEIGHT: f64 = 2.0;
const RECENCY_WEIGHT: f64 = 1.5;
const FREQUENCY_WEIGHT: f64 = 1.0;
const FUZZY_MATCH_WEIGHT: f64 = 1.5;
const MARKOV_WEIGHT: f64 = 2.5;

// Recency decay: half-life in hours (score halves every 24 hours)
const RECENCY_HALF_LIFE_HOURS: f64 = 24.0;

/// Build a markov_transitions map from a list of Transition records.
pub fn transitions_to_map(transitions: &[Transition]) -> HashMap<String, u64> {
    transitions
        .iter()
        .map(|t| (t.to_command.clone(), t.count))
        .collect()
}

/// Score and rank a set of command candidates using heuristic signals.
///
/// Takes raw search results (with backend scores) and re-ranks them based on:
/// - Same repo match (significant boost)
/// - Same cwd match (medium boost)
/// - Recency (exponential decay)
/// - Frequency (how many times the command appears in results for this repo)
/// - Fuzzy text match against the query
/// - Markov chain probability (if previous_command context is available)
pub fn score_candidates(
    candidates: Vec<CommandCandidate>,
    context: &ScoringContext,
) -> Vec<Recommendation> {
    // Count frequency: how many times each command text appears (proxy for frequency in repo)
    let mut freq_map: HashMap<String, usize> = HashMap::new();
    for c in &candidates {
        *freq_map.entry(c.command.command.clone()).or_insert(0) += 1;
    }
    let max_freq = freq_map.values().copied().max().unwrap_or(1).max(1) as f64;

    let mut recommendations: Vec<Recommendation> = candidates
        .into_iter()
        .map(|c| score_single(c, context, &freq_map, max_freq))
        .collect();

    // Sort by combined score descending
    recommendations
        .sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));

    recommendations
}

fn score_single(
    candidate: CommandCandidate,
    context: &ScoringContext,
    freq_map: &HashMap<String, usize>,
    max_freq: f64,
) -> Recommendation {
    let mut breakdown: HashMap<String, f64> = HashMap::new();

    // 1. Repo match: significant boost if command was run in the same repo
    let repo_score = if let (Some(ref current), Some(ref cmd_repo)) =
        (&context.current_repo, &candidate.command.repo)
    {
        if current == cmd_repo {
            1.0
        } else {
            0.0
        }
    } else {
        0.0
    };
    breakdown.insert("repo_match".to_string(), repo_score * REPO_WEIGHT);

    // 2. CWD match: medium boost if command was run in the same directory
    let cwd_score = if candidate.command.cwd == context.current_cwd {
        1.0
    } else {
        0.0
    };
    breakdown.insert("cwd_match".to_string(), cwd_score * CWD_WEIGHT);

    // 3. Recency: exponential decay based on time since command was run
    let hours_ago = (context.now - candidate.command.timestamp).num_seconds() as f64 / 3600.0;
    let recency_score = (-(hours_ago.max(0.0)) * (2.0_f64.ln() / RECENCY_HALF_LIFE_HOURS)).exp();
    breakdown.insert("recency".to_string(), recency_score * RECENCY_WEIGHT);

    // 4. Frequency: normalized count of how often this command appears
    let freq = *freq_map.get(&candidate.command.command).unwrap_or(&0) as f64;
    let frequency_score = freq / max_freq;
    breakdown.insert("frequency".to_string(), frequency_score * FREQUENCY_WEIGHT);

    // 5. Fuzzy text match: simple similarity between query and command text
    let fuzzy_score = fuzzy_match_score(&context.query, &candidate.command.command);
    breakdown.insert("fuzzy_match".to_string(), fuzzy_score * FUZZY_MATCH_WEIGHT);

    // 6. Markov chain: boost commands that commonly follow the previous command
    let markov_score = if context.markov_transitions.is_empty() {
        0.0
    } else {
        let total_count: u64 = context.markov_transitions.values().sum();
        if total_count > 0 {
            let count = context
                .markov_transitions
                .get(&candidate.command.command)
                .copied()
                .unwrap_or(0);
            count as f64 / total_count as f64
        } else {
            0.0
        }
    };
    breakdown.insert("markov".to_string(), markov_score * MARKOV_WEIGHT);

    // 7. Embedding similarity: use raw backend score if available (MongoDB Atlas)
    let embedding_score = candidate
        .raw_scores
        .get("embedding_similarity")
        .copied()
        .unwrap_or(0.0);
    breakdown.insert(
        "embedding_similarity".to_string(),
        embedding_score * context.embedding_weight,
    );

    // Include raw backend scores in breakdown
    for (key, value) in &candidate.raw_scores {
        breakdown.insert(format!("raw_{key}"), *value);
    }

    let total: f64 = breakdown
        .iter()
        .filter(|(k, _)| !k.starts_with("raw_"))
        .map(|(_, v)| v)
        .sum();

    Recommendation {
        command: candidate.command.command,
        score: total,
        score_breakdown: breakdown,
        repo: candidate.command.repo,
        timestamp: Some(candidate.command.timestamp.to_rfc3339()),
    }
}

/// Compute a fuzzy match score between query and command text.
/// Returns a value between 0.0 and 1.0.
fn fuzzy_match_score(query: &str, command: &str) -> f64 {
    let query_lower = query.to_lowercase();
    let cmd_lower = command.to_lowercase();

    if query_lower.is_empty() || cmd_lower.is_empty() {
        return 0.0;
    }

    // Exact substring match gets highest score
    if cmd_lower.contains(&query_lower) {
        // Score based on how much of the command the query covers
        let coverage = query_lower.len() as f64 / cmd_lower.len().max(1) as f64;
        return (0.5 + 0.5 * coverage).min(1.0);
    }

    // Word-level overlap scoring
    let query_words: Vec<&str> = query_lower.split_whitespace().collect();
    let cmd_words: Vec<&str> = cmd_lower.split_whitespace().collect();

    let mut matches = 0;
    for qw in &query_words {
        for cw in &cmd_words {
            if cw.starts_with(qw) || qw.starts_with(cw) {
                matches += 1;
                break;
            }
        }
    }

    matches as f64 / query_words.len().max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Command;
    use chrono::{Duration, Utc};

    fn make_candidate(
        cmd: &str,
        cwd: &str,
        repo: Option<&str>,
        hours_ago: i64,
        raw_score: f64,
    ) -> CommandCandidate {
        let now = Utc::now();
        CommandCandidate {
            command: Command {
                command: cmd.to_string(),
                cwd: cwd.to_string(),
                repo: repo.map(|s| s.to_string()),
                timestamp: now - Duration::hours(hours_ago),
                exit_code: 0,
                session_id: "test".to_string(),
            },
            raw_scores: HashMap::from([("fts5_rank".to_string(), raw_score)]),
        }
    }

    fn default_context() -> ScoringContext {
        ScoringContext {
            current_repo: Some("/my-repo".to_string()),
            current_cwd: "/my-repo/src".to_string(),
            query: "cargo".to_string(),
            now: Utc::now(),
            markov_transitions: HashMap::new(),
            embedding_weight: 0.0,
        }
    }

    #[test]
    fn test_same_repo_boost() {
        let ctx = default_context();
        let candidates = vec![
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("cargo build", "/other/src", Some("/other-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results.len(), 2);
        // Same repo should score higher
        assert!(results[0].score > results[1].score);
        assert!(results[0].score_breakdown["repo_match"] > 0.0);
        assert_eq!(results[1].score_breakdown["repo_match"], 0.0);
    }

    #[test]
    fn test_same_cwd_boost() {
        let ctx = default_context();
        let candidates = vec![
            make_candidate("cargo test", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("cargo test", "/my-repo/tests", Some("/my-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        // Same cwd should score higher
        assert!(results[0].score_breakdown["cwd_match"] > 0.0);
        assert_eq!(results[1].score_breakdown["cwd_match"], 0.0);
    }

    #[test]
    fn test_recency_decay() {
        let ctx = default_context();
        let candidates = vec![
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 0, 1.0),
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 48, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        // More recent command should have higher recency score
        assert!(results[0].score_breakdown["recency"] > results[1].score_breakdown["recency"]);
    }

    #[test]
    fn test_frequency_boost() {
        let ctx = default_context();
        // "cargo build" appears 3 times, "cargo test" appears once
        let candidates = vec![
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 2, 1.0),
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 3, 1.0),
            make_candidate("cargo test", "/my-repo/src", Some("/my-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        // Find the cargo build and cargo test entries
        let build_freq = results
            .iter()
            .find(|r| r.command == "cargo build")
            .unwrap()
            .score_breakdown["frequency"];
        let test_freq = results
            .iter()
            .find(|r| r.command == "cargo test")
            .unwrap()
            .score_breakdown["frequency"];
        // cargo build has 3/3 = 1.0 frequency, cargo test has 1/3 frequency
        assert!(build_freq > test_freq);
    }

    #[test]
    fn test_fuzzy_match_exact_substring() {
        let score = fuzzy_match_score("cargo", "cargo build --release");
        assert!(score > 0.5);
    }

    #[test]
    fn test_fuzzy_match_prefix() {
        let score = fuzzy_match_score("car", "cargo build");
        // "car" is a prefix of "cargo" but not full word match; word-level overlap
        assert!(score > 0.0);
    }

    #[test]
    fn test_fuzzy_match_no_match() {
        let score = fuzzy_match_score("python", "cargo build");
        assert_eq!(score, 0.0);
    }

    #[test]
    fn test_fuzzy_match_empty_query() {
        let score = fuzzy_match_score("", "cargo build");
        assert_eq!(score, 0.0);
    }

    #[test]
    fn test_results_sorted_by_score() {
        let ctx = default_context();
        let candidates = vec![
            // Low score: different repo, old, different cwd
            make_candidate("cargo run", "/other", Some("/other"), 100, 0.5),
            // High score: same repo, recent, same cwd
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 0, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].command, "cargo build");
        assert!(results[0].score >= results[1].score);
    }

    #[test]
    fn test_empty_candidates() {
        let ctx = default_context();
        let results = score_candidates(vec![], &ctx);
        assert!(results.is_empty());
    }

    #[test]
    fn test_raw_scores_preserved_in_breakdown() {
        let ctx = default_context();
        let candidates = vec![make_candidate(
            "cargo build",
            "/my-repo/src",
            Some("/my-repo"),
            1,
            0.75,
        )];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["raw_fts5_rank"], 0.75);
    }

    #[test]
    fn test_no_repo_context() {
        let ctx = ScoringContext {
            current_repo: None,
            current_cwd: "/home/user".to_string(),
            query: "ls".to_string(),
            now: Utc::now(),
            markov_transitions: HashMap::new(),
            embedding_weight: 0.0,
        };
        let candidates = vec![make_candidate("ls -la", "/home/user", None, 0, 1.0)];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].score_breakdown["repo_match"], 0.0);
    }

    #[test]
    fn test_markov_boost() {
        let mut ctx = default_context();
        ctx.markov_transitions = HashMap::from([
            ("cargo test".to_string(), 8),
            ("cargo run".to_string(), 2),
        ]);

        let candidates = vec![
            make_candidate("cargo test", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("cargo run", "/my-repo/src", Some("/my-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        // cargo test has 8/10 = 0.8 markov score, cargo run has 2/10 = 0.2
        let test_markov = results
            .iter()
            .find(|r| r.command == "cargo test")
            .unwrap()
            .score_breakdown["markov"];
        let run_markov = results
            .iter()
            .find(|r| r.command == "cargo run")
            .unwrap()
            .score_breakdown["markov"];
        assert!(test_markov > run_markov);
        // Verify the actual weighted values
        assert!((test_markov - 0.8 * MARKOV_WEIGHT).abs() < 0.001);
        assert!((run_markov - 0.2 * MARKOV_WEIGHT).abs() < 0.001);
    }

    #[test]
    fn test_markov_no_transitions_is_zero() {
        let ctx = default_context(); // markov_transitions is empty
        let candidates = vec![make_candidate(
            "cargo build",
            "/my-repo/src",
            Some("/my-repo"),
            1,
            1.0,
        )];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["markov"], 0.0);
    }

    #[test]
    fn test_markov_unknown_command_is_zero() {
        let mut ctx = default_context();
        ctx.markov_transitions = HashMap::from([("cargo test".to_string(), 5)]);

        // "cargo build" is not in the transitions map
        let candidates = vec![make_candidate(
            "cargo build",
            "/my-repo/src",
            Some("/my-repo"),
            1,
            1.0,
        )];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["markov"], 0.0);
    }

    #[test]
    fn test_markov_reranks_results() {
        let mut ctx = default_context();
        // Strong Markov signal for "cargo run" which would otherwise rank lower
        ctx.markov_transitions = HashMap::from([("cargo run".to_string(), 10)]);

        let candidates = vec![
            // Same repo/cwd, recent - would normally rank high
            make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 0, 1.0),
            // Different cwd, older - would normally rank lower, but has Markov boost
            make_candidate("cargo run", "/my-repo/tests", Some("/my-repo"), 2, 0.5),
        ];

        let results = score_candidates(candidates, &ctx);
        // Markov boost (2.5) should push cargo run above cargo build despite lower cwd/recency
        let run_score = results.iter().find(|r| r.command == "cargo run").unwrap();
        assert!(run_score.score_breakdown["markov"] > 0.0);
    }

    #[test]
    fn test_transitions_to_map() {
        use crate::storage::Transition;
        let transitions = vec![
            Transition {
                from_command: "git add .".to_string(),
                to_command: "git commit".to_string(),
                count: 15,
            },
            Transition {
                from_command: "git add .".to_string(),
                to_command: "git status".to_string(),
                count: 5,
            },
        ];

        let map = super::transitions_to_map(&transitions);
        assert_eq!(map.len(), 2);
        assert_eq!(map["git commit"], 15);
        assert_eq!(map["git status"], 5);
    }

    fn make_candidate_with_embedding(
        cmd: &str,
        cwd: &str,
        repo: Option<&str>,
        hours_ago: i64,
        embedding_similarity: f64,
    ) -> CommandCandidate {
        let now = Utc::now();
        CommandCandidate {
            command: Command {
                command: cmd.to_string(),
                cwd: cwd.to_string(),
                repo: repo.map(|s| s.to_string()),
                timestamp: now - Duration::hours(hours_ago),
                exit_code: 0,
                session_id: "test".to_string(),
            },
            raw_scores: HashMap::from([("embedding_similarity".to_string(), embedding_similarity)]),
        }
    }

    #[test]
    fn test_embedding_similarity_with_weight() {
        let mut ctx = default_context();
        ctx.embedding_weight = 2.0;

        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.9),
            make_candidate_with_embedding("cargo test", "/my-repo/src", Some("/my-repo"), 1, 0.3),
        ];

        let results = score_candidates(candidates, &ctx);
        let build = results.iter().find(|r| r.command == "cargo build").unwrap();
        let test = results.iter().find(|r| r.command == "cargo test").unwrap();
        // Higher embedding similarity should get higher embedding score
        assert!(build.score_breakdown["embedding_similarity"] > test.score_breakdown["embedding_similarity"]);
        assert!((build.score_breakdown["embedding_similarity"] - 0.9 * 2.0).abs() < 0.001);
        assert!((test.score_breakdown["embedding_similarity"] - 0.3 * 2.0).abs() < 0.001);
    }

    #[test]
    fn test_embedding_similarity_zero_weight_sqlite() {
        // SQLite backend: embedding_weight = 0.0
        let ctx = default_context(); // embedding_weight is 0.0

        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.95),
        ];

        let results = score_candidates(candidates, &ctx);
        // With zero weight, embedding score should be 0.0
        assert_eq!(results[0].score_breakdown["embedding_similarity"], 0.0);
    }

    #[test]
    fn test_embedding_similarity_missing_from_raw_scores() {
        // When backend doesn't provide embedding_similarity (e.g., SQLite), it defaults to 0
        let mut ctx = default_context();
        ctx.embedding_weight = 2.0;

        let candidates = vec![make_candidate(
            "cargo build", "/my-repo/src", Some("/my-repo"), 1, 1.0,
        )];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["embedding_similarity"], 0.0);
    }

    #[test]
    fn test_embedding_similarity_contributes_to_total() {
        let mut ctx = default_context();
        ctx.embedding_weight = 2.0;

        // Two identical candidates, one with embedding similarity, one without
        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.8),
        ];

        let results_with = score_candidates(candidates, &ctx);

        ctx.embedding_weight = 0.0;
        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.8),
        ];
        let results_without = score_candidates(candidates, &ctx);

        // With embedding weight, total score should be higher
        assert!(results_with[0].score > results_without[0].score);
        assert!((results_with[0].score - results_without[0].score - 0.8 * 2.0).abs() < 0.001);
    }

    #[test]
    fn test_embedding_raw_score_preserved() {
        let mut ctx = default_context();
        ctx.embedding_weight = 2.0;

        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.75),
        ];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["raw_embedding_similarity"], 0.75);
    }
}
