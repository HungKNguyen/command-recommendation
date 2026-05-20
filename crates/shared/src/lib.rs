#![recursion_limit = "512"]

pub mod config;
pub mod embedder;
pub mod import;
pub mod ipc;
pub mod mongodb_store;
pub mod scoring;
pub mod session;
pub mod sqlite_store;
pub mod storage;
pub mod types;

pub use config::{BackendChoice, Config, ConfigError, FeatureToggles, RetentionConfig, ScoringWeights};
pub use embedder::{Embedder, EmbedderError};
#[cfg(feature = "neural-embeddings")]
pub use embedder::{SentenceEmbedder, EMBEDDING_DIM};
pub use ipc::{
    CaptureCommand, IpcRequest, IpcResponse, PredictNext, PredictNextResponse, SearchRequest,
    SearchResponse, Status, StatusResponse,
};
pub use mongodb_store::MongoDbStore;
#[cfg(feature = "mongo-pipeline")]
pub use mongodb_store::{PipelineContext, PipelineScoredResult};
pub use scoring::{score_candidates, transitions_to_map, ScoringContext};
pub use session::{generate_session_id, validate_session_id, SessionError};
pub use sqlite_store::SqliteStore;
pub use storage::{HistoryStore, StorageError, Transition};
pub use types::{Command, CommandCandidate, Recommendation, SearchDebugInfo, SearchQuery};

pub use import::{
    build_dedup_set, detect_history_files, import_commands, parse_bash_history, parse_fish_history,
    parse_zsh_history, ImportResult, ShellType,
};
