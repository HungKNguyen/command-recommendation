mod daemon;
mod demo_server;
mod handler;

use std::path::{Path, PathBuf};
use std::process;

use clap::{Parser, Subcommand};
use command_rec_shared::{BackendChoice, Config, IpcRequest, IpcResponse, ShellType};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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

#[derive(Subcommand)]
enum Commands {
    /// Start the daemon in the background
    Start,
    /// Stop a running daemon
    Stop,
    /// Show daemon status
    Status,
    /// Import existing shell history, or migrate from another command-rec SQLite DB
    Import {
        /// Shell type to import from (default: auto-detect when --from-sqlite is not set)
        #[arg(long)]
        shell: Option<ShellArg>,
        /// Migrate commands + transitions from a command-rec SQLite database file.
        #[arg(long, value_name = "PATH", conflicts_with = "shell")]
        from_sqlite: Option<PathBuf>,
    },
    /// Delete a command from history and transitions (asks the running daemon)
    Delete {
        /// The exact command text to purge
        command: String,
        /// Marker recognized by the shell plugin's preexec hook — when present,
        /// the plugin skips capturing this very `command-rec delete` invocation
        /// so it doesn't get re-saved into history. The daemon ignores it.
        #[arg(long)]
        no_capture: bool,
    },
    /// Launch interactive debug server for exploring scoring
    Demo {
        /// Port to serve on
        #[arg(long, default_value = "3000")]
        port: u16,
    },
}

pub(crate) fn pid_file_path(config: &Config) -> PathBuf {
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

pub(crate) fn remove_pid(pid_path: &Path) {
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
            daemon::run_daemon(config);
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

fn cli_enabled_features() -> Vec<&'static str> {
    let mut f = Vec::new();
    if cfg!(feature = "neural-embeddings") {
        f.push("neural-embeddings");
    }
    if cfg!(feature = "accelerate") {
        f.push("accelerate");
    }
    f
}

fn fmt_features(features: &[impl AsRef<str>]) -> String {
    if features.is_empty() {
        "(none)".to_string()
    } else {
        features.iter().map(|s| s.as_ref()).collect::<Vec<_>>().join(", ")
    }
}

fn print_cli_build() {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    let features = cli_enabled_features();
    println!(
        "CLI: command-rec {} ({}; features: {})",
        env!("CARGO_PKG_VERSION"),
        profile,
        fmt_features(&features),
    );
}

fn handle_status(config: &Config) {
    let pid_path = pid_file_path(config);
    let socket_path = &config.socket_path;

    print_cli_build();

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
                    let daemon_profile = if status.debug_build { "debug" } else { "release" };
                    println!("Status: running (PID {})", pid);
                    println!(
                        "Daemon: command-rec {} ({}; features: {})",
                        if status.version.is_empty() { "?" } else { &status.version },
                        daemon_profile,
                        fmt_features(&status.features),
                    );
                    println!("Backend: {}", status.backend);
                    println!("Commands: {}", status.command_count);
                }
                Err(_) => {
                    println!("Status: running (PID {})", pid);
                    println!("Daemon: (unable to query — build info unavailable)");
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

/// Build the sentence embedder for CLI store construction, mirroring the daemon
/// (`daemon.rs`). With `neural-embeddings` enabled, imported commands get a fresh
/// embedding on save, so vector/semantic search works on migrated history too —
/// not just commands captured later by the running daemon. With the feature off,
/// returns `None` and no vectors are written.
fn build_import_embedder() -> Option<std::sync::Arc<dyn command_rec_shared::Embedder>> {
    #[cfg(feature = "neural-embeddings")]
    {
        eprintln!("Loading neural embedder for import (model load takes 1-3s)...");
        match command_rec_shared::SentenceEmbedder::new() {
            Ok(e) => Some(std::sync::Arc::new(e)),
            Err(e) => {
                eprintln!("Warning: embedder init failed, importing without embeddings: {e}");
                None
            }
        }
    }
    #[cfg(not(feature = "neural-embeddings"))]
    {
        None
    }
}

fn handle_import_from_sqlite(config: &Config, source_path: &Path) {
    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    let embedder = build_import_embedder();

    let store: Box<dyn command_rec_shared::HistoryStore> = match config.backend {
        BackendChoice::Sqlite => {
            // Refuse to import a SQLite file into itself.
            if let Ok(src) = source_path.canonicalize() {
                if let Ok(dst) = config.sqlite_db_path.canonicalize() {
                    if src == dst {
                        eprintln!(
                            "Source and destination point to the same SQLite file: {}",
                            src.display()
                        );
                        process::exit(1);
                    }
                }
            }
            match command_rec_shared::SqliteStore::open(&config.sqlite_db_path, embedder.clone()) {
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
            match rt.block_on(command_rec_shared::MongoDbStore::connect(
                conn_str,
                &config.mongodb_database_name,
                embedder.clone(),
            )) {
                Ok(s) => Box::new(s),
                Err(e) => {
                    eprintln!("Failed to connect to MongoDB: {e}");
                    process::exit(1);
                }
            }
        }
    };

    println!(
        "Importing from SQLite source {} into configured backend...",
        source_path.display()
    );
    match rt.block_on(command_rec_shared::import_from_sqlite(
        source_path,
        store.as_ref(),
    )) {
        Ok(result) => {
            println!(
                "  Commands: parsed={}, imported={}, skipped={}",
                result.commands_parsed, result.commands_imported, result.commands_skipped
            );
            println!(
                "  Transitions: parsed={}, imported={}",
                result.transitions_parsed, result.transitions_imported
            );
        }
        Err(e) => {
            eprintln!("Import failed: {e}");
            process::exit(1);
        }
    }
}

fn handle_delete(config: &Config, command: &str) {
    if command.trim().is_empty() {
        eprintln!("delete: command text must not be empty");
        process::exit(1);
    }
    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    match rt.block_on(send_delete(&config.socket_path, command)) {
        Ok(resp) => {
            println!(
                "Deleted {} command row(s) and {} transition row(s).",
                resp.commands_removed, resp.transitions_removed
            );
        }
        Err(e) => {
            eprintln!("delete: {e}");
            eprintln!("Is the daemon running? Try `command-rec start`.");
            process::exit(1);
        }
    }
}

async fn send_delete(
    socket_path: &Path,
    command: &str,
) -> Result<command_rec_shared::DeleteCommandResponse, Box<dyn std::error::Error>> {
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let (reader, mut writer) = tokio::io::split(stream);

    let req = IpcRequest::DeleteCommand(command_rec_shared::DeleteCommand {
        command: command.to_string(),
    });
    let mut msg = serde_json::to_string(&req)?;
    msg.push('\n');
    writer.write_all(msg.as_bytes()).await?;

    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    buf_reader.read_line(&mut line).await?;

    let resp: IpcResponse = serde_json::from_str(line.trim())?;
    match resp {
        IpcResponse::DeleteCommandResponse(r) => Ok(r),
        IpcResponse::Error { message } => Err(message.into()),
        other => Err(format!("unexpected response: {other:?}").into()),
    }
}

fn handle_import(config: &Config, shell_arg: ShellArg) {
    use command_rec_shared::{
        build_dedup_set, detect_history_files, import_commands, parse_bash_history,
        parse_fish_history, parse_zsh_history, ImportResult,
    };
    use std::fs::File;

    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    let embedder = build_import_embedder();

    // Create store. The embedder lets `save_command` compute a vector per
    // imported command (when `neural-embeddings` is on), so semantic search
    // covers shell-history imports too.
    let store: Box<dyn command_rec_shared::HistoryStore> = match config.backend {
        BackendChoice::Sqlite => {
            match command_rec_shared::SqliteStore::open(&config.sqlite_db_path, embedder.clone()) {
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
            match rt.block_on(command_rec_shared::MongoDbStore::connect(conn_str, &config.mongodb_database_name, embedder.clone())) {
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
        Commands::Import { shell, from_sqlite } => match from_sqlite {
            Some(path) => handle_import_from_sqlite(&config, &path),
            None => handle_import(&config, shell.unwrap_or(ShellArg::Auto)),
        },
        Commands::Delete { command, no_capture: _ } => handle_delete(&config, &command),
        Commands::Demo { port } => demo_server::run(config, port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handle_connection;
    use crate::handler::SessionTracker;
    use command_rec_shared::{
        Command, IpcRequest, IpcResponse, PredictNext, SearchQuery, Status,
        generate_session_id,
    };
    use chrono::Utc;
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::sync::Arc;
    use tempfile::NamedTempFile;
    use tokio::net::UnixListener;
    use tokio::sync::Mutex;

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
            scoring: command_rec_shared::ScoringConfig::default(),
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
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringConfig::default()).await;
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
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringConfig::default()).await;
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
            handle_connection(stream, store_clone, "sqlite", new_session_tracker(), command_rec_shared::ScoringConfig::default()).await;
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
        let req2 = IpcRequest::SearchRequest(SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 5,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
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
            handle_connection(stream, store_clone, "sqlite", tracker_clone, command_rec_shared::ScoringConfig::default()).await;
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
        IpcRequest::CaptureCommand(Command {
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
        let req = IpcRequest::SearchRequest(SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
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
        let req = IpcRequest::SearchRequest(SearchQuery {
            query: "cargo".to_string(),
            repo: Some("/repo-a".to_string()),
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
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
        let req = IpcRequest::SearchRequest(SearchQuery {
            query: "nonexistent".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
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
                assert!(!pnr.recommendations.is_empty());
                // "git add ." should be ranked first (3 transitions vs 1, high markov weight)
                assert_eq!(pnr.recommendations[0].command, "git add .");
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

        let req = IpcRequest::CaptureCommand(Command {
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

        let req = IpcRequest::CaptureCommand(Command {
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
                assert!(!pnr.recommendations.is_empty());
                assert_eq!(pnr.recommendations[0].command, "cd src");
            }
            other => panic!("expected PredictNextResponse, got {:?}", other),
        }

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_delete_command_ipc_roundtrip() {
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        // Capture two commands and a transition
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("git status", "sess-1", Some("/r"))).await;
        send_and_recv(&mut writer, &mut buf_reader, &make_capture("rm -rf /", "sess-1", Some("/r"))).await;
        assert_eq!(store.count_commands().await.unwrap(), 2);

        let req = IpcRequest::DeleteCommand(command_rec_shared::DeleteCommand {
            command: "rm -rf /".to_string(),
        });
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;
        match resp {
            IpcResponse::DeleteCommandResponse(r) => {
                assert_eq!(r.commands_removed, 1);
                // Transition: git status -> rm -rf / (1 row)
                assert_eq!(r.transitions_removed, 1);
            }
            other => panic!("expected DeleteCommandResponse, got {:?}", other),
        }
        assert_eq!(store.count_commands().await.unwrap(), 1);

        writer.shutdown().await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_capture_records_command_rec_invocations() {
        // Self-reference is fine: the daemon happily captures `command-rec *`
        // commands like any other. The shell plugin's preexec is responsible for
        // skipping captures when --no-capture is passed.
        let (mut writer, mut buf_reader, handle, store, _tracker) = setup_capture_test().await;

        let req = make_capture("command-rec status", "sess-1", None);
        let resp = send_and_recv(&mut writer, &mut buf_reader, &req).await;
        assert!(matches!(resp, IpcResponse::Ack));
        assert_eq!(store.count_commands().await.unwrap(), 1);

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
        let req = IpcRequest::SearchRequest(SearchQuery {
            query: "".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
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
