//! Daemon runtime — socket server, connection handling, background tasks.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use command_rec_shared::{BackendChoice, Config, IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::signal;
use tracing_subscriber::EnvFilter;

use crate::handler::{self, SessionTracker};

/// Start the daemon in a new tokio runtime (called from the `Start` CLI subcommand).
pub fn run_daemon(config: Config) {
    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    rt.block_on(async_daemon(config));
}

async fn async_daemon(config: Config) {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    tracing::info!(?config, "Starting daemon");

    let socket_path = &config.socket_path;

    // Initialize embedder before anything else (model load takes 1-3s)
    #[cfg(feature = "neural-embeddings")]
    let embedder: Option<std::sync::Arc<dyn command_rec_shared::Embedder>> = {
        tracing::info!("Initializing neural sentence embedder...");
        match command_rec_shared::SentenceEmbedder::new() {
            Ok(e) => {
                tracing::info!("Neural embedder ready (384-dim)");
                Some(std::sync::Arc::new(e))
            }
            Err(e) => {
                tracing::warn!("Failed to initialize neural embedder, running without embeddings: {e}");
                None
            }
        }
    };
    #[cfg(not(feature = "neural-embeddings"))]
    let embedder: Option<std::sync::Arc<dyn command_rec_shared::Embedder>> = None;

    // Create the backend store
    let store: Arc<dyn command_rec_shared::HistoryStore> = match config.backend {
        BackendChoice::Sqlite => {
            match command_rec_shared::SqliteStore::open(&config.sqlite_db_path, embedder.clone()) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    tracing::error!("Failed to open SQLite store: {e}");
                    return;
                }
            }
        }
        BackendChoice::Mongodb => {
            let conn_str = config
                .mongodb_connection_string
                .as_deref()
                .unwrap_or("mongodb://localhost:27017");
            match command_rec_shared::MongoDbStore::connect(
                conn_str,
                &config.mongodb_database_name,
                embedder.clone(),
            )
            .await
            {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    tracing::error!("Failed to connect to MongoDB: {e}");
                    return;
                }
            }
        }
    };
    let backend_name = match config.backend {
        BackendChoice::Sqlite => "sqlite".to_string(),
        BackendChoice::Mongodb => "mongodb".to_string(),
    };
    let session_tracker: SessionTracker = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    // Bind socket only after embedder + store are ready
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::error!("Failed to create socket directory: {e}");
            return;
        }
    }
    let listener = match UnixListener::bind(socket_path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(
                "Failed to bind UNIX socket at {}: {e}",
                socket_path.display()
            );
            return;
        }
    };
    // Restrict socket to owner-only so other local users cannot connect.
    if let Err(e) = std::fs::set_permissions(
        socket_path,
        std::fs::Permissions::from_mode(0o600),
    ) {
        tracing::warn!("Failed to set socket permissions: {e}");
    }
    tracing::info!("Listening on {}", socket_path.display());

    // Spawn background prune task if retention is configured
    let retention = config.retention.clone();
    let half_life_hours = config.scoring.search_overlay.recency_half_life_hours;
    let recency_floor = config.scoring.search_overlay.recency_floor;
    if retention.prune_interval_hours > 0
        && (retention.max_commands > 0
            || retention.max_age_days > 0
            || retention.max_transitions > 0)
    {
        let prune_store = store.clone();
        tokio::spawn(async move {
            let run_once = |label: &'static str| {
                let store = prune_store.clone();
                let retention = retention.clone();
                async move {
                    match store
                        .prune_commands(retention.max_commands, retention.max_age_days)
                        .await
                    {
                        Ok(0) => {}
                        Ok(n) => tracing::info!("{label} prune: removed {n} old commands"),
                        Err(e) => tracing::warn!("{label} prune (commands) failed: {e}"),
                    }
                    match store
                        .prune_transitions(retention.max_transitions, half_life_hours, recency_floor)
                        .await
                    {
                        Ok(0) => {}
                        Ok(n) => tracing::info!("{label} prune: evicted {n} cold transitions"),
                        Err(e) => tracing::warn!("{label} prune (transitions) failed: {e}"),
                    }
                }
            };

            run_once("Startup").await;

            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                retention.prune_interval_hours * 3600,
            ));
            interval.tick().await; // skip the immediate first tick (already ran above)
            loop {
                interval.tick().await;
                run_once("Periodic").await;
            }
        });
    }

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _addr)) => {
                        let store = store.clone();
                        let backend_name = backend_name.clone();
                        let session_tracker = session_tracker.clone();
                        let scoring = config.scoring.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, store, &backend_name, session_tracker, scoring).await;
                        });
                    }
                    Err(e) => {
                        tracing::error!("Failed to accept connection: {e}");
                    }
                }
            }
            _ = shutdown_signal() => {
                tracing::info!("Shutdown signal received, cleaning up");
                break;
            }
        }
    }

    // Graceful shutdown: remove socket file
    let _ = std::fs::remove_file(socket_path);
    // Remove PID file
    let pid_path = crate::pid_file_path(&config);
    crate::remove_pid(&pid_path);
    tracing::info!("Daemon shut down gracefully");
}

async fn shutdown_signal() {
    let ctrl_c = signal::ctrl_c();
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");

    tokio::select! {
        _ = ctrl_c => {}
        _ = sigterm.recv() => {}
    }
}

pub(crate) async fn handle_connection(
    stream: tokio::net::UnixStream,
    store: Arc<dyn command_rec_shared::HistoryStore>,
    backend_name: &str,
    session_tracker: SessionTracker,
    scoring: command_rec_shared::ScoringConfig,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            buf_reader.read_line(&mut line),
        )
        .await
        {
            Ok(Ok(0)) => break,
            Ok(Ok(_)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<IpcRequest>(trimmed) {
                    Ok(request) => {
                        handler::process_request(
                            request,
                            &store,
                            backend_name,
                            &session_tracker,
                            &scoring,
                        )
                        .await
                    }
                    Err(e) => IpcResponse::Error {
                        message: format!("malformed request: {e}"),
                    },
                };

                let mut resp_json = match serde_json::to_string(&response) {
                    Ok(j) => j,
                    Err(e) => {
                        tracing::error!("Failed to serialize response: {e}");
                        break;
                    }
                };
                resp_json.push('\n');

                if writer.write_all(resp_json.as_bytes()).await.is_err() {
                    break;
                }
            }
            Ok(Err(e)) => {
                tracing::debug!("Connection read error: {e}");
                break;
            }
            Err(_) => {
                tracing::debug!("Connection timed out after 30s of inactivity");
                break;
            }
        }
    }
}
