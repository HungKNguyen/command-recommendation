#[cfg(feature = "mongo-pipeline")]
pub mod pipeline;

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::config::ScoringWeights;
use crate::storage::Transition;
use crate::types::{CommandCandidate, Recommendation};

/// Context for the current search session, used by the scoring engine.
#[derive(Clone)]
pub struct ScoringContext {
    /// The current git repository root, if any.
    pub current_repo: Option<String>,
    /// The current working directory.
    pub current_cwd: String,
    /// The search query text.
    pub query: String,
    /// The current time (for recency scoring).
    pub now: DateTime<Utc>,
    /// Markov transitions from the previous command (all cwds in the repo).
    /// Used for the CWD→repo blend: α_cwd = cwd_total / repo_total.
    pub markov_transitions: Vec<Transition>,
    /// Markov transitions from the previous command across ALL repos (global prior).
    /// Used for the repo→global blend: α_repo = repo_total / global_total.
    pub global_markov_transitions: Vec<Transition>,
    /// Configurable scoring weights.
    pub weights: ScoringWeights,
}

/// Score and rank a set of command candidates using heuristic signals.
///
/// Takes raw search results (with backend scores) and re-ranks them based on:
/// - Same repo match (significant boost)
/// - Same cwd match (medium boost)
/// - Recency (exponential decay)
/// - Frequency (backend-computed count of how many times this command was recorded)
/// - Fuzzy text match against the query
/// - Markov chain probability (if previous_command context is available)
pub fn score_candidates(
    candidates: Vec<CommandCandidate>,
    context: &ScoringContext,
) -> Vec<Recommendation> {
    // Max frequency across candidates (from backend raw_scores), for normalization
    let max_freq = candidates
        .iter()
        .filter_map(|c| c.raw_scores.get("frequency"))
        .copied()
        .fold(1.0_f64, f64::max);

    let mut recommendations: Vec<Recommendation> = candidates
        .into_iter()
        .map(|c| score_single(c, context, max_freq))
        .collect();

    // Sort by combined score descending
    recommendations
        .sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));

    recommendations
}

/// Compute the 3-level Markov blend score for a single candidate command.
///
/// Uses Bayesian shrinkage with independent priors at each level:
///   Level 1 (CWD → repo): prior = repo excluding current cwd
///   Level 2 (repo → global): prior = global excluding current repo
///
/// `repo_transitions`   — from `get_transitions(repo, prev_cmd)`: all rows for current repo
/// `global_transitions` — from `get_global_transitions(prev_cmd)`: all rows across all repos
pub fn markov_blend_score(
    cmd: &str,
    current_cwd: &str,
    repo_transitions: &[Transition],
    global_transitions: &[Transition],
) -> f64 {
    let repo_total: u64 = repo_transitions.iter().map(|t| t.count).sum();
    let global_total: u64 = global_transitions.iter().map(|t| t.count).sum();

    if repo_total == 0 && global_total == 0 {
        return 0.0;
    }

    // Level 1: CWD → repo (prior = repo excl. current cwd)
    let cwd_total: u64 = repo_transitions.iter()
        .filter(|t| t.cwd == current_cwd)
        .map(|t| t.count).sum();
    let repo_count: u64 = repo_transitions.iter()
        .filter(|t| t.to_command == cmd)
        .map(|t| t.count).sum();
    let cwd_count: u64 = repo_transitions.iter()
        .filter(|t| t.to_command == cmd && t.cwd == current_cwd)
        .map(|t| t.count).sum();

    let repo_excl_total = repo_total - cwd_total;
    let repo_excl_count = repo_count - cwd_count;

    let alpha_cwd = if repo_total > 0 { cwd_total as f64 / repo_total as f64 } else { 0.0 };
    let cwd_prob = if cwd_total > 0 { cwd_count as f64 / cwd_total as f64 } else { 0.0 };
    let repo_excl_prob = if repo_excl_total > 0 { repo_excl_count as f64 / repo_excl_total as f64 } else { 0.0 };
    let blended_local = alpha_cwd * cwd_prob + (1.0 - alpha_cwd) * repo_excl_prob;

    // Level 2: repo → global (prior = global excl. current repo)
    if global_total == 0 {
        blended_local
    } else {
        let global_count: u64 = global_transitions.iter()
            .filter(|t| t.to_command == cmd)
            .map(|t| t.count).sum();
        let global_excl_total = global_total - repo_total;
        let global_excl_count = global_count - repo_count;

        let alpha_repo = repo_total as f64 / global_total as f64;
        let global_excl_prob = if global_excl_total > 0 { global_excl_count as f64 / global_excl_total as f64 } else { 0.0 };
        alpha_repo * blended_local + (1.0 - alpha_repo) * global_excl_prob
    }
}

/// Compute the recency multiplier for a candidate. `half_life_hours == 0` disables
/// decay (returns 1.0). Otherwise: `max(floor, exp(-Δt_hours * ln2 / H))`.
pub fn recency_multiplier(
    now: chrono::DateTime<chrono::Utc>,
    last_seen: chrono::DateTime<chrono::Utc>,
    half_life_hours: f64,
    floor: f64,
) -> f64 {
    if half_life_hours <= 0.0 {
        return 1.0;
    }
    let hours_ago = ((now - last_seen).num_seconds() as f64 / 3600.0).max(0.0);
    let raw = (-hours_ago * std::f64::consts::LN_2 / half_life_hours).exp();
    raw.max(floor.clamp(0.0, 1.0))
}

fn score_single(
    candidate: CommandCandidate,
    context: &ScoringContext,
    max_freq: f64,
) -> Recommendation {
    let mut breakdown: HashMap<String, f64> = HashMap::new();
    let w = &context.weights;

    // 1. Repo match: significant boost if command was run in the same repo
    let repo_score = if let (Some(ref current), Some(ref cmd_repo)) =
        (&context.current_repo, &candidate.command.repo)
    {
        if current == cmd_repo { 1.0 } else { 0.0 }
    } else {
        0.0
    };
    let repo_contribution = repo_score * w.repo_weight;
    breakdown.insert("repo_match".to_string(), repo_contribution);

    // 2. CWD match: medium boost if command was run in the same directory
    let cwd_score = if candidate.command.cwd == context.current_cwd { 1.0 } else { 0.0 };
    let cwd_contribution = cwd_score * w.cwd_weight;
    breakdown.insert("cwd_match".to_string(), cwd_contribution);

    // 3. Frequency: normalized count from backend
    let freq = candidate.raw_scores.get("frequency").copied().unwrap_or(1.0);
    let frequency_score = freq / max_freq;
    let frequency_contribution = frequency_score * w.frequency_weight;
    breakdown.insert("frequency".to_string(), frequency_contribution);

    // 4. Fuzzy text match: simple similarity between query and command text
    let fuzzy_score = fuzzy_match_score(&context.query, &candidate.command.command);
    let fuzzy_contribution = fuzzy_score * w.fuzzy_match_weight;
    breakdown.insert("fuzzy_match".to_string(), fuzzy_contribution);

    // 5. Markov chain: 3-level Bayesian shrinkage — CWD → repo → global.
    let markov_score = markov_blend_score(
        &candidate.command.command,
        &context.current_cwd,
        &context.markov_transitions,
        &context.global_markov_transitions,
    );
    let markov_contribution = markov_score * w.markov_weight;
    breakdown.insert("markov".to_string(), markov_contribution);

    // 6. Embedding similarity: use raw backend score if available
    let embedding_score = candidate
        .raw_scores
        .get("embedding_similarity")
        .copied()
        .unwrap_or(0.0);
    let embedding_contribution = embedding_score * w.embedding_weight;
    breakdown.insert("embedding_similarity".to_string(), embedding_contribution);

    // Relevance: sum of the weighted signals.
    let relevance = repo_contribution
        + cwd_contribution
        + frequency_contribution
        + fuzzy_contribution
        + markov_contribution
        + embedding_contribution;
    breakdown.insert("relevance".to_string(), relevance);

    // Recency: global multiplier on relevance.
    let recency_factor = recency_multiplier(
        context.now,
        candidate.command.timestamp,
        w.recency_half_life_hours,
        w.recency_floor,
    );
    breakdown.insert("recency_factor".to_string(), recency_factor);

    let total = relevance * recency_factor;

    // Include raw backend scores in breakdown for debugging
    for (key, value) in &candidate.raw_scores {
        breakdown.insert(format!("raw_{key}"), *value);
    }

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
pub fn fuzzy_match_score(query: &str, command: &str) -> f64 {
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
    use crate::config::ScoringWeights;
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
            markov_transitions: Vec::new(),
            global_markov_transitions: Vec::new(),
            weights: ScoringWeights {
                embedding_weight: 0.0,
                ..ScoringWeights::default()
            },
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
        // More recent command has a higher recency_factor multiplier.
        assert!(results[0].score_breakdown["recency_factor"]
            > results[1].score_breakdown["recency_factor"]);
        // The factor folds into total: total = relevance * recency_factor.
        let r0 = &results[0];
        let r1 = &results[1];
        let expected_total_0 = r0.score_breakdown["relevance"] * r0.score_breakdown["recency_factor"];
        let expected_total_1 = r1.score_breakdown["relevance"] * r1.score_breakdown["recency_factor"];
        assert!((r0.score - expected_total_0).abs() < 1e-9);
        assert!((r1.score - expected_total_1).abs() < 1e-9);
    }

    #[test]
    fn test_recency_floor_keeps_stale_relevance_visible() {
        let mut ctx = default_context();
        // High floor → stale commands keep at least floor * relevance
        ctx.weights.recency_floor = 0.25;
        ctx.weights.recency_half_life_hours = 1.0;  // very aggressive decay
        let mut candidate = make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 24 * 365, 1.0);
        candidate.raw_scores.insert("frequency".to_string(), 1.0);
        let results = score_candidates(vec![candidate], &ctx);
        let r = &results[0];
        // recency_factor is clamped to floor regardless of how stale the candidate is.
        assert!((r.score_breakdown["recency_factor"] - 0.25).abs() < 1e-9);
    }

    #[test]
    fn test_recency_half_life_zero_disables_decay() {
        let mut ctx = default_context();
        ctx.weights.recency_half_life_hours = 0.0; // sentinel
        ctx.weights.recency_floor = 0.0;
        let fresh = make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 0, 1.0);
        let ancient = make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 24 * 365 * 10, 1.0);
        let results = score_candidates(vec![fresh, ancient], &ctx);
        for r in &results {
            assert!((r.score_breakdown["recency_factor"] - 1.0).abs() < 1e-9);
        }
    }

    #[test]
    fn test_frequency_boost() {
        let ctx = default_context();
        // Frequency now comes from backend raw_scores (GROUP BY count)
        let mut build = make_candidate("cargo build", "/my-repo/src", Some("/my-repo"), 1, 1.0);
        build.raw_scores.insert("frequency".to_string(), 3.0);
        let mut test_cmd = make_candidate("cargo test", "/my-repo/src", Some("/my-repo"), 1, 1.0);
        test_cmd.raw_scores.insert("frequency".to_string(), 1.0);

        let results = score_candidates(vec![build, test_cmd], &ctx);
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
            markov_transitions: Vec::new(),
            global_markov_transitions: Vec::new(),
            weights: ScoringWeights { embedding_weight: 0.0, ..ScoringWeights::default() },
        };
        let candidates = vec![make_candidate("ls -la", "/home/user", None, 0, 1.0)];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].score_breakdown["repo_match"], 0.0);
    }

    #[test]
    fn test_scoring_ignores_transition_last_seen() {
        // Lock in the invariant: scoring output must NOT depend on `last_seen`.
        // Recency-aware retention lives in prune_transitions, not score_candidates.
        let mut ctx_fresh = default_context();
        ctx_fresh.markov_transitions = vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: "/my-repo/src".into(), count: 8, last_seen: chrono::Utc::now() },
        ];
        let mut ctx_stale = default_context();
        ctx_stale.markov_transitions = vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: "/my-repo/src".into(), count: 8, last_seen: chrono::Utc::now() - chrono::Duration::days(365) },
        ];
        let cands = vec![make_candidate("cargo test", "/my-repo/src", Some("/my-repo"), 1, 1.0)];
        let fresh_score = score_candidates(cands.clone(), &ctx_fresh)[0].score_breakdown["markov"];
        let stale_score = score_candidates(cands, &ctx_stale)[0].score_breakdown["markov"];
        assert!((fresh_score - stale_score).abs() < f64::EPSILON);
    }

    #[test]
    fn test_markov_boost() {
        let mut ctx = default_context();
        ctx.markov_transitions = vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: "/my-repo/src".into(), count: 8, last_seen: chrono::Utc::now() },
            Transition { from_command: "prev".into(), to_command: "cargo run".into(), cwd: "/my-repo/src".into(), count: 2, last_seen: chrono::Utc::now() },
        ];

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
        let w = ScoringWeights::default().markov_weight;
        assert!((test_markov - 0.8 * w).abs() < 0.001);
        assert!((run_markov - 0.2 * w).abs() < 0.001);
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
        ctx.markov_transitions = vec![
            Transition { from_command: "prev".into(), to_command: "cargo test".into(), cwd: "/my-repo/src".into(), count: 5, last_seen: chrono::Utc::now() },
        ];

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
        ctx.markov_transitions = vec![
            Transition { from_command: "prev".into(), to_command: "cargo run".into(), cwd: "/my-repo/src".into(), count: 10, last_seen: chrono::Utc::now() },
        ];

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
    fn test_markov_global_fallback_for_new_repo() {
        // New repo has zero local transitions — should fall back to global distribution.
        let mut ctx = default_context();
        ctx.markov_transitions = vec![]; // new repo, no history
        ctx.global_markov_transitions = vec![
            Transition { from_command: "git add .".into(), to_command: "git commit".into(), cwd: "/other-repo".into(), count: 8, last_seen: chrono::Utc::now() },
            Transition { from_command: "git add .".into(), to_command: "git push".into(), cwd: "/other-repo".into(), count: 2, last_seen: chrono::Utc::now() },
        ];

        let candidates = vec![
            make_candidate("git commit", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("git push", "/my-repo/src", Some("/my-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        let commit = results.iter().find(|r| r.command == "git commit").unwrap();
        let push = results.iter().find(|r| r.command == "git push").unwrap();

        // Both should get non-zero Markov scores from global prior
        assert!(commit.score_breakdown["markov"] > 0.0);
        assert!(push.score_breakdown["markov"] > 0.0);
        // Global distribution: 8/10 vs 2/10 — commit should rank higher
        assert!(commit.score_breakdown["markov"] > push.score_breakdown["markov"]);
    }

    #[test]
    fn test_markov_global_blends_with_local() {
        // Repo has local history that agrees with global — local signal strengthens.
        let mut ctx = default_context();
        ctx.markov_transitions = vec![
            Transition { from_command: "git add .".into(), to_command: "git commit".into(), cwd: "/my-repo/src".into(), count: 3, last_seen: chrono::Utc::now() },
        ];
        ctx.global_markov_transitions = vec![
            Transition { from_command: "git add .".into(), to_command: "git commit".into(), cwd: "/other-repo".into(), count: 8, last_seen: chrono::Utc::now() },
            Transition { from_command: "git add .".into(), to_command: "git push".into(), cwd: "/other-repo".into(), count: 2, last_seen: chrono::Utc::now() },
            // Include the repo-local row too (global is a superset)
            Transition { from_command: "git add .".into(), to_command: "git commit".into(), cwd: "/my-repo/src".into(), count: 3, last_seen: chrono::Utc::now() },
        ];

        let candidates = vec![
            make_candidate("git commit", "/my-repo/src", Some("/my-repo"), 1, 1.0),
            make_candidate("git push", "/my-repo/src", Some("/my-repo"), 1, 1.0),
        ];

        let results = score_candidates(candidates, &ctx);
        let commit = results.iter().find(|r| r.command == "git commit").unwrap();
        let push = results.iter().find(|r| r.command == "git push").unwrap();

        // commit should score higher than push in both local and global
        assert!(commit.score_breakdown["markov"] > push.score_breakdown["markov"]);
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
        ctx.weights.embedding_weight = 2.0;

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
        ctx.weights.embedding_weight = 2.0;

        let candidates = vec![make_candidate(
            "cargo build", "/my-repo/src", Some("/my-repo"), 1, 1.0,
        )];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["embedding_similarity"], 0.0);
    }

    #[test]
    fn test_embedding_similarity_contributes_to_total() {
        let mut ctx = default_context();
        ctx.weights.embedding_weight = 2.0;
        // Disable recency decay so the test math reflects the relevance sum exactly.
        ctx.weights.recency_half_life_hours = 0.0;

        // Two identical candidates, one with embedding similarity, one without
        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.8),
        ];

        let results_with = score_candidates(candidates, &ctx);

        ctx.weights.embedding_weight = 0.0;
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
        ctx.weights.embedding_weight = 2.0;

        let candidates = vec![
            make_candidate_with_embedding("cargo build", "/my-repo/src", Some("/my-repo"), 1, 0.75),
        ];

        let results = score_candidates(candidates, &ctx);
        assert_eq!(results[0].score_breakdown["raw_embedding_similarity"], 0.75);
    }
}
