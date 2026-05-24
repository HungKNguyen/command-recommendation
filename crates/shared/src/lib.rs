#![recursion_limit = "512"]

pub mod config;
pub mod embedder;
pub mod import;
pub mod import_sqlite;
pub mod ipc;
pub mod scoring;
pub mod session;
pub mod storage;
pub mod types;

pub use config::{
    BackendChoice, Config, ConfigError, FeatureToggles, RetentionConfig, ScoringConfig,
    ScoringWeights,
};
pub use embedder::{Embedder, EmbedderError};
#[cfg(feature = "neural-embeddings")]
pub use embedder::{SentenceEmbedder, EMBEDDING_DIM};
pub use ipc::{
    DeleteCommand, DeleteCommandResponse, IpcRequest, IpcResponse, PredictNext,
    PredictNextResponse, SearchResponse, Status, StatusResponse,
};
pub use storage::mongodb::MongoDbStore;
#[cfg(feature = "mongo-pipeline")]
pub use scoring::pipeline::{PipelineContext, PipelineScoredResult};
pub use scoring::{markov_blend_score, score_candidates, ScoringContext};
pub use session::{generate_session_id, validate_session_id, SessionError};
pub use storage::sqlite::SqliteStore;
pub use storage::{DeleteOutcome, HistoryStore, StorageError, Transition};
pub use types::{Command, CommandCandidate, Recommendation, SearchDebugInfo, SearchQuery};

pub use import::{
    build_dedup_set, detect_history_files, import_commands, parse_bash_history, parse_fish_history,
    parse_zsh_history, ImportResult, ShellType,
};
pub use import_sqlite::{import_from_sqlite, SqliteImportResult};
