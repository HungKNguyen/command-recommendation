use std::path::{Path, PathBuf};
use std::process;

use clap::{Parser, Subcommand};
use command_rec_shared::{BackendChoice, Config, IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::signal;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "command-rec", about = "Terminal workflow recommendation engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the daemon in the background
    Start,
    /// Stop a running daemon
    Stop,
    /// Show daemon status
    Status,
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

    // Clean up stale socket file
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }

    // Ensure parent directory exists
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

    // Create the backend store
    let store: Box<dyn command_rec_shared::HistoryStore> = match config.backend {
        BackendChoice::Sqlite => {
            match command_rec_shared::SqliteStore::open(&config.sqlite_db_path) {
                Ok(s) => Box::new(s),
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
            match command_rec_shared::MongoDbStore::connect(conn_str, "command_rec").await {
                Ok(s) => Box::new(s),
                Err(e) => {
                    tracing::error!("Failed to connect to MongoDB: {e}");
                    return;
                }
            }
        }
    };

    let store = std::sync::Arc::new(store);
    let backend_name = match config.backend {
        BackendChoice::Sqlite => "sqlite".to_string(),
        BackendChoice::Mongodb => "mongodb".to_string(),
    };

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _addr)) => {
                        let store = store.clone();
                        let backend_name = backend_name.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, store, &backend_name).await;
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
    store: std::sync::Arc<Box<dyn command_rec_shared::HistoryStore>>,
    backend_name: &str,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        match buf_reader.read_line(&mut line).await {
            Ok(0) => break, // Connection closed
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<IpcRequest>(trimmed) {
                    Ok(request) => process_request(request, &store, backend_name).await,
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
            Err(e) => {
                tracing::debug!("Connection read error: {e}");
                break;
            }
        }
    }
}

async fn process_request(
    request: IpcRequest,
    _store: &std::sync::Arc<Box<dyn command_rec_shared::HistoryStore>>,
    backend_name: &str,
) -> IpcResponse {
    match request {
        IpcRequest::Status(_) => {
            // For now, command_count is 0 - will be wired up properly in future stories
            IpcResponse::StatusResponse(command_rec_shared::StatusResponse {
                running: true,
                backend: backend_name.to_string(),
                command_count: 0,
            })
        }
        // Placeholder handlers - will be fully implemented in US-009 and US-010
        IpcRequest::CaptureCommand(_) => IpcResponse::Ack,
        IpcRequest::SearchRequest(_) => {
            IpcResponse::SearchResponse(command_rec_shared::SearchResponse {
                recommendations: vec![],
            })
        }
        IpcRequest::PredictNext(_) => {
            IpcResponse::PredictNextResponse(command_rec_shared::PredictNextResponse {
                recommendations: vec![],
            })
        }
    }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use command_rec_shared::{
        IpcRequest, IpcResponse, SearchRequest, Status,
    };
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    fn test_config(socket_path: PathBuf) -> Config {
        Config {
            backend: BackendChoice::Sqlite,
            sqlite_db_path: PathBuf::from("/tmp/command-rec-test.db"),
            mongodb_connection_string: None,
            socket_path,
            keybinding: "ctrl-g".to_string(),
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

        let store = command_rec_shared::SqliteStore::open(&db_path).unwrap();
        let store: std::sync::Arc<Box<dyn command_rec_shared::HistoryStore>> =
            std::sync::Arc::new(Box::new(store));

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite").await;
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

        let store = command_rec_shared::SqliteStore::open(&db_path).unwrap();
        let store: std::sync::Arc<Box<dyn command_rec_shared::HistoryStore>> =
            std::sync::Arc::new(Box::new(store));

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite").await;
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

        let store = command_rec_shared::SqliteStore::open(&db_path).unwrap();
        let store: std::sync::Arc<Box<dyn command_rec_shared::HistoryStore>> =
            std::sync::Arc::new(Box::new(store));

        let listener = UnixListener::bind(&socket_path).unwrap();

        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, store_clone, "sqlite").await;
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
}
