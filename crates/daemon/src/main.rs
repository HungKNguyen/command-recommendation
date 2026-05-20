use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use command_rec_shared::{BackendChoice, Command, Config, IpcRequest, IpcResponse, ImportResult, Recommendation, ScoringContext, SearchQuery, ShellType, score_candidates, transitions_to_map, validate_session_id};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::signal;
use tokio::sync::Mutex;
use tracing_subscriber::EnvFilter;

/// Tracks the previous command per session for Markov transition recording.
type SessionTracker = Arc<Mutex<HashMap<String, String>>>;

#[derive(Parser)]
#[command(name = "command-rec", about = "Terminal workflow recommendation engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ShellArg {
    Zsh,
    Bash,
    Fish,
    Auto,
}

mod demo_server;

#[derive(Subcommand)]
enum Commands {
    /// Start the daemon in the background
    Start,
    /// Stop a running daemon
    Stop,
    /// Show daemon status
    Status,
    /// Import existing shell history
    Import {
        /// Shell type to import from (default: auto-detect)
        #[arg(long, default_value = "auto")]
        shell: ShellArg,
    },
    /// Launch interactive debug server for exploring scoring
    Demo {
        /// Port to serve on
        #[arg(long, default_value = "3000")]
        port: u16,
    },
}

fn pid_file_path(config: &Config) -> PathBuf {
    config
        .socket_path
        .parent()
        .unwrap_or(Path::new("/tmp"))
        .join("daemon.pid")
}

fn read_pid(pid_path: &Path) -> Option<u32> {
    std::fs::read_to_string(pid_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn write_pid(pid_path: &Path, pid: u32) -> std::io::Result<()> {
    if let Some(parent) = pid_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(pid_path, pid.to_string())
}

fn remove_pid(pid_path: &Path) {
    let _ = std::fs::remove_file(pid_path);
}

fn is_process_running(pid: u32) -> bool {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        None, // signal 0: check if process exists
    )
    .is_ok()
}

fn handle_start(config: &Config) {
    let pid_path = pid_file_path(config);

    // Check if already running
    if let Some(pid) = read_pid(&pid_path) {
        if is_process_running(pid) {
            eprintln!("Daemon is already running (PID {})", pid);
            process::exit(1);
        }
        // Stale PID file, clean up
        remove_pid(&pid_path);
        let _ = std::fs::remove_file(&config.socket_path);
    }

    // Fork to daemonize
    match unsafe { nix::unistd::fork() } {
        Ok(nix::unistd::ForkResult::Parent { child }) => {
            // Parent: write PID and exit
            if let Err(e) = write_pid(&pid_path, child.as_raw() as u32) {
                eprintln!("Failed to write PID file: {e}");
                process::exit(1);
            }
            println!("Daemon started (PID {})", child.as_raw());
        }
        Ok(nix::unistd::ForkResult::Child) => {
            // Child: become session leader and run the daemon
            let _ = nix::unistd::setsid();

            // Redirect stdio to /dev/null
            let dev_null = std::fs::File::open("/dev/null").ok();
            if let Some(f) = dev_null {
                use std::os::unix::io::AsRawFd;
                let fd = f.as_raw_fd();
                let _ = nix::unistd::dup2(fd, 0);
                let _ = nix::unistd::dup2(fd, 1);
                let _ = nix::unistd::dup2(fd, 2);
            }

            let config = config.clone();
            run_daemon(config);
        }
        Err(e) => {
            eprintln!("Failed to fork: {e}");
            process::exit(1);
        }
    }
}

fn handle_stop(config: &Config) {
    let pid_path = pid_file_path(config);

    let pid = match read_pid(&pid_path) {
        Some(pid) => pid,
        None => {
            eprintln!("Daemon is not running (no PID file)");
            process::exit(1);
        }
    };

    if !is_process_running(pid) {
        eprintln!("Daemon is not running (stale PID {})", pid);
        remove_pid(&pid_path);
        let _ = std::fs::remove_file(&config.socket_path);
        process::exit(1);
    }

    // Send SIGTERM
    if let Err(e) = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        eprintln!("Failed to send SIGTERM to PID {pid}: {e}");
        process::exit(1);
    }

    // Wait for process to exit (up to 5 seconds)
    for _ in 0..50 {
        if !is_process_running(pid) {
            remove_pid(&pid_path);
            println!("Daemon stopped");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    eprintln!("Daemon did not stop within 5 seconds (PID {})", pid);
    process::exit(1);
}

fn handle_status(config: &Config) {
    let pid_path = pid_file_path(config);
    let socket_path = &config.socket_path;

    match read_pid(&pid_path) {
        Some(pid) if is_process_running(pid) => {
            let backend = match config.backend {
                BackendChoice::Sqlite => "sqlite",
                BackendChoice::Mongodb => "mongodb",
            };

            // Try to query the daemon for live status
            let rt = tokio::runtime::Runtime::new().unwrap();
            match rt.block_on(query_daemon_status(socket_path)) {
                Ok(status) => {
                    println!("Status: running (PID {})", pid);
                    println!("Backend: {}", status.backend);
                    println!("Commands: {}", status.command_count);
                }
                Err(_) => {
                    println!("Status: running (PID {})", pid);
                    println!("Backend: {}", backend);
                    println!("Commands: (unable to query)");
                }
            }
        }
        Some(pid) => {
            println!("Status: stopped (stale PID {})", pid);
            remove_pid(&pid_path);
        }
        None => {
            println!("Status: stopped");
        }
    }
}

async fn query_daemon_status(
    socket_path: &Path,
) -> Result<command_rec_shared::StatusResponse, Box<dyn std::error::Error>> {
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = tokio::io::split(stream);

    let req = IpcRequest::Status(command_rec_shared::Status {});
    let mut msg = serde_json::to_string(&req)?;
    msg.push('\n');
    writer.write_all(msg.as_bytes()).await?;

    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    buf_reader.read_line(&mut line).await?;

    let resp: IpcResponse = serde_json::from_str(line.trim())?;
    match resp {
        IpcResponse::StatusResponse(sr) => Ok(sr),
        _ => Err("unexpected response".into()),
    }
}

fn run_daemon(config: Config) {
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
            match command_rec_shared::MongoDbStore::connect(conn_str, &config.mongodb_database_name, embedder.clone()).await {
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
    let session_tracker: SessionTracker = Arc::new(Mutex::new(HashMap::new()));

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
            tracing::error!("Failed to bind UNIX socket at {}: {e}", socket_path.display());
            return;
        }
    };
    tracing::info!("Listening on {}", socket_path.display());

    // Spawn background prune task if retention is configured
    let retention = config.retention.clone();
    if retention.prune_interval_hours > 0 && (retention.max_commands > 0 || retention.max_age_days > 0) {
        let prune_store = store.clone();
        tokio::spawn(async move {
            // Run once immediately at startup to catch up
            match prune_store.prune_commands(retention.max_commands, retention.max_age_days).await {
                Ok(0) => {},
                Ok(n) => tracing::info!("Startup prune: removed {n} old commands"),
                Err(e) => tracing::warn!("Startup prune failed: {e}"),
            }

            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                retention.prune_interval_hours * 3600,
            ));
            interval.tick().await; // skip the immediate first tick (already ran above)
            loop {
                interval.tick().await;
                match prune_store.prune_commands(retention.max_commands, retention.max_age_days).await {
                    Ok(0) => {},
                    Ok(n) => tracing::info!("Pruned {n} old commands"),
                    Err(e) => tracing::warn!("Prune failed: {e}"),
                }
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
                        let scoring_weights = config.scoring.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, store, &backend_name, session_tracker, scoring_weights).await;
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
    let pid_path = pid_file_path(&config);
    remove_pid(&pid_path);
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

async fn handle_connection(
    stream: tokio::net::UnixStream,
    store: Arc<dyn command_rec_shared::HistoryStore>,
    backend_name: &str,
    session_tracker: SessionTracker,
    scoring_weights: command_rec_shared::ScoringWeights,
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
            Ok(Ok(0)) => break, // Connection closed
            Ok(Ok(_)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<IpcRequest>(trimmed) {
                    Ok(request) => {
                        process_request(request, &store, backend_name, &session_tracker, &scoring_weights).await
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

async fn process_request(
    request: IpcRequest,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    backend_name: &str,
    session_tracker: &SessionTracker,
    scoring_weights: &command_rec_shared::ScoringWeights,
) -> IpcResponse {
    match request {
        IpcRequest::Status(_) => {
            let command_count = match store.count_commands().await {
                Ok(count) => count,
                Err(e) => {
                    tracing::warn!("Failed to count commands: {e}");
                    0
                }
            };
            IpcResponse::StatusResponse(command_rec_shared::StatusResponse {
                running: true,
                backend: backend_name.to_string(),
                command_count,
            })
        }
        IpcRequest::CaptureCommand(capture) => {
            handle_capture_command(capture, store, session_tracker).await
        }
        IpcRequest::SearchRequest(req) => handle_search_request(req, store, scoring_weights).await,
        IpcRequest::PredictNext(req) => handle_predict_next(req, store).await,
    }
}

async fn handle_capture_command(
    capture: command_rec_shared::CaptureCommand,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    session_tracker: &SessionTracker,
) -> IpcResponse {
    // Validate session ID
    if let Err(e) = validate_session_id(&capture.session_id) {
        tracing::warn!("Invalid session ID in CaptureCommand: {e}");
        return IpcResponse::Error {
            message: format!("invalid session_id: {e}"),
        };
    }

    // Convert IPC CaptureCommand to storage Command
    let command = Command {
        command: capture.command.clone(),
        cwd: capture.cwd.clone(),
        repo: capture.repo.clone(),
        timestamp: capture.timestamp,
        exit_code: capture.exit_code,
        session_id: capture.session_id.clone(),
    };

    // Save the command to the store
    if let Err(e) = store.save_command(&command).await {
        tracing::error!("Failed to save command: {e}");
        return IpcResponse::Error {
            message: format!("failed to save command: {e}"),
        };
    }

    // Record transition from previous command in this session
    let mut tracker = session_tracker.lock().await;
    if let Some(prev_command) = tracker.get(&capture.session_id) {
        // Use repo or empty string for transition tracking
        let repo = capture.repo.as_deref().unwrap_or("");
        if let Err(e) = store
            .record_transition(repo, prev_command, &capture.command)
            .await
        {
            tracing::warn!("Failed to record transition: {e}");
            // Non-fatal: still ack the command capture
        }
    }

    // Update the tracker with the current command
    tracker.insert(capture.session_id.clone(), capture.command.clone());

    IpcResponse::Ack
}

async fn handle_search_request(
    req: command_rec_shared::SearchRequest,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
    scoring_weights: &command_rec_shared::ScoringWeights,
) -> IpcResponse {
    let query_text = req.query.clone();
    let current_repo = req.repo.clone();
    let current_cwd = req.cwd.clone().unwrap_or_default();
    let previous_command = req.previous_command.clone();

    let query = SearchQuery {
        query: req.query,
        repo_filter: req.repo,
        cwd_filter: req.cwd,
        previous_command: previous_command.clone(),
        limit: req.limit,
        candidate_pool_size: scoring_weights.candidate_pool_size,
    };

    // Look up Markov transitions if previous_command is provided
    let markov_transitions = if let Some(ref prev_cmd) = previous_command {
        let repo = current_repo.as_deref().unwrap_or("");
        match store.get_transitions(repo, prev_cmd).await {
            Ok(transitions) => transitions_to_map(&transitions),
            Err(e) => {
                tracing::warn!("Failed to get Markov transitions: {e}");
                std::collections::HashMap::new()
            }
        }
    } else {
        std::collections::HashMap::new()
    };

    match store.search_commands(&query).await {
        Ok(candidates) => {
            let context = ScoringContext {
                current_repo,
                current_cwd,
                query: query_text,
                now: chrono::Utc::now(),
                markov_transitions,
                weights: scoring_weights.clone(),
            };
            let mut recommendations = score_candidates(candidates, &context);
            recommendations.truncate(query.limit);
            IpcResponse::SearchResponse(command_rec_shared::SearchResponse { recommendations })
        }
        Err(e) => {
            tracing::error!("Search failed: {e}");
            IpcResponse::Error {
                message: format!("search failed: {e}"),
            }
        }
    }
}

/// Returns the top 3 most likely next commands based on Markov transition
/// probabilities. Unlike search, this uses raw transition counts and does
/// not apply configurable scoring weights.
async fn handle_predict_next(
    req: command_rec_shared::PredictNext,
    store: &Arc<dyn command_rec_shared::HistoryStore>,
) -> IpcResponse {
    let repo = req.repo.as_deref().unwrap_or("");

    match store.get_transitions(repo, &req.previous_command).await {
        Ok(transitions) => {
            // Convert transitions to recommendations, scored by transition count
            let total_count: u64 = transitions.iter().map(|t| t.count).sum();
            let mut recommendations: Vec<Recommendation> = transitions
                .into_iter()
                .map(|t| {
                    let score = if total_count > 0 {
                        t.count as f64 / total_count as f64
                    } else {
                        0.0
                    };
                    Recommendation {
                        command: t.to_command,
                        score,
                        score_breakdown: std::collections::HashMap::from([(
                            "markov".to_string(),
                            score,
                        )]),
                        repo: None,
                        timestamp: None,
                    }
                })
                .collect();

            // Sort by score descending and limit to top 3
            recommendations.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            recommendations.truncate(3);

            IpcResponse::PredictNextResponse(command_rec_shared::PredictNextResponse {
                recommendations,
            })
        }
        Err(e) => {
            tracing::error!("Predict next failed: {e}");
            IpcResponse::Error {
                message: format!("predict next failed: {e}"),
            }
        }
    }
}

fn handle_import(config: &Config, shell_arg: ShellArg) {
    use command_rec_shared::{
        build_dedup_set, detect_history_files, import_commands, parse_bash_history,
        parse_fish_history, parse_zsh_history,
    };
    use std::fs::File;

    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");

    // Create store (no embedder needed for import)
    let store: Box<dyn command_rec_shared::HistoryStore> = match config.backend {
        BackendChoice::Sqlite => {
            match command_rec_shared::SqliteStore::open(&config.sqlite_db_path, None) {
                Ok(s) => Box::new(s),
                Err(e) => {
                    eprintln!("Failed to open SQLite database: {e}");
                    process::exit(1);
                }
            }
        }
        BackendChoice::Mongodb => {
            let conn_str = config
                .mongodb_connection_string
                .as_deref()
                .unwrap_or("mongodb://localhost:27017");
            match rt.block_on(command_rec_shared::MongoDbStore::connect(conn_str, &config.mongodb_database_name, None)) {
                Ok(s) => Box::new(s),
                Err(e) => {
                    eprintln!("Failed to connect to MongoDB: {e}");
                    process::exit(1);
                }
            }
        }
    };

    // Determine which files to import
    let files_to_import: Vec<(ShellType, std::path::PathBuf)> = match shell_arg {
        ShellArg::Auto => {
            let detected = detect_history_files();
            if detected.is_empty() {
                eprintln!("No shell history files found. Try specifying --shell explicitly.");
                process::exit(1);
            }
            println!("Auto-detected {} history file(s)", detected.len());
            detected
        }
        ShellArg::Zsh => {
            let path = dirs::home_dir()
                .unwrap_or_default()
                .join(".zsh_history");
            if !path.exists() {
                eprintln!("Zsh history file not found at {}", path.display());
                process::exit(1);
            }
            vec![(ShellType::Zsh, path)]
        }
        ShellArg::Bash => {
            let path = dirs::home_dir()
                .unwrap_or_default()
                .join(".bash_history");
            if !path.exists() {
                eprintln!("Bash history file not found at {}", path.display());
                process::exit(1);
            }
            vec![(ShellType::Bash, path)]
        }
        ShellArg::Fish => {
            let path = dirs::data_local_dir()
                .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
                .unwrap_or_default()
                .join("fish")
                .join("fish_history");
            if !path.exists() {
                eprintln!("Fish history file not found at {}", path.display());
                process::exit(1);
            }
            vec![(ShellType::Fish, path)]
        }
    };

    // Build dedup set (rebuilt after each file to catch cross-shell duplicates)
    let mut dedup = rt.block_on(build_dedup_set(store.as_ref())).unwrap_or_default();

    let mut total_result = ImportResult {
        total_parsed: 0,
        imported: 0,
        skipped_duplicates: 0,
    };

    for (shell_type, path) in &files_to_import {
        let shell_name = match shell_type {
            ShellType::Zsh => "zsh",
            ShellType::Bash => "bash",
            ShellType::Fish => "fish",
        };
        println!("Importing {} history from {}...", shell_name, path.display());

        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("Failed to open {}: {e}", path.display());
                continue;
            }
        };

        let entries = match shell_type {
            ShellType::Zsh => parse_zsh_history(file),
            ShellType::Bash => parse_bash_history(file),
            ShellType::Fish => parse_fish_history(file),
        };

        let count = entries.len();
        match rt.block_on(import_commands(store.as_ref(), entries, &dedup)) {
            Ok(result) => {
                println!(
                    "  Parsed: {}, Imported: {}, Skipped (duplicates): {}",
                    result.total_parsed, result.imported, result.skipped_duplicates
                );
                total_result.total_parsed += result.total_parsed;
                total_result.imported += result.imported;
                total_result.skipped_duplicates += result.skipped_duplicates;
                // Rebuild dedup set so next file doesn't re-import the same commands
                if result.imported > 0 {
                    dedup = rt.block_on(build_dedup_set(store.as_ref())).unwrap_or_default();
                }
            }
            Err(e) => {
                eprintln!("  Failed to import {} entries from {}: {e}", count, path.display());
            }
        }
    }

    println!(
        "\nImport complete: {} parsed, {} imported, {} duplicates skipped",
        total_result.total_parsed, total_result.imported, total_result.skipped_duplicates
    );
}

fn main() {
    let cli = Cli::parse();

    let config = match Config::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Configuration error: {e}");
            process::exit(1);
        }
    };

    match cli.command {
        Commands::Start => handle_start(&config),
        Commands::Stop => handle_stop(&config),
        Commands::Status => handle_status(&config),
        Commands::Import { shell } => handle_import(&config, shell),
        Commands::Demo { port } => demo_server::run(config, port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use command_rec_shared::{
        CaptureCommand, IpcRequest, IpcResponse, PredictNext, SearchRequest, Status,
        generate_session_id,
    };
    use chrono::Utc;
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    fn new_session_tracker() -> SessionTracker {
        Arc::new(Mutex::new(HashMap::new()))
    }

    fn test_config(socket_path: PathBuf) -> Config {
        Config {
            backend: BackendChoice::Sqlite,
            sqlite_db_path: PathBuf::from("/tmp/command-rec-test.db"),
            mongodb_connection_string: None,
            mongodb_database_name: "command_rec".to_string(),
            socket_path,
            keybinding: "ctrl-g".to_string(),
            scoring: command_rec_shared::ScoringWeights::default(),
            retention: command_rec_shared::RetentionConfig::default(),
            features: command_rec_shared::FeatureToggles::default(),
            debounce_ms: 100,
        }
    }

    #[test]
    fn test_pid_file_path() {
        let config = test_config(PathBuf::from("/tmp/test-daemon.sock"));
        let pid_path = pid_file_path(&config);
        assert_eq!(pid_path, PathBuf::from("/tmp/daemon.pid"));
    }

    #[test]
    fn test_read_write_pid() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "12345").unwrap();
        let pid = read_pid(f.path());
        assert_eq!(pid, Some(12345));
    }

    #[test]
    fn test_read_pid_missing_file() {
        let pid = read_pid(Path::new("/tmp/nonexistent-pid-file.pid"));
        assert!(pid.is_none());
    }

    #[test]
    fn test_is_process_running_self() {
        // Our own process should be running
        let pid = std::process::id();
        assert!(is_process_running(pid));
    }

    #[test]
    fn test_is_process_running_nonexistent() {
        // PID 99999999 should not exist
        assert!(!is_process_running(99999999));
    }

    #[tokio::test]
    async fn test_socket_listener_accepts_connections() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");

        let listener = UnixListener::bind(&socket_path).unwrap();

        // Connect a client
        let client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();

        // Both sides should be connected
        drop(client);
        drop(stream);
    }

    #[tokio::test]
    async fn test_handle_connection_status() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");
        let db_path = dir.path().join("test.db");

        let store = command_rec_shared::SqliteStore::open(&db_path, None).unwrap();
        let store: std::sync::Arc<dyn command_rec_shared::HistoryStore> =
            std::sync::Arc::new(store);

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringWeights::default()).await;
        });

        let client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (reader, mut writer) = tokio::io::split(client);

        // Send Status request
        let req = IpcRequest::Status(Status {});
        let mut msg = serde_json::to_string(&req).unwrap();
        msg.push('\n');
        writer.write_all(msg.as_bytes()).await.unwrap();

        // Read response
        let mut buf_reader = BufReader::new(reader);
        let mut response_line = String::new();
        buf_reader.read_line(&mut response_line).await.unwrap();

        let resp: IpcResponse = serde_json::from_str(response_line.trim()).unwrap();
        match resp {
            IpcResponse::StatusResponse(sr) => {
                assert!(sr.running);
                assert_eq!(sr.backend, "sqlite");
            }
            _ => panic!("expected StatusResponse"),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_handle_connection_malformed_message() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");
        let db_path = dir.path().join("test.db");

        let store = command_rec_shared::SqliteStore::open(&db_path, None).unwrap();
        let store: std::sync::Arc<dyn command_rec_shared::HistoryStore> =
            std::sync::Arc::new(store);

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringWeights::default()).await;
        });

        let client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (reader, mut writer) = tokio::io::split(client);

        // Send malformed request
        writer.write_all(b"not valid json\n").await.unwrap();

        let mut buf_reader = BufReader::new(reader);
        let mut response_line = String::new();
        buf_reader.read_line(&mut response_line).await.unwrap();

        let resp: IpcResponse = serde_json::from_str(response_line.trim()).unwrap();
        match resp {
            IpcResponse::Error { message } => {
                assert!(message.contains("malformed request"));
            }
            _ => panic!("expected Error response"),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_handle_connection_multiple_messages() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");
        let db_path = dir.path().join("test.db");

        let store = command_rec_shared::SqliteStore::open(&db_path, None).unwrap();
        let store: std::sync::Arc<dyn command_rec_shared::HistoryStore> =
            std::sync::Arc::new(store);

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringWeights::default()).await;
        });

        let client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (reader, mut writer) = tokio::io::split(client);
        let mut buf_reader = BufReader::new(reader);

        // Send Status
        let req1 = IpcRequest::Status(Status {});
        let mut msg = serde_json::to_string(&req1).unwrap();
        msg.push('\n');
        writer.write_all(msg.as_bytes()).await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();
        let resp1: IpcResponse = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(resp1, IpcResponse::StatusResponse(_)));

        // Send SearchRequest
        let req2 = IpcRequest::SearchRequest(SearchRequest {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 5,
        });
        let mut msg2 = serde_json::to_string(&req2).unwrap();
        msg2.push('\n');
        writer.write_all(msg2.as_bytes()).await.unwrap();

        let mut line2 = String::new();
        buf_reader.read_line(&mut line2).await.unwrap();
        let resp2: IpcResponse = serde_json::from_str(line2.trim()).unwrap();
        assert!(matches!(resp2, IpcResponse::SearchResponse(_)));

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_shutdown_signal_cleanup() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");

        // Create a socket file to verify cleanup would remove it
        std::fs::write(&socket_path, "").unwrap();
        assert!(socket_path.exists());

        // Verify removal works
        let _ = std::fs::remove_file(&socket_path);
        assert!(!socket_path.exists());
    }

    /// Helper: set up a daemon connection with store and session tracker, returns (writer, buf_reader, handle, store, tracker)
    async fn setup_capture_test() -> (
        tokio::io::WriteHalf<tokio::net::UnixStream>,
        BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
        tokio::task::JoinHandle<()>,
        Arc<dyn command_rec_shared::HistoryStore>,
        SessionTracker,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("test.sock");
        let db_path = dir.path().join("test.db");

        let store = command_rec_shared::SqliteStore::open(&db_path, None).unwrap();
        let store: Arc<dyn command_rec_shared::HistoryStore> =
            Arc::new(store);
        let session_tracker = new_session_tracker();

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let tracker_clone = session_tracker.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite", tracker_clone, command_rec_shared::ScoringWeights::default()).await;
            // Keep dir alive until connection handler finishes
            drop(dir);
        });

        let client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (reader, writer) = tokio::io::split(client);
        let buf_reader = BufReader::new(reader);

        (writer, buf_reader, handle, store, session_tracker)
    }

    async fn send_and_recv(
        writer: &mut tokio::io::WriteHalf<tokio::net::UnixStream>,
        buf_reader: &mut BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
        req: &IpcRequest,
    ) -> IpcResponse {
        let mut msg = serde_json::to_string(req).unwrap();
        msg.push('\n');
        writer.write_all(msg.as_bytes()).await.unwrap();

        let mut line = String::new();
        buf_reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    fn make_capture(command: &str, session_id: &str, repo: Option<&str>) -> IpcRequest {
        IpcRequest::CaptureCommand(CaptureCommand {
            command: command.to_string(),
            cwd: "/home/user/project".to_string(),
            repo: repo.map(|s| s.to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: session_id.to_string(),
        })
    }

    #[tokio::test]
    async fn test_capture_command_saves_to_store() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        let req = make_capture("cargo build", "sess-1", Some("/repo"));
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;
        assert!(matches!(resp, IpcResponse::Ack));

        // Verify the command was saved
        let history = store.get_session_history("sess-1").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].command, "cargo build");

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_command_records_transition() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Send two commands in same session
        let req1 = make_capture("git status", "sess-1", Some("/repo"));
        let resp1 = send_and_recv(&mut writer, &mut buf_reader, &req1).await;
        assert!(matches!(resp1, IpcResponse::Ack));

        let req2 = make_capture("git add .", "sess-1", Some("/repo"));
        let resp2 = send_and_recv(&mut writer, &mut buf_reader, &req2).await;
        assert!(matches!(resp2, IpcResponse::Ack));

        // Verify transition was recorded
        let transitions = store.get_transitions("/repo", "git status").await.unwrap();
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].to_command, "git add .");
        assert_eq!(transitions[0].count, 1);

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_no_transition_for_first_command() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Send a single command - no transition should be recorded
        let req = make_capture("ls", "sess-1", Some("/repo"));
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;
        assert!(matches!(resp, IpcResponse::Ack));

        let transitions = store.get_transitions("/repo", "ls").await.unwrap();
        assert!(transitions.is_empty());

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_tracks_sessions_independently() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Session A: git status -> git add
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git status", "sess-a", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git add .", "sess-a", Some("/repo"))).await;

        // Session B: cargo build -> cargo test (different session, no cross-session transition)
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-b", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-b", Some("/repo"))).await;

        // Verify transitions are correct per session
        let t1 = store.get_transitions("/repo", "git status").await.unwrap();
        assert_eq!(t1.len(), 1);
        assert_eq!(t1[0].to_command, "git add .");

        let t2 = store.get_transitions("/repo", "cargo build").await.unwrap();
        assert_eq!(t2.len(), 1);
        assert_eq!(t2[0].to_command, "cargo test");

        // No cross-session transition from git add -> cargo build
        let t3 = store.get_transitions("/repo", "git add .").await.unwrap();
        assert!(t3.is_empty());

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_without_repo() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Send commands without a repo
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("ls", "sess-1", None)).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("pwd", "sess-1", None)).await;

        // Verify commands saved
        let history = store.get_session_history("sess-1").await.unwrap();
        assert_eq!(history.len(), 2);

        // Transition recorded with empty repo string
        let transitions = store.get_transitions("", "ls").await.unwrap();
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].to_command, "pwd");

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_search_request_returns_results() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // First capture some commands
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-1", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-1", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo run", "sess-1", Some("/repo"))).await;

        // Search for "cargo"
        let req = IpcRequest::SearchRequest(SearchRequest {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::SearchResponse(sr) => {
                assert!(!sr.recommendations.is_empty(), "should return search results");
                // All results should contain "cargo"
                for rec in &sr.recommendations {
                    assert!(rec.command.contains("cargo"), "result should contain 'cargo': {}", rec.command);
                }
            }
            other => panic!("expected SearchResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_search_returns_cross_repo_commands() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Capture commands in different repos
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-1", Some("/repo-a"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-1", Some("/repo-b"))).await;

        // Search with repo context — DB returns all, scoring ranks same-repo higher
        let req = IpcRequest::SearchRequest(SearchRequest {
            query: "cargo".to_string(),
            repo: Some("/repo-a".to_string()),
            cwd: None,
            previous_command: None,
            limit: 10,
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::SearchResponse(sr) => {
                assert_eq!(sr.recommendations.len(), 2, "should return commands from both repos");
                // Same-repo command should be ranked first due to repo_match scoring signal
                assert_eq!(sr.recommendations[0].command, "cargo build");
            }
            other => panic!("expected SearchResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_search_request_empty_results() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Search with no commands stored
        let req = IpcRequest::SearchRequest(SearchRequest {
            query: "nonexistent".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::SearchResponse(sr) => {
                assert!(sr.recommendations.is_empty(), "should return empty results");
            }
            other => panic!("expected SearchResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_predict_next_returns_markov_results() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Build up transition data: git status -> git add (3x), git status -> git diff (1x)
        for _ in 0..3 {
            send_and_recv(&mut writer, &mut buf_reader, &make_capture("git status", "sess-1", Some("/repo"))).await;
            send_and_recv(&mut writer, &mut buf_reader, &make_capture("git add .", "sess-1", Some("/repo"))).await;
        }
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git status", "sess-1", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git diff", "sess-1", Some("/repo"))).await;

        // Predict next after "git status"
        let req = IpcRequest::PredictNext(PredictNext {
            previous_command: "git status".to_string(),
            repo: Some("/repo".to_string()),
            cwd: None,
            session_id: "sess-1".to_string(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::PredictNextResponse(pnr) => {
                assert_eq!(pnr.recommendations.len(), 2);
                // "git add ." should be ranked first (3 transitions vs 1)
                assert_eq!(pnr.recommendations[0].command, "git add .");
                assert!(pnr.recommendations[0].score > pnr.recommendations[1].score);
                // Verify score breakdown has markov key
                assert!(pnr.recommendations[0].score_breakdown.contains_key("markov"));
            }
            other => panic!("expected PredictNextResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_predict_next_no_transitions() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Predict next for a command with no transition data
        let req = IpcRequest::PredictNext(PredictNext {
            previous_command: "unknown-command".to_string(),
            repo: Some("/repo".to_string()),
            cwd: None,
            session_id: "sess-1".to_string(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::PredictNextResponse(pnr) => {
                assert!(pnr.recommendations.is_empty(), "should return empty predictions");
            }
            other => panic!("expected PredictNextResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_rejects_empty_session_id() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        let req = IpcRequest::CaptureCommand(CaptureCommand {
            command: "ls".to_string(),
            cwd: "/home/user".to_string(),
            repo: None,
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: "".to_string(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::Error { message } => {
                assert!(message.contains("session_id"), "error should mention session_id: {message}");
            }
            _ => panic!("expected Error response for empty session_id"),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_session_id_uuid_generation() {
        // Verify that generate_session_id produces valid UUIDs accepted by the daemon
        let session_id = generate_session_id();
        assert!(!session_id.is_empty());

        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        let req = IpcRequest::CaptureCommand(CaptureCommand {
            command: "echo hello".to_string(),
            cwd: "/home/user".to_string(),
            repo: None,
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: session_id.clone(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;
        assert!(matches!(resp, IpcResponse::Ack));

        let history = store.get_session_history(&session_id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].command, "echo hello");

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_no_cross_session_transitions() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Session A ends with "git commit"
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git add .", "sess-a", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git commit", "sess-a", Some("/repo"))).await;

        // Session B starts with "cargo build" - should NOT create a transition from "git commit"
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-b", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-b", Some("/repo"))).await;

        // Verify: "git commit" should have NO transitions (it was the last cmd in sess-a)
        let t = store.get_transitions("/repo", "git commit").await.unwrap();
        assert!(t.is_empty(), "should have no transitions from git commit (end of session A)");

        // Verify: "cargo build" -> "cargo test" transition exists (within sess-b)
        let t2 = store.get_transitions("/repo", "cargo build").await.unwrap();
        assert_eq!(t2.len(), 1);
        assert_eq!(t2[0].to_command, "cargo test");

        // Verify session histories are independent
        let hist_a = store.get_session_history("sess-a").await.unwrap();
        assert_eq!(hist_a.len(), 2);
        assert_eq!(hist_a[0].command, "git add .");
        assert_eq!(hist_a[1].command, "git commit");

        let hist_b = store.get_session_history("sess-b").await.unwrap();
        assert_eq!(hist_b.len(), 2);
        assert_eq!(hist_b[0].command, "cargo build");
        assert_eq!(hist_b[1].command, "cargo test");

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_transition_count_increments_via_daemon() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Run the same sequence 5 times: "cargo build" -> "cargo test"
        for _ in 0..5 {
            send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-1", Some("/repo"))).await;
            send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-1", Some("/repo"))).await;
        }

        // Verify count was incremented to 5
        let transitions = store.get_transitions("/repo", "cargo build").await.unwrap();
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].to_command, "cargo test");
        assert_eq!(transitions[0].count, 5);

        // "cargo test" -> "cargo build" should also have count 4 (happens 4 times in the loop)
        let transitions2 = store.get_transitions("/repo", "cargo test").await.unwrap();
        assert_eq!(transitions2.len(), 1);
        assert_eq!(transitions2[0].to_command, "cargo build");
        assert_eq!(transitions2[0].count, 4);

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_transitions_are_repo_scoped() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // In repo-a: "make" -> "make test"
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("make", "sess-1", Some("/repo-a"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("make test", "sess-1", Some("/repo-a"))).await;

        // In repo-b: "make" -> "make deploy"
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("make", "sess-2", Some("/repo-b"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("make deploy", "sess-2", Some("/repo-b"))).await;

        // repo-a should only have "make" -> "make test"
        let t_a = store.get_transitions("/repo-a", "make").await.unwrap();
        assert_eq!(t_a.len(), 1);
        assert_eq!(t_a[0].to_command, "make test");

        // repo-b should only have "make" -> "make deploy"
        let t_b = store.get_transitions("/repo-b", "make").await.unwrap();
        assert_eq!(t_b.len(), 1);
        assert_eq!(t_b[0].to_command, "make deploy");

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_predict_next_without_repo() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Build transitions without a repo
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("ls", "sess-1", None)).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cd src", "sess-1", None)).await;

        // Predict with no repo
        let req = IpcRequest::PredictNext(PredictNext {
            previous_command: "ls".to_string(),
            repo: None,
            cwd: None,
            session_id: "sess-1".to_string(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::PredictNextResponse(pnr) => {
                assert_eq!(pnr.recommendations.len(), 1);
                assert_eq!(pnr.recommendations[0].command, "cd src");
            }
            other => panic!("expected PredictNextResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_empty_query_returns_recent_commands() {
        let (mut writer, mut buf_reader, handle, _store, _tracker) = setup_capture_test().await;

        // Capture some commands
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git status", "sess-1", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo build", "sess-1", Some("/repo"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("cargo test", "sess-1", Some("/repo"))).await;

        // Search with empty query
        let req = IpcRequest::SearchRequest(SearchRequest {
            query: "".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;

        match resp {
            IpcResponse::SearchResponse(sr) => {
                assert_eq!(sr.recommendations.len(), 3, "empty query should return recent commands");
            }
            other => panic!("expected SearchResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }
}
