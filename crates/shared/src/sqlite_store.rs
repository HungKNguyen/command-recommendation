use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::storage::{HistoryStore, StorageError, Transition};
use crate::types::{Command, CommandCandidate, SearchQuery};

/// SQLite-backed implementation of the HistoryStore trait.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Open (or create) a SQLite database at the given path and run migrations.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                StorageError::Connection(format!("failed to create db directory: {e}"))
            })?;
        }

        let conn = Connection::open(path)
            .map_err(|e| StorageError::Connection(format!("failed to open SQLite db: {e}")))?;

        let store = Self {
            conn: Mutex::new(conn),
        };
        store.run_migrations()?;
        Ok(store)
    }

    /// Open an in-memory database (useful for tests).
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| StorageError::Connection(format!("failed to open in-memory db: {e}")))?;

        let store = Self {
            conn: Mutex::new(conn),
        };
        store.run_migrations()?;
        Ok(store)
    }

    fn run_migrations(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS commands (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                command TEXT NOT NULL,
                cwd TEXT NOT NULL,
                repo TEXT,
                timestamp TEXT NOT NULL,
                exit_code INTEGER NOT NULL,
                session_id TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_commands_session_id ON commands(session_id);
            CREATE INDEX IF NOT EXISTS idx_commands_cwd ON commands(cwd);
            CREATE INDEX IF NOT EXISTS idx_commands_repo ON commands(repo);
            CREATE INDEX IF NOT EXISTS idx_commands_timestamp ON commands(timestamp);

            CREATE TABLE IF NOT EXISTS transitions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                from_command TEXT NOT NULL,
                to_command TEXT NOT NULL,
                count INTEGER NOT NULL DEFAULT 1,
                UNIQUE(repo, from_command, to_command)
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS commands_fts USING fts5(
                command,
                content='commands',
                content_rowid='id'
            );

            CREATE TRIGGER IF NOT EXISTS commands_ai AFTER INSERT ON commands BEGIN
                INSERT INTO commands_fts(rowid, command) VALUES (new.id, new.command);
            END;

            CREATE TRIGGER IF NOT EXISTS commands_ad AFTER DELETE ON commands BEGIN
                INSERT INTO commands_fts(commands_fts, rowid, command) VALUES ('delete', old.id, old.command);
            END;

            CREATE TRIGGER IF NOT EXISTS commands_au AFTER UPDATE ON commands BEGIN
                INSERT INTO commands_fts(commands_fts, rowid, command) VALUES ('delete', old.id, old.command);
                INSERT INTO commands_fts(rowid, command) VALUES (new.id, new.command);
            END;
            ",
        )
        .map_err(|e| StorageError::Database(format!("migration failed: {e}")))?;

        Ok(())
    }
}

fn map_db_err(e: rusqlite::Error) -> StorageError {
    StorageError::Database(e.to_string())
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn save_command(&self, command: &Command) -> Result<(), StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        conn.execute(
            "INSERT INTO commands (command, cwd, repo, timestamp, exit_code, session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                command.command,
                command.cwd,
                command.repo,
                command.timestamp.to_rfc3339(),
                command.exit_code,
                command.session_id,
            ],
        )
        .map_err(map_db_err)?;

        Ok(())
    }

    async fn search_commands(
        &self,
        query: &SearchQuery,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        // Use FTS5 for full-text search, joining back to commands for filters.
        // Tokenize the query: wrap each word with * for prefix matching.
        let fts_query = query
            .query
            .split_whitespace()
            .map(|word| format!("\"{}\"*", word.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");

        let mut sql = String::from(
            "SELECT c.command, c.cwd, c.repo, c.timestamp, c.exit_code, c.session_id, f.rank
             FROM commands_fts f
             JOIN commands c ON c.id = f.rowid
             WHERE commands_fts MATCH ?1",
        );
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> =
            vec![Box::new(fts_query)];
        let mut param_idx = 2;

        if let Some(ref repo) = query.repo_filter {
            sql.push_str(&format!(" AND c.repo = ?{param_idx}"));
            param_values.push(Box::new(repo.clone()));
            param_idx += 1;
        }
        if let Some(ref cwd) = query.cwd_filter {
            sql.push_str(&format!(" AND c.cwd = ?{param_idx}"));
            param_values.push(Box::new(cwd.clone()));
            param_idx += 1;
        }
        let _ = param_idx;

        sql.push_str(" ORDER BY f.rank");
        sql.push_str(&format!(" LIMIT {}", query.limit));

        let params_refs: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();

        let mut stmt = conn.prepare(&sql).map_err(map_db_err)?;
        let rows = stmt
            .query_map(params_refs.as_slice(), |row| {
                let cmd: String = row.get(0)?;
                let cwd: String = row.get(1)?;
                let repo: Option<String> = row.get(2)?;
                let ts_str: String = row.get(3)?;
                let exit_code: i32 = row.get(4)?;
                let session_id: String = row.get(5)?;
                let rank: f64 = row.get(6)?;
                Ok((cmd, cwd, repo, ts_str, exit_code, session_id, rank))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, rank) =
                row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let mut raw_scores = std::collections::HashMap::new();
            raw_scores.insert("fts5_rank".to_string(), -rank);
            results.push(CommandCandidate {
                command: Command {
                    command: cmd,
                    cwd,
                    repo,
                    timestamp,
                    exit_code,
                    session_id,
                },
                raw_scores,
            });
        }

        Ok(results)
    }

    async fn get_session_history(&self, session_id: &str) -> Result<Vec<Command>, StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        let mut stmt = conn
            .prepare(
                "SELECT command, cwd, repo, timestamp, exit_code, session_id
                 FROM commands
                 WHERE session_id = ?1
                 ORDER BY timestamp ASC",
            )
            .map_err(map_db_err)?;

        let rows = stmt
            .query_map(params![session_id], |row| {
                let ts_str: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    ts_str,
                    row.get::<_, i32>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(map_db_err)?;

        let mut commands = Vec::new();
        for row in rows {
            let (command, cwd, repo, ts_str, exit_code, sid) = row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            commands.push(Command {
                command,
                cwd,
                repo,
                timestamp,
                exit_code,
                session_id: sid,
            });
        }

        Ok(commands)
    }

    async fn record_transition(
        &self,
        repo: &str,
        from_command: &str,
        to_command: &str,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        conn.execute(
            "INSERT INTO transitions (repo, from_command, to_command, count)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(repo, from_command, to_command)
             DO UPDATE SET count = count + 1",
            params![repo, from_command, to_command],
        )
        .map_err(map_db_err)?;

        Ok(())
    }

    async fn get_transitions(
        &self,
        repo: &str,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError> {
        let conn = self.conn.lock().map_err(|e| {
            StorageError::Database(format!("lock poisoned: {e}"))
        })?;

        let mut stmt = conn
            .prepare(
                "SELECT from_command, to_command, count
                 FROM transitions
                 WHERE repo = ?1 AND from_command = ?2
                 ORDER BY count DESC",
            )
            .map_err(map_db_err)?;

        let rows = stmt
            .query_map(params![repo, from_command], |row| {
                Ok(Transition {
                    from_command: row.get(0)?,
                    to_command: row.get(1)?,
                    count: row.get(2)?,
                })
            })
            .map_err(map_db_err)?;

        let mut transitions = Vec::new();
        for row in rows {
            transitions.push(row.map_err(map_db_err)?);
        }

        Ok(transitions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn make_command(cmd: &str, cwd: &str, repo: Option<&str>, session: &str) -> Command {
        Command {
            command: cmd.to_string(),
            cwd: cwd.to_string(),
            repo: repo.map(|s| s.to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: session.to_string(),
        }
    }

    #[tokio::test]
    async fn test_save_and_get_session_history() {
        let store = SqliteStore::open_in_memory().unwrap();

        let cmd1 = make_command("cargo build", "/project", Some("/project"), "s1");
        let cmd2 = make_command("cargo test", "/project", Some("/project"), "s1");
        let cmd3 = make_command("ls", "/home", None, "s2");

        store.save_command(&cmd1).await.unwrap();
        store.save_command(&cmd2).await.unwrap();
        store.save_command(&cmd3).await.unwrap();

        let history = store.get_session_history("s1").await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].command, "cargo build");
        assert_eq!(history[1].command, "cargo test");

        let history2 = store.get_session_history("s2").await.unwrap();
        assert_eq!(history2.len(), 1);
        assert_eq!(history2[0].command, "ls");
    }

    #[tokio::test]
    async fn test_record_and_get_transitions() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .record_transition("/project", "cargo build", "cargo test")
            .await
            .unwrap();
        store
            .record_transition("/project", "cargo build", "cargo test")
            .await
            .unwrap();
        store
            .record_transition("/project", "cargo build", "cargo run")
            .await
            .unwrap();

        let transitions = store
            .get_transitions("/project", "cargo build")
            .await
            .unwrap();

        assert_eq!(transitions.len(), 2);
        // Ordered by count DESC
        assert_eq!(transitions[0].to_command, "cargo test");
        assert_eq!(transitions[0].count, 2);
        assert_eq!(transitions[1].to_command, "cargo run");
        assert_eq!(transitions[1].count, 1);
    }

    #[tokio::test]
    async fn test_search_commands_basic() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("git status", "/project", Some("/project"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo_filter: None,
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.command.command.contains("cargo")));
    }

    #[tokio::test]
    async fn test_search_commands_with_filters() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/other", Some("/other"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo_filter: Some("/project".to_string()),
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].command.command, "cargo build");
    }

    #[tokio::test]
    async fn test_migrations_idempotent() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Running migrations again should not fail
        store.run_migrations().unwrap();
    }

    #[tokio::test]
    async fn test_empty_session_history() {
        let store = SqliteStore::open_in_memory().unwrap();
        let history = store.get_session_history("nonexistent").await.unwrap();
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn test_empty_transitions() {
        let store = SqliteStore::open_in_memory().unwrap();
        let transitions = store.get_transitions("/repo", "cmd").await.unwrap();
        assert!(transitions.is_empty());
    }

    #[tokio::test]
    async fn test_transition_count_increments() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Record the same transition 10 times
        for _ in 0..10 {
            store
                .record_transition("/repo", "git status", "git add .")
                .await
                .unwrap();
        }

        let transitions = store.get_transitions("/repo", "git status").await.unwrap();
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].count, 10);
    }

    #[tokio::test]
    async fn test_transitions_repo_isolation() {
        let store = SqliteStore::open_in_memory().unwrap();

        store.record_transition("/repo-a", "make", "make test").await.unwrap();
        store.record_transition("/repo-b", "make", "make deploy").await.unwrap();

        let t_a = store.get_transitions("/repo-a", "make").await.unwrap();
        assert_eq!(t_a.len(), 1);
        assert_eq!(t_a[0].to_command, "make test");

        let t_b = store.get_transitions("/repo-b", "make").await.unwrap();
        assert_eq!(t_b.len(), 1);
        assert_eq!(t_b[0].to_command, "make deploy");
    }

    #[tokio::test]
    async fn test_transitions_multiple_targets_ordered_by_count() {
        let store = SqliteStore::open_in_memory().unwrap();

        // "git status" -> "git add" 5x, "git diff" 3x, "git stash" 1x
        for _ in 0..5 {
            store.record_transition("/repo", "git status", "git add").await.unwrap();
        }
        for _ in 0..3 {
            store.record_transition("/repo", "git status", "git diff").await.unwrap();
        }
        store.record_transition("/repo", "git status", "git stash").await.unwrap();

        let transitions = store.get_transitions("/repo", "git status").await.unwrap();
        assert_eq!(transitions.len(), 3);
        // Ordered by count DESC
        assert_eq!(transitions[0].to_command, "git add");
        assert_eq!(transitions[0].count, 5);
        assert_eq!(transitions[1].to_command, "git diff");
        assert_eq!(transitions[1].count, 3);
        assert_eq!(transitions[2].to_command, "git stash");
        assert_eq!(transitions[2].count, 1);
    }

    #[tokio::test]
    async fn test_fts5_search_returns_ranked_results() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build --release", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test --all", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("git status", "/project", Some("/project"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo_filter: None,
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.command.command.contains("cargo")));
        // FTS5 rank scores should be positive (we invert)
        assert!(results.iter().all(|r| r.raw_scores["fts5_rank"] > 0.0));
    }

    #[tokio::test]
    async fn test_fts5_search_with_repo_filter() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/a", Some("/repo-a"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/b", Some("/repo-b"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo_filter: Some("/repo-a".to_string()),
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].command.command, "cargo build");
    }

    #[tokio::test]
    async fn test_fts5_search_with_cwd_filter() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("npm install", "/home/user/web", Some("/web"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("npm test", "/home/user/api", Some("/api"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "npm".to_string(),
            repo_filter: None,
            cwd_filter: Some("/home/user/web".to_string()),
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].command.command, "npm install");
    }

    #[tokio::test]
    async fn test_fts5_prefix_matching() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("docker compose up", "/project", None, "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("docker build .", "/project", None, "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "dock".to_string(),
            repo_filter: None,
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn test_fts5_no_results() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/project", None, "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "python".to_string(),
            repo_filter: None,
            cwd_filter: None,
            previous_command: None,
            limit: 10,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_fts5_respects_limit() {
        let store = SqliteStore::open_in_memory().unwrap();

        for i in 0..20 {
            store
                .save_command(&make_command(
                    &format!("cargo test-{i}"),
                    "/project",
                    None,
                    "s1",
                ))
                .await
                .unwrap();
        }

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo_filter: None,
            cwd_filter: None,
            previous_command: None,
            limit: 5,
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 5);
    }
}
