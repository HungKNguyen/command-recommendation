use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file at {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config file at {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BackendChoice {
    #[default]
    Sqlite,
    Mongodb,
}

/// Configurable scoring weights for the recommendation engine.
/// Scoring weights for one interaction mode.
///
/// Recency is NOT a weighted signal — it is a global multiplier on the sum of
/// the other six signals:
///
/// ```text
/// relevance = repo*w_repo + cwd*w_cwd + freq*w_freq + fuzzy*w_fuzzy
///           + markov*w_markov + emb*w_emb
/// total     = relevance * max(recency_floor, exp(-Δt * ln2 / half_life))
/// ```
///
/// `recency_half_life_hours = 0` disables decay (multiplier is always 1.0).
/// `recency_floor` is the minimum multiplier so deep-history-but-strongly-
/// relevant commands don't fall to zero.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringWeights {
    pub repo_weight: f64,
    pub cwd_weight: f64,
    pub frequency_weight: f64,
    pub fuzzy_match_weight: f64,
    pub markov_weight: f64,
    pub embedding_weight: f64,
    /// Half-life of the recency multiplier in hours. 0 disables decay.
    pub recency_half_life_hours: f64,
    /// Floor for the recency multiplier in [0.0, 1.0]. Ancient commands keep
    /// at least `floor * relevance` of their score.
    pub recency_floor: f64,
    /// Number of candidates to fetch from the database before scoring.
    /// A larger pool gives the scoring engine more to work with but costs
    /// more retrieval time. Applied regardless of the requested result limit.
    pub candidate_pool_size: usize,
}

impl Default for ScoringWeights {
    /// Convenience baseline for tests/benches. Returns the `search_overlay`
    /// per-mode default — there is no separate "generic" set of weights.
    fn default() -> Self {
        default_search_overlay_weights()
    }
}

/// Partial override for a mode's `ScoringWeights`. Any field omitted in the
/// TOML subtable keeps the per-mode default — never a generic fallback.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialScoringWeights {
    repo_weight: Option<f64>,
    cwd_weight: Option<f64>,
    frequency_weight: Option<f64>,
    fuzzy_match_weight: Option<f64>,
    markov_weight: Option<f64>,
    embedding_weight: Option<f64>,
    recency_half_life_hours: Option<f64>,
    recency_floor: Option<f64>,
    candidate_pool_size: Option<usize>,
}

impl PartialScoringWeights {
    fn merge_into(self, mut base: ScoringWeights) -> ScoringWeights {
        if let Some(v) = self.repo_weight { base.repo_weight = v; }
        if let Some(v) = self.cwd_weight { base.cwd_weight = v; }
        if let Some(v) = self.frequency_weight { base.frequency_weight = v; }
        if let Some(v) = self.fuzzy_match_weight { base.fuzzy_match_weight = v; }
        if let Some(v) = self.markov_weight { base.markov_weight = v; }
        if let Some(v) = self.embedding_weight { base.embedding_weight = v; }
        if let Some(v) = self.recency_half_life_hours { base.recency_half_life_hours = v; }
        if let Some(v) = self.recency_floor { base.recency_floor = v; }
        if let Some(v) = self.candidate_pool_size { base.candidate_pool_size = v; }
        base
    }
}

fn de_search_overlay<'de, D: serde::Deserializer<'de>>(de: D) -> Result<ScoringWeights, D::Error> {
    Ok(PartialScoringWeights::deserialize(de)?.merge_into(default_search_overlay_weights()))
}
fn de_ghost_text<'de, D: serde::Deserializer<'de>>(de: D) -> Result<ScoringWeights, D::Error> {
    Ok(PartialScoringWeights::deserialize(de)?.merge_into(default_ghost_text_weights()))
}
fn de_predict_next<'de, D: serde::Deserializer<'de>>(de: D) -> Result<ScoringWeights, D::Error> {
    Ok(PartialScoringWeights::deserialize(de)?.merge_into(default_predict_next_weights()))
}

/// `[scoring]` config section: three independent weight profiles, one per
/// interaction mode. Each profile is a fully-specified `ScoringWeights`; there
/// is no inheritance between profiles. If a subtable is omitted entirely (or a
/// field within it is omitted), the per-mode default applies — there is no
/// generic per-field fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringConfig {
    #[serde(default = "default_search_overlay_weights", deserialize_with = "de_search_overlay")]
    pub search_overlay: ScoringWeights,
    #[serde(default = "default_ghost_text_weights", deserialize_with = "de_ghost_text")]
    pub ghost_text: ScoringWeights,
    #[serde(default = "default_predict_next_weights", deserialize_with = "de_predict_next")]
    pub predict_next: ScoringWeights,
}

impl Default for ScoringConfig {
    fn default() -> Self {
        Self {
            search_overlay: default_search_overlay_weights(),
            ghost_text: default_ghost_text_weights(),
            predict_next: default_predict_next_weights(),
        }
    }
}

impl ScoringConfig {
    /// Weights used for the search overlay (default Ctrl-G binding).
    pub fn search_overlay_weights(&self) -> &ScoringWeights { &self.search_overlay }
    /// Weights used for ghost text (inline prefix completion).
    pub fn ghost_text_weights(&self) -> &ScoringWeights { &self.ghost_text }
    /// Weights used for post-command predict-next.
    pub fn predict_next_weights(&self) -> &ScoringWeights { &self.predict_next }
}

fn default_search_overlay_weights() -> ScoringWeights {
    ScoringWeights {
        repo_weight: 1.0,
        cwd_weight: 1.0,
        frequency_weight: 1.0,
        fuzzy_match_weight: 4.0,
        markov_weight: 1.0,
        embedding_weight: 3.0,
        recency_half_life_hours: 720.0,  // 30 days — "what have I been doing"
        recency_floor: default_recency_floor(),
        candidate_pool_size: default_candidate_pool_size(),
    }
}

fn default_ghost_text_weights() -> ScoringWeights {
    ScoringWeights {
        repo_weight: 2.0,
        cwd_weight: 2.0,
        frequency_weight: 1.0,
        fuzzy_match_weight: 2.0,
        markov_weight: 1.5,
        embedding_weight: 0.0,
        recency_half_life_hours: 168.0,  // 1 week — sharper, what you're doing now
        recency_floor: default_recency_floor(),
        candidate_pool_size: default_candidate_pool_size(),
    }
}

fn default_predict_next_weights() -> ScoringWeights {
    ScoringWeights {
        repo_weight: 2.0,
        cwd_weight: 2.0,
        frequency_weight: 0.5,
        fuzzy_match_weight: 0.0,
        markov_weight: 4.0,
        embedding_weight: 0.0,
        recency_half_life_hours: 336.0,  // 2 weeks — adapts to workflow drift
        recency_floor: default_recency_floor(),
        candidate_pool_size: default_candidate_pool_size(),
    }
}

/// Data retention configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionConfig {
    /// Maximum number of stored commands. 0 = unlimited.
    #[serde(default = "default_max_commands")]
    pub max_commands: u64,
    /// Maximum age of stored commands in days. 0 = unlimited.
    #[serde(default = "default_max_age_days")]
    pub max_age_days: u64,
    /// How often (in hours) the daemon checks for pruning. 0 = disabled.
    #[serde(default = "default_prune_interval_hours")]
    pub prune_interval_hours: u64,
    /// Maximum number of unique Markov transitions retained. When exceeded, the
    /// weakest edges (by `count * exp(-Δt / search_overlay.recency_half_life_hours)`)
    /// are evicted on the next prune tick. 0 = unlimited.
    #[serde(default = "default_max_transitions")]
    pub max_transitions: u64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            max_commands: default_max_commands(),
            max_age_days: default_max_age_days(),
            prune_interval_hours: default_prune_interval_hours(),
            max_transitions: default_max_transitions(),
        }
    }
}

/// Feature toggles for shell plugin behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureToggles {
    /// Enable/disable the search overlay (default Ctrl-G binding).
    #[serde(default = "default_true")]
    pub enable_overlay: bool,
    /// Enable/disable post-command predictions.
    #[serde(default = "default_true")]
    pub enable_predictions: bool,
    /// Enable/disable ghost text (prefix suggestions as you type).
    #[serde(default = "default_true")]
    pub enable_ghost_text: bool,
}

impl Default for FeatureToggles {
    fn default() -> Self {
        Self {
            enable_overlay: true,
            enable_predictions: true,
            enable_ghost_text: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub backend: BackendChoice,

    #[serde(default = "default_sqlite_path")]
    pub sqlite_db_path: PathBuf,

    #[serde(default)]
    pub mongodb_connection_string: Option<String>,

    #[serde(default = "default_mongodb_database_name")]
    pub mongodb_database_name: String,

    #[serde(default = "default_socket_path")]
    pub socket_path: PathBuf,

    #[serde(default = "default_keybinding")]
    pub keybinding: String,

    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,

    #[serde(default)]
    pub scoring: ScoringConfig,

    #[serde(default)]
    pub retention: RetentionConfig,

    #[serde(default)]
    pub features: FeatureToggles,
}

fn config_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"))
        .join("command-rec")
}

fn default_sqlite_path() -> PathBuf {
    config_dir().join("history.db")
}

fn default_socket_path() -> PathBuf {
    config_dir().join("daemon.sock")
}

fn default_keybinding() -> String {
    "ctrl-g".to_string()
}

fn default_mongodb_database_name() -> String {
    "command_rec".to_string()
}

fn default_debounce_ms() -> u64 {
    100
}

fn default_recency_floor() -> f64 { 0.1 }
fn default_candidate_pool_size() -> usize { 200 }

fn default_max_commands() -> u64 { 50_000 }
fn default_max_age_days() -> u64 { 365 }
fn default_prune_interval_hours() -> u64 { 24 }
fn default_max_transitions() -> u64 { 50_000 }

fn default_true() -> bool { true }

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: BackendChoice::default(),
            sqlite_db_path: default_sqlite_path(),
            mongodb_connection_string: None,
            mongodb_database_name: default_mongodb_database_name(),
            socket_path: default_socket_path(),
            keybinding: default_keybinding(),
            debounce_ms: default_debounce_ms(),
            scoring: ScoringConfig::default(),
            retention: RetentionConfig::default(),
            features: FeatureToggles::default(),
        }
    }
}

impl Config {
    /// Default config file path: ~/.config/command-rec/config.toml
    pub fn default_path() -> PathBuf {
        config_dir().join("config.toml")
    }

    /// Load config from the default path, falling back to defaults if file is missing.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&Self::default_path())
    }

    /// Load config from a specific path. Returns defaults if the file does not exist.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            tracing::info!("Config file not found at {}, using defaults", path.display());
            return Ok(Self::default());
        }

        let content = std::fs::read_to_string(path).map_err(|e| ConfigError::ReadFile {
            path: path.to_path_buf(),
            source: e,
        })?;

        let config: Config =
            toml::from_str(&content).map_err(|e| ConfigError::Parse {
                path: path.to_path_buf(),
                source: e,
            })?;

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.backend, BackendChoice::Sqlite);
        assert!(config.sqlite_db_path.ends_with("history.db"));
        assert!(config.socket_path.ends_with("daemon.sock"));
        assert_eq!(config.keybinding, "ctrl-g");
        assert!(config.mongodb_connection_string.is_none());
        assert_eq!(config.debounce_ms, 100);
    }

    #[test]
    fn test_default_scoring_weights_matches_search_overlay() {
        // ScoringWeights::default() is a convenience alias for the
        // search_overlay per-mode default — there is no generic baseline.
        let w = ScoringWeights::default();
        let so = ScoringConfig::default().search_overlay;
        assert!((w.repo_weight - so.repo_weight).abs() < f64::EPSILON);
        assert!((w.markov_weight - so.markov_weight).abs() < f64::EPSILON);
        assert!((w.embedding_weight - so.embedding_weight).abs() < f64::EPSILON);
    }

    #[test]
    fn test_default_retention() {
        let r = RetentionConfig::default();
        assert_eq!(r.max_commands, 50_000);
        assert_eq!(r.max_age_days, 365);
        assert_eq!(r.prune_interval_hours, 24);
    }

    #[test]
    fn test_default_feature_toggles() {
        let f = FeatureToggles::default();
        assert!(f.enable_overlay);
        assert!(f.enable_predictions);
        assert!(f.enable_ghost_text);
    }

    #[test]
    fn test_load_missing_file_returns_defaults() {
        let config = Config::load_from(Path::new("/tmp/nonexistent-command-rec-config.toml"))
            .expect("should return defaults");
        assert_eq!(config.backend, BackendChoice::Sqlite);
    }

    #[test]
    fn test_parse_toml_sqlite() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
backend = "sqlite"
sqlite_db_path = "/tmp/test.db"
socket_path = "/tmp/test.sock"
keybinding = "ctrl-r"
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert_eq!(config.backend, BackendChoice::Sqlite);
        assert_eq!(config.sqlite_db_path, PathBuf::from("/tmp/test.db"));
        assert_eq!(config.socket_path, PathBuf::from("/tmp/test.sock"));
        assert_eq!(config.keybinding, "ctrl-r");
    }

    #[test]
    fn test_parse_toml_mongodb() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
backend = "mongodb"
mongodb_connection_string = "mongodb+srv://user:pass@cluster.example.com/db"
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert_eq!(config.backend, BackendChoice::Mongodb);
        assert_eq!(
            config.mongodb_connection_string.as_deref(),
            Some("mongodb+srv://user:pass@cluster.example.com/db")
        );
    }

    #[test]
    fn test_parse_toml_scoring_weights() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[scoring.search_overlay]
repo_weight = 5.0
embedding_weight = 0.0
fuzzy_match_weight = 10.0
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        let so = &config.scoring.search_overlay;
        assert!((so.repo_weight - 5.0).abs() < f64::EPSILON);
        assert!((so.embedding_weight - 0.0).abs() < f64::EPSILON);
        assert!((so.fuzzy_match_weight - 10.0).abs() < f64::EPSILON);
        // Unset fields fall back to the search_overlay per-mode default (1.0).
        assert!((so.cwd_weight - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_parse_toml_retention() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[retention]
max_commands = 1000
max_age_days = 30
prune_interval_hours = 6
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert_eq!(config.retention.max_commands, 1000);
        assert_eq!(config.retention.max_age_days, 30);
        assert_eq!(config.retention.prune_interval_hours, 6);
    }

    #[test]
    fn test_parse_toml_features() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[features]
enable_overlay = true
enable_predictions = false
enable_ghost_text = false
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert!(config.features.enable_overlay);
        assert!(!config.features.enable_predictions);
        assert!(!config.features.enable_ghost_text);
    }

    #[test]
    fn test_default_mongodb_database_name() {
        let config = Config::default();
        assert_eq!(config.mongodb_database_name, "command_rec");
    }

    #[test]
    fn test_parse_toml_mongodb_database_name() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
backend = "mongodb"
mongodb_connection_string = "mongodb://localhost:27017"
mongodb_database_name = "my_custom_db"
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert_eq!(config.mongodb_database_name, "my_custom_db");
    }

    #[test]
    fn test_parse_invalid_toml() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "backend = 999").unwrap();

        let err = Config::load_from(f.path()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("failed to parse config file"));
    }

    #[test]
    fn test_scoring_config_independent_profiles() {
        // Setting one profile must NOT affect the others. No inheritance.
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[scoring.ghost_text]
markov_weight = 0.5
fuzzy_match_weight = 9.0
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();

        // ghost_text reflects the values we set; missing fields fall back to
        // the ghost_text per-mode default (repo=2.0), not a generic baseline.
        let ghost = config.scoring.ghost_text_weights();
        assert!((ghost.markov_weight - 0.5).abs() < f64::EPSILON);
        assert!((ghost.fuzzy_match_weight - 9.0).abs() < f64::EPSILON);
        assert!((ghost.repo_weight - 2.0).abs() < f64::EPSILON);

        // search_overlay and predict_next are untouched — they use their per-mode defaults.
        let so = config.scoring.search_overlay_weights();
        assert!((so.markov_weight - 1.0).abs() < f64::EPSILON);
        assert!((so.fuzzy_match_weight - 4.0).abs() < f64::EPSILON);

        let pn = config.scoring.predict_next_weights();
        assert!((pn.markov_weight - 4.0).abs() < f64::EPSILON);
        assert!((pn.fuzzy_match_weight - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_scoring_config_defaults_when_subtables_omitted() {
        // No [scoring.*] subtables — each profile uses its per-mode default.
        let config = Config::default();
        let so = config.scoring.search_overlay_weights();
        let ghost = config.scoring.ghost_text_weights();
        let pn = config.scoring.predict_next_weights();
        assert!((so.markov_weight - 1.0).abs() < f64::EPSILON);
        assert!((so.recency_half_life_hours - 720.0).abs() < f64::EPSILON);
        assert!((ghost.markov_weight - 1.5).abs() < f64::EPSILON);
        assert!((ghost.recency_half_life_hours - 168.0).abs() < f64::EPSILON);
        assert!((pn.markov_weight - 4.0).abs() < f64::EPSILON);
        assert!((pn.fuzzy_match_weight - 0.0).abs() < f64::EPSILON);
        assert!((pn.recency_half_life_hours - 336.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_full_config_toml() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
backend = "sqlite"
keybinding = "ctrl-g"
debounce_ms = 200

[scoring.search_overlay]
repo_weight = 1.0
cwd_weight = 1.0
frequency_weight = 1.0
fuzzy_match_weight = 1.0
markov_weight = 1.0
embedding_weight = 1.0
recency_half_life_hours = 720.0
recency_floor = 0.1

[retention]
max_commands = 10000
max_age_days = 90
prune_interval_hours = 12

[features]
enable_overlay = true
enable_predictions = true
enable_ghost_text = false
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert_eq!(config.debounce_ms, 200);
        assert!((config.scoring.search_overlay.repo_weight - 1.0).abs() < f64::EPSILON);
        assert_eq!(config.retention.max_commands, 10000);
        assert!(!config.features.enable_ghost_text);
    }
}
