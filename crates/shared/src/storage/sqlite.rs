use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::config::ScoringWeights;
use crate::embedder::Embedder;
use crate::scoring::{score_candidates, ScoringContext};
use crate::storage::{DeleteOutcome, HistoryStore, StorageError, Transition};
use crate::types::{Command, CommandCandidate, Recommendation, SearchDebugInfo, SearchQuery};

/// SQLite-backed implementation of the HistoryStore trait.
///
/// When built with `neural-embeddings`, also maintains a sqlite-vec virtual
/// table for fast approximate nearest neighbor vector search alongside FTS5.
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    #[cfg(feature = "neural-embeddings")]
    embedder: Option<Arc<dyn Embedder>>,
}

/// Merge multiple candidate lists by command text. Later sources' `raw_scores`
/// are merged onto earlier ones; the first occurrence's metadata is preserved.
fn merge_candidates(sources: Vec<Vec<CommandCandidate>>) -> Vec<CommandCandidate> {
    let mut merged: HashMap<String, CommandCandidate> = HashMap::new();
    for source in sources {
        for c in source {
            merged
                .entry(c.command.command.clone())
                .and_modify(|existing| {
                    for (k, v) in &c.raw_scores {
                        existing.raw_scores.entry(k.clone()).or_insert(*v);
                    }
                })
                .or_insert(c);
        }
    }
    merged.into_values().collect()
}

impl SqliteStore {
    /// Open (or create) a SQLite database at the given path and run migrations.
    pub fn open(path: &Path, embedder: Option<Arc<dyn Embedder>>) -> Result<Self, StorageError> {
        #[cfg(not(feature = "neural-embeddings"))]
        let _ = embedder;

        #[cfg(feature = "neural-embeddings")]
        Self::register_vec_extension();

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                StorageError::Connection(format!("failed to create db directory: {e}"))
            })?;
        }

        let conn = Connection::open(path)
            .map_err(|e| StorageError::Connection(format!("failed to open SQLite db: {e}")))?;

        // Restrict DB file to owner-only so other local users cannot read history.
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!("Failed to set database file permissions: {e}");
        }

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            #[cfg(feature = "neural-embeddings")]
            embedder,
        };
        store.run_migrations()?;
        Ok(store)
    }

    /// Open an in-memory database (useful for tests and benchmarks).
    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::open_in_memory_with_embedder(None)
    }

    /// Open an in-memory database with an optional embedder.
    pub fn open_in_memory_with_embedder(
        embedder: Option<Arc<dyn crate::embedder::Embedder>>,
    ) -> Result<Self, StorageError> {
        #[cfg(not(feature = "neural-embeddings"))]
        let _ = embedder;

        #[cfg(feature = "neural-embeddings")]
        Self::register_vec_extension();

        let conn = Connection::open_in_memory()
            .map_err(|e| StorageError::Connection(format!("failed to open in-memory db: {e}")))?;

        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            #[cfg(feature = "neural-embeddings")]
            embedder,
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
            CREATE INDEX IF NOT EXISTS idx_commands_command ON commands(command);

            CREATE TABLE IF NOT EXISTS transitions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                cwd TEXT NOT NULL DEFAULT '',
                from_command TEXT NOT NULL,
                to_command TEXT NOT NULL,
                count INTEGER NOT NULL DEFAULT 1,
                last_seen TEXT NOT NULL DEFAULT '',
                UNIQUE(repo, cwd, from_command, to_command)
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

        // Idempotent ALTER for pre-existing databases that lack `last_seen`.
        // SQLite has no ADD COLUMN IF NOT EXISTS, so we probe via PRAGMA.
        let has_last_seen: bool = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(transitions)")
                .map_err(|e| StorageError::Database(format!("table_info: {e}")))?;
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| StorageError::Database(format!("table_info query: {e}")))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            names.iter().any(|n| n == "last_seen")
        };
        if !has_last_seen {
            conn.execute_batch(
                "ALTER TABLE transitions ADD COLUMN last_seen TEXT NOT NULL DEFAULT '';",
            )
            .map_err(|e| StorageError::Database(format!("transitions ALTER: {e}")))?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_transitions_last_seen ON transitions(last_seen);",
        )
        .map_err(|e| StorageError::Database(format!("transitions index: {e}")))?;
        // Backfill empty `last_seen` values with NOW. Idempotent: subsequent
        // runs match nothing because rows fill in on first upsert too.
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE transitions SET last_seen = ?1 WHERE last_seen = ''",
            params![now],
        )
        .map_err(|e| StorageError::Database(format!("transitions backfill: {e}")))?;

        // Create sqlite-vec virtual table for vector search
        #[cfg(feature = "neural-embeddings")]
        {
            conn.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS vec_commands USING vec0(
                    command_id INTEGER PRIMARY KEY,
                    embedding float[384] distance_metric=cosine
                );

                CREATE TRIGGER IF NOT EXISTS commands_vec_delete AFTER DELETE ON commands BEGIN
                    DELETE FROM vec_commands WHERE command_id = old.id;
                END;"
            )
            .map_err(|e| StorageError::Database(format!("vec_commands migration failed: {e}")))?;
        }

        Ok(())
    }

    /// Register the sqlite-vec extension (must be called before opening any connection).
    #[cfg(feature = "neural-embeddings")]
    fn register_vec_extension() {
        use std::sync::Once;
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            unsafe {
                rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute(
                    sqlite_vec::sqlite3_vec_init as *const (),
                )));
            }
        });
    }

}

impl SqliteStore {
    /// Return recent unique commands when no search query is provided.
    /// Groups by command text, returns the most recent occurrence of each,
    /// ordered by most-recently-used first. Provides frequency in raw_scores
    /// so the scoring engine can still re-rank by repo/cwd/recency/frequency.
    fn recent_commands(conn: &Connection, limit: usize) -> Result<Vec<CommandCandidate>, StorageError> {
        let sql = "SELECT latest.command, latest.cwd, latest.repo, latest.timestamp,
                          latest.exit_code, latest.session_id, sub.freq
                   FROM (
                       SELECT command, COUNT(*) as freq, MAX(id) as latest_id
                       FROM commands
                       GROUP BY command
                       ORDER BY MAX(id) DESC
                       LIMIT ?1
                   ) sub
                   JOIN commands latest ON latest.id = sub.latest_id
                   ORDER BY sub.latest_id DESC";

        let mut stmt = conn.prepare(sql).map_err(map_db_err)?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let cmd: String = row.get(0)?;
                let cwd: String = row.get(1)?;
                let repo: Option<String> = row.get(2)?;
                let ts_str: String = row.get(3)?;
                let exit_code: i32 = row.get(4)?;
                let session_id: String = row.get(5)?;
                let freq: i64 = row.get(6)?;
                Ok((cmd, cwd, repo, ts_str, exit_code, session_id, freq))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, freq) =
                row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let mut raw_scores = HashMap::new();
            raw_scores.insert("frequency".to_string(), freq as f64);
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

    /// Hydrate `CommandCandidate`s for a list of command texts by looking up the most
    /// recent matching row for each. Used to merge Markov transition targets into the
    /// candidate pool so they can compete for the top spots even when text search
    /// wouldn't surface them.
    fn hydrate_commands_by_text(
        conn: &Connection,
        commands: &[String],
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        // Build a parameterized IN (...) clause.
        let placeholders = (1..=commands.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT latest.command, latest.cwd, latest.repo, latest.timestamp,
                    latest.exit_code, latest.session_id, sub.freq
             FROM (
                 SELECT command, COUNT(*) as freq, MAX(id) as latest_id
                 FROM commands
                 WHERE command IN ({placeholders})
                 GROUP BY command
             ) sub
             JOIN commands latest ON latest.id = sub.latest_id"
        );
        let mut stmt = conn.prepare(&sql).map_err(map_db_err)?;
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            commands.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(params_vec.as_slice(), |row| {
                let cmd: String = row.get(0)?;
                let cwd: String = row.get(1)?;
                let repo: Option<String> = row.get(2)?;
                let ts_str: String = row.get(3)?;
                let exit_code: i32 = row.get(4)?;
                let session_id: String = row.get(5)?;
                let freq: i64 = row.get(6)?;
                Ok((cmd, cwd, repo, ts_str, exit_code, session_id, freq))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, freq) = row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let mut raw_scores = HashMap::new();
            raw_scores.insert("frequency".to_string(), freq as f64);
            raw_scores.insert("markov_candidate".to_string(), 1.0);
            results.push(CommandCandidate {
                command: Command { command: cmd, cwd, repo, timestamp, exit_code, session_id },
                raw_scores,
            });
        }
        Ok(results)
    }

    fn prefix_search(conn: &Connection, query: &SearchQuery, limit: usize) -> Result<Vec<CommandCandidate>, StorageError> {
        let pattern = format!("{}%", query.query.replace('%', "\\%").replace('_', "\\_"));
        let sql = "SELECT latest.command, latest.cwd, latest.repo, latest.timestamp,
                          latest.exit_code, latest.session_id, sub.freq
                   FROM (
                       SELECT command, COUNT(*) as freq, MAX(id) as latest_id
                       FROM commands
                       WHERE command LIKE ?1 ESCAPE '\\'
                       GROUP BY command
                       ORDER BY MAX(id) DESC
                       LIMIT ?2
                   ) sub
                   JOIN commands latest ON latest.id = sub.latest_id
                   ORDER BY sub.latest_id DESC";

        let mut stmt = conn.prepare(sql).map_err(map_db_err)?;
        let rows = stmt
            .query_map(params![pattern, limit as i64], |row| {
                let cmd: String = row.get(0)?;
                let cwd: String = row.get(1)?;
                let repo: Option<String> = row.get(2)?;
                let ts_str: String = row.get(3)?;
                let exit_code: i32 = row.get(4)?;
                let session_id: String = row.get(5)?;
                let freq: i64 = row.get(6)?;
                Ok((cmd, cwd, repo, ts_str, exit_code, session_id, freq))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, freq) =
                row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let mut raw_scores = HashMap::new();
            raw_scores.insert("frequency".to_string(), freq as f64);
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

    fn fts5_search(conn: &Connection, query: &SearchQuery, limit: usize) -> Result<Vec<CommandCandidate>, StorageError> {
        let fts_query = query
            .query
            .split_whitespace()
            .filter(|word| {
                let upper = word.to_uppercase();
                !matches!(upper.as_str(), "AND" | "OR" | "NOT" | "NEAR")
            })
            .map(|word| format!("\"{}\"*", word.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");

        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        // Use a subquery to correctly attribute cwd/repo/etc. to the most recent
        // row per command, while counting frequency via GROUP BY.
        // The subquery groups FTS5 matches by command text, computing:
        //   - freq (COUNT)
        //   - latest_id (MAX(id) — the most recent row)
        //   - best_rank (MIN(rank) — best FTS5 score, lower = better)
        // The outer query joins back to `commands` on latest_id to get correct
        // cwd, repo, exit_code, session_id from the most recent occurrence.
        // No repo/cwd filtering at the DB level — the scoring engine handles
        // ranking by repo_match and cwd_match signals instead.
        let sql = "SELECT latest.command, latest.cwd, latest.repo, latest.timestamp,
                          latest.exit_code, latest.session_id, sub.best_rank, sub.freq
                   FROM (
                       SELECT c.command, COUNT(*) as freq, MAX(c.id) as latest_id, MIN(f.rank) as best_rank
                       FROM commands_fts f
                       JOIN commands c ON c.id = f.rowid
                       WHERE commands_fts MATCH ?1
                       GROUP BY c.command
                   ) sub
                   JOIN commands latest ON latest.id = sub.latest_id
                   ORDER BY sub.best_rank
                   LIMIT ?2";

        let mut stmt = conn.prepare(sql).map_err(map_db_err)?;
        let rows = stmt
            .query_map(params![fts_query, limit as i64], |row| {
                let cmd: String = row.get(0)?;
                let cwd: String = row.get(1)?;
                let repo: Option<String> = row.get(2)?;
                let ts_str: String = row.get(3)?;
                let exit_code: i32 = row.get(4)?;
                let session_id: String = row.get(5)?;
                let rank: f64 = row.get(6)?;
                let freq: i64 = row.get(7)?;
                Ok((cmd, cwd, repo, ts_str, exit_code, session_id, rank, freq))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, rank, freq) =
                row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let mut raw_scores = HashMap::new();
            raw_scores.insert("fts5_rank".to_string(), -rank);
            raw_scores.insert("frequency".to_string(), freq as f64);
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

    /// Vector search using sqlite-vec's vec0 virtual table.
    #[cfg(feature = "neural-embeddings")]
    fn vec_search(
        conn: &Connection,
        query: &SearchQuery,
        limit: usize,
        embedder: &Option<Arc<dyn Embedder>>,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        let emb = match embedder.as_ref() {
            Some(e) => e,
            None => return Ok(Vec::new()),
        };

        let query_embedding = emb.embed(&query.query).map_err(|e| {
            StorageError::Database(format!("failed to embed query: {e}"))
        })?;
        let query_bytes = zerocopy::AsBytes::as_bytes(query_embedding.as_slice());

        let sql = "SELECT v.command_id, v.distance, c.command, c.cwd, c.repo,
                          c.timestamp, c.exit_code, c.session_id
                   FROM vec_commands v
                   JOIN commands c ON c.id = v.command_id
                   WHERE v.embedding MATCH ?1 AND k = ?2";

        let mut stmt = conn.prepare(sql).map_err(map_db_err)?;
        let rows = stmt
            .query_map(params![query_bytes, limit as i64], |row| {
                let distance: f64 = row.get(1)?;
                Ok((
                    row.get::<_, String>(2)?,         // command
                    row.get::<_, String>(3)?,         // cwd
                    row.get::<_, Option<String>>(4)?, // repo
                    row.get::<_, String>(5)?,         // timestamp
                    row.get::<_, i32>(6)?,            // exit_code
                    row.get::<_, String>(7)?,         // session_id
                    distance,
                ))
            })
            .map_err(map_db_err)?;

        let mut results = Vec::new();
        for row in rows {
            let (cmd, cwd, repo, ts_str, exit_code, session_id, distance) =
                row.map_err(map_db_err)?;
            let timestamp: DateTime<Utc> = ts_str
                .parse()
                .map_err(|e| StorageError::Database(format!("bad timestamp: {e}")))?;
            let similarity = 1.0 - distance;
            let mut raw_scores = HashMap::new();
            raw_scores.insert("embedding_similarity".to_string(), similarity);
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
}

fn map_db_err(e: rusqlite::Error) -> StorageError {
    StorageError::Database(e.to_string())
}

#[async_trait]
impl HistoryStore for SqliteStore {
    async fn save_command(&self, command: &Command) -> Result<(), StorageError> {
        let conn = self.conn.clone();
        let command = command.clone();
        #[cfg(feature = "neural-embeddings")]
        let embedder = self.embedder.clone();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            #[cfg(feature = "neural-embeddings")]
            {
                let embedding = embedder.as_ref().and_then(|emb| {
                    emb.embed(&command.command).ok()
                });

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

                if let Some(ref emb_vec) = embedding {
                    let last_id = conn.last_insert_rowid();
                    let bytes = zerocopy::AsBytes::as_bytes(emb_vec.as_slice());
                    conn.execute(
                        "INSERT INTO vec_commands(command_id, embedding) VALUES (?1, ?2)",
                        params![last_id, bytes],
                    )
                    .map_err(map_db_err)?;
                }
            }

            #[cfg(not(feature = "neural-embeddings"))]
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
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn recommend(
        &self,
        query: &SearchQuery,
        weights: &ScoringWeights,
    ) -> Result<Vec<Recommendation>, StorageError> {
        let mut query = query.clone();
        if query.candidate_pool_size.is_none() {
            query.candidate_pool_size = Some(weights.candidate_pool_size);
        }

        let current_repo = query.repo.clone();
        let current_cwd = query.cwd.clone().unwrap_or_default();
        let query_text = query.query.clone();

        // Markov context: repo-scoped + global transitions for the previous command.
        let (markov_transitions, global_markov_transitions) =
            if let Some(ref prev_cmd) = query.previous_command {
                let repo = current_repo.as_deref().unwrap_or("");
                let (repo_res, global_res) = tokio::join!(
                    self.get_transitions(repo, prev_cmd),
                    self.get_global_transitions(prev_cmd),
                );
                (repo_res.unwrap_or_default(), global_res.unwrap_or_default())
            } else {
                (Vec::new(), Vec::new())
            };

        // Seed retrieval with Markov transition targets so high-probability
        // next-commands can compete even when text search wouldn't surface them.
        if !markov_transitions.is_empty() || !global_markov_transitions.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let mut cands = Vec::new();
            for t in markov_transitions.iter().chain(global_markov_transitions.iter()) {
                if seen.insert(t.to_command.clone()) {
                    cands.push(t.to_command.clone());
                }
            }
            query.markov_candidates = cands;
        }

        let candidates = self.search_commands(&query).await?;
        let context = ScoringContext {
            current_repo,
            current_cwd,
            query: query_text,
            now: chrono::Utc::now(),
            markov_transitions,
            global_markov_transitions,
            weights: weights.clone(),
        };
        let mut recommendations = score_candidates(candidates, &context);
        recommendations.truncate(query.limit);
        Ok(recommendations)
    }

    async fn get_session_history(&self, session_id: &str) -> Result<Vec<Command>, StorageError> {
        let conn = self.conn.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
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
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn record_transition(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
    ) -> Result<(), StorageError> {
        let conn = self.conn.clone();
        let repo = repo.to_string();
        let cwd = cwd.to_string();
        let from_command = from_command.to_string();
        let to_command = to_command.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO transitions (repo, cwd, from_command, to_command, count, last_seen)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)
                 ON CONFLICT(repo, cwd, from_command, to_command)
                 DO UPDATE SET count = count + 1, last_seen = excluded.last_seen",
                params![repo, cwd, from_command, to_command, now],
            )
            .map_err(map_db_err)?;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn record_transition_bulk(
        &self,
        repo: &str,
        cwd: &str,
        from_command: &str,
        to_command: &str,
        count: u64,
    ) -> Result<(), StorageError> {
        if count == 0 {
            return Ok(());
        }
        let conn = self.conn.clone();
        let repo = repo.to_string();
        let cwd = cwd.to_string();
        let from_command = from_command.to_string();
        let to_command = to_command.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO transitions (repo, cwd, from_command, to_command, count, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(repo, cwd, from_command, to_command)
                 DO UPDATE SET count = count + ?5, last_seen = excluded.last_seen",
                params![repo, cwd, from_command, to_command, count as i64, now],
            )
            .map_err(map_db_err)?;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn delete_command_by_text(
        &self,
        command: &str,
    ) -> Result<DeleteOutcome, StorageError> {
        let conn = self.conn.clone();
        let command = command.to_string();

        tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let tx = conn.transaction().map_err(map_db_err)?;

            // Commands trigger removes FTS5 + vec_commands rows automatically.
            let commands_removed = tx
                .execute("DELETE FROM commands WHERE command = ?1", params![command])
                .map_err(map_db_err)? as u64;

            let transitions_removed = tx
                .execute(
                    "DELETE FROM transitions WHERE from_command = ?1 OR to_command = ?1",
                    params![command],
                )
                .map_err(map_db_err)? as u64;

            tx.commit().map_err(map_db_err)?;
            Ok(DeleteOutcome {
                commands_removed,
                transitions_removed,
            })
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn get_transitions(
        &self,
        repo: &str,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError> {
        let conn = self.conn.clone();
        let repo = repo.to_string();
        let from_command = from_command.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            let mut stmt = conn
                .prepare(
                    "SELECT from_command, to_command, cwd, count, last_seen
                     FROM transitions
                     WHERE repo = ?1 AND from_command = ?2
                     ORDER BY count DESC",
                )
                .map_err(map_db_err)?;

            let rows = stmt
                .query_map(params![repo, from_command], |row| {
                    let last_seen_str: String = row.get(4)?;
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?, row.get::<_, u64>(3)?, last_seen_str))
                })
                .map_err(map_db_err)?;

            let mut transitions = Vec::new();
            for row in rows {
                let (from_command, to_command, cwd, count, last_seen_str) =
                    row.map_err(map_db_err)?;
                let last_seen: DateTime<Utc> = last_seen_str
                    .parse()
                    .unwrap_or_else(|_| chrono::Utc::now());
                transitions.push(Transition {
                    from_command,
                    to_command,
                    cwd,
                    count,
                    last_seen,
                });
            }
            Ok(transitions)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn get_global_transitions(
        &self,
        from_command: &str,
    ) -> Result<Vec<Transition>, StorageError> {
        let conn = self.conn.clone();
        let from_command = from_command.to_string();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            let mut stmt = conn
                .prepare(
                    "SELECT from_command, to_command, cwd, count, last_seen
                     FROM transitions
                     WHERE from_command = ?1
                     ORDER BY count DESC",
                )
                .map_err(map_db_err)?;

            let rows = stmt
                .query_map(params![from_command], |row| {
                    let last_seen_str: String = row.get(4)?;
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?, row.get::<_, u64>(3)?, last_seen_str))
                })
                .map_err(map_db_err)?;

            let mut transitions = Vec::new();
            for row in rows {
                let (from_command, to_command, cwd, count, last_seen_str) =
                    row.map_err(map_db_err)?;
                let last_seen: DateTime<Utc> = last_seen_str
                    .parse()
                    .unwrap_or_else(|_| chrono::Utc::now());
                transitions.push(Transition {
                    from_command,
                    to_command,
                    cwd,
                    count,
                    last_seen,
                });
            }
            Ok(transitions)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn count_commands(&self) -> Result<u64, StorageError> {
        let conn = self.conn.clone();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let count: u64 = conn
                .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
                .map_err(map_db_err)?;
            Ok(count)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn get_imported_commands(&self) -> Result<HashSet<(String, String)>, StorageError> {
        let conn = self.conn.clone();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            let mut stmt = conn
                .prepare("SELECT command, timestamp FROM commands WHERE cwd = ''")
                .map_err(map_db_err)?;

            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(map_db_err)?;

            let mut set = HashSet::new();
            for row in rows {
                set.insert(row.map_err(map_db_err)?);
            }
            Ok(set)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn get_all_command_keys(&self) -> Result<HashSet<(String, String)>, StorageError> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let mut stmt = conn
                .prepare("SELECT command, timestamp FROM commands")
                .map_err(map_db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(map_db_err)?;
            let mut set = HashSet::new();
            for row in rows {
                set.insert(row.map_err(map_db_err)?);
            }
            Ok(set)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn prune_commands(&self, max_commands: u64, max_age_days: u64) -> Result<u64, StorageError> {
        let conn = self.conn.clone();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            let mut total_deleted = 0u64;

            // Phase 1: age-based pruning
            if max_age_days > 0 {
                let cutoff = chrono::Utc::now() - chrono::Duration::days(max_age_days as i64);
                let cutoff_str = cutoff.to_rfc3339();
                let deleted = conn
                    .execute(
                        "DELETE FROM commands WHERE timestamp < ?1",
                        params![cutoff_str],
                    )
                    .map_err(map_db_err)?;
                total_deleted += deleted as u64;
            }

            // Phase 2: count-based pruning (keep most recent)
            if max_commands > 0 {
                let count: u64 = conn
                    .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
                    .map_err(map_db_err)?;

                if count > max_commands {
                    let deleted = conn
                        .execute(
                            "DELETE FROM commands WHERE id NOT IN (
                                SELECT id FROM commands ORDER BY timestamp DESC LIMIT ?1
                            )",
                            params![max_commands as i64],
                        )
                        .map_err(map_db_err)?;
                    total_deleted += deleted as u64;
                }
            }

            // Phase 3: clean up orphaned transitions
            if total_deleted > 0 {
                let _ = conn.execute(
                    "DELETE FROM transitions
                     WHERE from_command NOT IN (SELECT DISTINCT command FROM commands)
                        OR to_command NOT IN (SELECT DISTINCT command FROM commands)",
                    [],
                );
            }

            Ok(total_deleted)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    async fn prune_transitions(
        &self,
        max_transitions: u64,
        half_life_hours: f64,
        floor: f64,
    ) -> Result<u64, StorageError> {
        if max_transitions == 0 {
            return Ok(0);
        }
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;
            let total: u64 = conn
                .query_row("SELECT COUNT(*) FROM transitions", [], |row| row.get(0))
                .map_err(map_db_err)?;
            if total <= max_transitions {
                return Ok(0);
            }
            let to_drop = (total - max_transitions) as usize;
            let mut stmt = conn
                .prepare("SELECT id, count, last_seen FROM transitions")
                .map_err(map_db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(map_db_err)?;

            let now = chrono::Utc::now();
            // Match the scoring multiplier exactly: factor = max(floor, exp(-Δt·ln2/H)),
            // so a high-count ancient transition is rescued at the floor.
            let half_life = half_life_hours.max(0.01);
            let floor = floor.clamp(0.0, 1.0);
            let ln2 = std::f64::consts::LN_2;
            let mut weighted: Vec<(i64, f64)> = Vec::with_capacity(total as usize);
            for row in rows {
                let (id, count, last_seen_str) = row.map_err(map_db_err)?;
                let last_seen: DateTime<Utc> = last_seen_str
                    .parse()
                    .unwrap_or(now);
                let dt_hours = ((now - last_seen).num_seconds() as f64 / 3600.0).max(0.0);
                let factor = ((-(dt_hours) * ln2 / half_life).exp()).max(floor);
                let w = (count as f64) * factor;
                weighted.push((id, w));
            }
            // Lowest weight first.
            weighted.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            weighted.truncate(to_drop);

            let mut deleted = 0u64;
            for batch in weighted.chunks(500) {
                let placeholders = (1..=batch.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
                let sql = format!("DELETE FROM transitions WHERE id IN ({placeholders})");
                let params_vec: Vec<&dyn rusqlite::ToSql> =
                    batch.iter().map(|(id, _)| id as &dyn rusqlite::ToSql).collect();
                let n = conn.execute(&sql, params_vec.as_slice()).map_err(map_db_err)?;
                deleted += n as u64;
            }
            Ok(deleted)
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }
}

impl SqliteStore {
    /// Retrieve scored candidates for a query (FTS5 + optional vector search +
    /// Markov hydration), merged by command text. Inherent method — the SQLite
    /// `recommend()` path, benches, and unit tests call it directly; it is no
    /// longer part of the `HistoryStore` trait.
    pub async fn search_commands(
        &self,
        query: &SearchQuery,
    ) -> Result<Vec<CommandCandidate>, StorageError> {
        let conn = self.conn.clone();
        let query = query.clone();
        #[cfg(feature = "neural-embeddings")]
        let embedder = self.embedder.clone();

        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|e| {
                StorageError::Database(format!("lock poisoned: {e}"))
            })?;

            let search_limit = query.candidate_pool_size.unwrap_or(200);

            // Filter Markov candidates: in prefix mode, only those that start with the typed query.
            let markov_filtered: Vec<String> = if query.markov_candidates.is_empty() {
                Vec::new()
            } else if query.prefix_only {
                let q = query.query.as_str();
                query.markov_candidates.iter().filter(|c| c.starts_with(q)).cloned().collect()
            } else {
                query.markov_candidates.clone()
            };
            let markov_hydrated = if markov_filtered.is_empty() {
                Vec::new()
            } else {
                SqliteStore::hydrate_commands_by_text(&conn, &markov_filtered)?
            };

            // Prefix-only: fast LIKE scan, skip FTS5 and embeddings
            if query.prefix_only {
                let prefix_results = SqliteStore::prefix_search(&conn, &query, search_limit)?;
                if markov_hydrated.is_empty() {
                    return Ok(prefix_results);
                }
                return Ok(merge_candidates(vec![prefix_results, markov_hydrated]));
            }

            // Empty query: return recent commands (no text search needed)
            if query.query.trim().is_empty() {
                let recent = SqliteStore::recent_commands(&conn, search_limit)?;
                if markov_hydrated.is_empty() {
                    return Ok(recent);
                }
                return Ok(merge_candidates(vec![recent, markov_hydrated]));
            }

            let fts_results = match SqliteStore::fts5_search(&conn, &query, search_limit) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("FTS5 search failed (likely bad query): {e}");
                    Vec::new()
                }
            };

            #[cfg(feature = "neural-embeddings")]
            let vec_results = SqliteStore::vec_search(&conn, &query, search_limit, &embedder)?;
            #[cfg(not(feature = "neural-embeddings"))]
            let vec_results: Vec<CommandCandidate> = Vec::new();

            if vec_results.is_empty() && markov_hydrated.is_empty() {
                return Ok(fts_results);
            }
            Ok(merge_candidates(vec![fts_results, vec_results, markov_hydrated]))
        })
        .await
        .map_err(|e| StorageError::Database(format!("task join error: {e}")))?
    }

    /// Like `search_commands`, but also returns the raw SQL sent to SQLite for
    /// the demo/debug UI. Inherent method (SQLite-only).
    pub async fn search_commands_debug(
        &self,
        query: &SearchQuery,
    ) -> Result<(Vec<CommandCandidate>, SearchDebugInfo), StorageError> {
        let raw_query = if query.query.trim().is_empty() {
            format!(
                "SELECT ... FROM commands GROUP BY command ORDER BY MAX(id) DESC LIMIT {}",
                query.candidate_pool_size.unwrap_or(200)
            )
        } else {
            let fts_query = query
                .query
                .split_whitespace()
                .filter(|word| {
                    let upper = word.to_uppercase();
                    !matches!(upper.as_str(), "AND" | "OR" | "NOT" | "NEAR")
                })
                .map(|word| format!("\"{}\"*", word.replace('"', "")))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "SELECT latest.command, latest.cwd, latest.repo, latest.timestamp, \
                 latest.exit_code, latest.session_id, sub.best_rank, sub.freq \
                 FROM (\
                     SELECT c.command, COUNT(*) as freq, MAX(c.id) as latest_id, MIN(f.rank) as best_rank \
                     FROM commands_fts f JOIN commands c ON c.id = f.rowid \
                     WHERE commands_fts MATCH '{fts_query}' \
                     GROUP BY c.command\
                 ) sub \
                 JOIN commands latest ON latest.id = sub.latest_id \
                 ORDER BY sub.best_rank \
                 LIMIT {}",
                query.candidate_pool_size.unwrap_or(200)
            )
        };

        let candidates = self.search_commands(query).await?;
        let info = SearchDebugInfo {
            backend: "sqlite".to_string(),
            raw_query,
            candidates_found: candidates.len(),
        };
        Ok((candidates, info))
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
    async fn test_recommend_ranks_and_truncates() {
        let store = SqliteStore::open_in_memory().unwrap();
        for _ in 0..3 {
            store.save_command(&make_command("cargo build", "/project", Some("/project"), "s1")).await.unwrap();
        }
        store.save_command(&make_command("cargo test", "/project", Some("/project"), "s1")).await.unwrap();
        store.save_command(&make_command("ls", "/other", Some("/other"), "s2")).await.unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: Some("/project".to_string()),
            cwd: Some("/project".to_string()),
            previous_command: None,
            limit: 1,
            candidate_pool_size: None,
            prefix_only: false,
            markov_candidates: Vec::new(),
        };
        let weights = ScoringWeights::default();
        let recs = store.recommend(&query, &weights).await.unwrap();

        // limit=1 is honored, and the top result is a project-local cargo command
        // ranked by the in-Rust scorer with a populated breakdown.
        assert_eq!(recs.len(), 1);
        assert!(recs[0].command.starts_with("cargo"));
        assert!(recs[0].score_breakdown.contains_key("repo_match"));
        assert!(recs[0].score > 0.0);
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
            .record_transition("/project", "/project/src", "cargo build", "cargo test")
            .await
            .unwrap();
        store
            .record_transition("/project", "/project/src", "cargo build", "cargo test")
            .await
            .unwrap();
        store
            .record_transition("/project", "/project/src", "cargo build", "cargo run")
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
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.command.command.contains("cargo")));
    }

    #[tokio::test]
    async fn test_search_returns_cross_repo_commands() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/other", Some("/other"), "s1"))
            .await
            .unwrap();

        // repo is set, but DB does not filter by it — both repos returned
        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: Some("/project".to_string()),
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        let commands: Vec<&str> = results.iter().map(|r| r.command.command.as_str()).collect();
        assert!(commands.contains(&"cargo build"));
        assert!(commands.contains(&"cargo test"));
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
                .record_transition("/repo", "/repo/src", "git status", "git add .")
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

        store.record_transition("/repo-a", "/repo-a", "make", "make test").await.unwrap();
        store.record_transition("/repo-b", "/repo-b", "make", "make deploy").await.unwrap();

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
            store.record_transition("/repo", "/repo/src", "git status", "git add").await.unwrap();
        }
        for _ in 0..3 {
            store.record_transition("/repo", "/repo/src", "git status", "git diff").await.unwrap();
        }
        store.record_transition("/repo", "/repo/src", "git status", "git stash").await.unwrap();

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
    async fn test_get_global_transitions() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Record transitions in two different repos for the same from_command.
        // Each unique (repo, cwd, from, to) is a separate row.
        store.record_transition("/repo-a", "/repo-a/src", "git add .", "git commit").await.unwrap();
        store.record_transition("/repo-a", "/repo-a/src", "git add .", "git commit").await.unwrap();
        store.record_transition("/repo-b", "/repo-b/src", "git add .", "git commit").await.unwrap();
        store.record_transition("/repo-b", "/repo-b/src", "git add .", "git push").await.unwrap();

        // Repo-scoped query returns only that repo's transitions
        let repo_a = store.get_transitions("/repo-a", "git add .").await.unwrap();
        assert_eq!(repo_a.len(), 1);
        assert_eq!(repo_a[0].to_command, "git commit");
        assert_eq!(repo_a[0].count, 2);

        // Global query returns all rows across repos, ordered by count DESC.
        // Rows: (repo-a, git commit, count=2), (repo-b, git commit, count=1), (repo-b, git push, count=1)
        let global = store.get_global_transitions("git add .").await.unwrap();
        assert_eq!(global.len(), 3);
        assert_eq!(global[0].to_command, "git commit");
        assert_eq!(global[0].count, 2); // highest single row count
        // global_count for "git commit" = 2 + 1 = 3 (summed by scoring engine)
        let global_commit_total: u64 = global.iter()
            .filter(|t| t.to_command == "git commit")
            .map(|t| t.count)
            .sum();
        assert_eq!(global_commit_total, 3);
        let global_total: u64 = global.iter().map(|t| t.count).sum();
        assert_eq!(global_total, 4); // 2 + 1 + 1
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
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.command.command.contains("cargo")));
        // FTS5 rank scores should be positive (we invert)
        assert!(results.iter().all(|r| r.raw_scores["fts5_rank"] > 0.0));
    }

    #[tokio::test]
    async fn test_fts5_search_no_repo_filter() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cargo build", "/a", Some("/repo-a"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/b", Some("/repo-b"), "s1"))
            .await
            .unwrap();

        // repo is set but DB does not filter by it — both repos returned
        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: Some("/repo-a".to_string()),
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn test_fts5_search_no_cwd_filter() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("npm install", "/home/user/web", Some("/web"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("npm test", "/home/user/api", Some("/api"), "s1"))
            .await
            .unwrap();

        // cwd is set but DB does not filter by it — both cwds returned
        let query = SearchQuery {
            query: "npm".to_string(),
            repo: None,
            cwd: Some("/home/user/web".to_string()),
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2);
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
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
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
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_count_commands() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert_eq!(store.count_commands().await.unwrap(), 0);

        store.save_command(&make_command("ls", "/home", None, "s1")).await.unwrap();
        store.save_command(&make_command("pwd", "/home", None, "s1")).await.unwrap();
        assert_eq!(store.count_commands().await.unwrap(), 2);

        store.save_command(&make_command("echo hi", "/home", None, "s1")).await.unwrap();
        assert_eq!(store.count_commands().await.unwrap(), 3);
    }

    #[tokio::test]
    async fn test_get_imported_commands() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Regular commands (non-empty cwd) should not appear
        store.save_command(&make_command("cargo build", "/project", Some("/project"), "s1")).await.unwrap();

        // Imported commands (empty cwd) should appear
        let ts = Utc::now();
        let imported = Command {
            command: "echo hello".to_string(),
            cwd: String::new(),
            repo: None,
            timestamp: ts,
            exit_code: 0,
            session_id: "import-1".to_string(),
        };
        store.save_command(&imported).await.unwrap();

        let set = store.get_imported_commands().await.unwrap();
        assert_eq!(set.len(), 1);
        assert!(set.contains(&("echo hello".to_string(), ts.to_rfc3339())));
    }

    #[tokio::test]
    async fn test_candidate_pool_size() {
        let store = SqliteStore::open_in_memory().unwrap();

        for i in 0..50 {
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

        // Pool size 15: should return at most 15 candidates regardless of limit
        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 5,
            candidate_pool_size: Some(15),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 15);

        // Pool size 200: returns all 50 (pool is larger than available commands)
        let query2 = SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 1,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results2 = store.search_commands(&query2).await.unwrap();
        assert_eq!(results2.len(), 50);
    }

    #[tokio::test]
    async fn test_prune_by_max_commands() {
        let store = SqliteStore::open_in_memory().unwrap();

        for i in 0..20 {
            store
                .save_command(&make_command(&format!("cmd-{i}"), "/home", None, "s1"))
                .await
                .unwrap();
        }
        assert_eq!(store.count_commands().await.unwrap(), 20);

        // Keep only 10 most recent
        let deleted = store.prune_commands(10, 0).await.unwrap();
        assert_eq!(deleted, 10);
        assert_eq!(store.count_commands().await.unwrap(), 10);
    }

    #[tokio::test]
    async fn test_prune_by_age() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Insert an old command (400 days ago)
        let old_cmd = Command {
            command: "old-command".to_string(),
            cwd: "/home".to_string(),
            repo: None,
            timestamp: Utc::now() - chrono::Duration::days(400),
            exit_code: 0,
            session_id: "s1".to_string(),
        };
        store.save_command(&old_cmd).await.unwrap();

        // Insert a recent command
        store
            .save_command(&make_command("recent-command", "/home", None, "s1"))
            .await
            .unwrap();

        assert_eq!(store.count_commands().await.unwrap(), 2);

        // Prune commands older than 365 days
        let deleted = store.prune_commands(0, 365).await.unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(store.count_commands().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_prune_noop_when_unlimited() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("cmd", "/home", None, "s1"))
            .await
            .unwrap();

        // 0 means unlimited — should not delete anything
        let deleted = store.prune_commands(0, 0).await.unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(store.count_commands().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_fts5_frequency_count() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Insert "cargo build" 3 times and "cargo test" once
        for _ in 0..3 {
            store
                .save_command(&make_command("cargo build", "/project", None, "s1"))
                .await
                .unwrap();
        }
        store
            .save_command(&make_command("cargo test", "/project", None, "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        // GROUP BY collapses to 2 unique commands
        assert_eq!(results.len(), 2);

        let build = results.iter().find(|r| r.command.command == "cargo build").unwrap();
        let test = results.iter().find(|r| r.command.command == "cargo test").unwrap();
        assert_eq!(build.raw_scores["frequency"], 3.0);
        assert_eq!(test.raw_scores["frequency"], 1.0);
    }

    #[tokio::test]
    async fn test_fts5_returns_most_recent_cwd_repo() {
        let store = SqliteStore::open_in_memory().unwrap();

        // "cargo build" run first in /old-project, then in /new-project
        let old = Command {
            command: "cargo build".to_string(),
            cwd: "/old-project".to_string(),
            repo: Some("/old-project".to_string()),
            timestamp: Utc::now() - chrono::Duration::hours(10),
            exit_code: 0,
            session_id: "s1".to_string(),
        };
        store.save_command(&old).await.unwrap();

        let new = Command {
            command: "cargo build".to_string(),
            cwd: "/new-project".to_string(),
            repo: Some("/new-project".to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: "s1".to_string(),
        };
        store.save_command(&new).await.unwrap();

        let query = SearchQuery {
            query: "cargo".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 1); // grouped by command text
        // Should return the MOST RECENT cwd/repo (MAX(id) = latest row)
        assert_eq!(results[0].command.cwd, "/new-project");
        assert_eq!(results[0].command.repo.as_deref(), Some("/new-project"));
        assert_eq!(results[0].raw_scores["frequency"], 2.0);
    }

    #[tokio::test]
    async fn test_empty_query_returns_recent_commands() {
        let store = SqliteStore::open_in_memory().unwrap();

        store
            .save_command(&make_command("git status", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo build", "/project", Some("/project"), "s1"))
            .await
            .unwrap();
        store
            .save_command(&make_command("cargo test", "/project", Some("/project"), "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        // Should return all 3 unique commands (over-fetched: limit * 2 = 20)
        assert_eq!(results.len(), 3);
        // Most recent command first
        assert_eq!(results[0].command.command, "cargo test");
        // All should have frequency in raw_scores
        assert!(results.iter().all(|r| r.raw_scores.contains_key("frequency")));
    }

    #[tokio::test]
    async fn test_empty_query_deduplicates_by_command() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Insert "cargo build" 3 times
        for _ in 0..3 {
            store
                .save_command(&make_command("cargo build", "/project", None, "s1"))
                .await
                .unwrap();
        }
        store
            .save_command(&make_command("cargo test", "/project", None, "s1"))
            .await
            .unwrap();

        let query = SearchQuery {
            query: "".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 2); // grouped by command text
        // cargo test is most recent (inserted last)
        assert_eq!(results[0].command.command, "cargo test");
        // cargo build has frequency 3
        let build = results.iter().find(|r| r.command.command == "cargo build").unwrap();
        assert_eq!(build.raw_scores["frequency"], 3.0);
    }

    #[tokio::test]
    async fn test_empty_query_returns_most_recent_metadata() {
        let store = SqliteStore::open_in_memory().unwrap();

        // "cargo build" first in /old, then in /new
        let old = Command {
            command: "cargo build".to_string(),
            cwd: "/old".to_string(),
            repo: Some("/old".to_string()),
            timestamp: Utc::now() - chrono::Duration::hours(10),
            exit_code: 0,
            session_id: "s1".to_string(),
        };
        store.save_command(&old).await.unwrap();

        let new = Command {
            command: "cargo build".to_string(),
            cwd: "/new".to_string(),
            repo: Some("/new".to_string()),
            timestamp: Utc::now(),
            exit_code: 0,
            session_id: "s1".to_string(),
        };
        store.save_command(&new).await.unwrap();

        let query = SearchQuery {
            query: "".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: false,
            markov_candidates: Vec::new(),
        };

        let results = store.search_commands(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        // Should return metadata from the most recent occurrence
        assert_eq!(results[0].command.cwd, "/new");
        assert_eq!(results[0].command.repo.as_deref(), Some("/new"));
    }

    #[tokio::test]
    async fn test_delete_command_purges_commands_and_transitions() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Two rows of the doomed command + neighbors
        store.save_command(&make_command("rm -rf /", "/p", Some("/p"), "s1")).await.unwrap();
        store.save_command(&make_command("rm -rf /", "/p", Some("/p"), "s1")).await.unwrap();
        store.save_command(&make_command("git status", "/p", Some("/p"), "s1")).await.unwrap();

        // Transitions where doomed appears as both endpoint
        store.record_transition("/p", "/p", "git status", "rm -rf /").await.unwrap();
        store.record_transition("/p", "/p", "rm -rf /", "ls").await.unwrap();
        // Unrelated transition stays
        store.record_transition("/p", "/p", "git status", "git add").await.unwrap();

        let outcome = store.delete_command_by_text("rm -rf /").await.unwrap();
        assert_eq!(outcome.commands_removed, 2);
        assert_eq!(outcome.transitions_removed, 2);

        assert_eq!(store.count_commands().await.unwrap(), 1);
        let keep = store.get_transitions("/p", "git status").await.unwrap();
        assert_eq!(keep.len(), 1);
        assert_eq!(keep[0].to_command, "git add");
    }

    #[tokio::test]
    async fn test_delete_command_no_match_is_noop() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.save_command(&make_command("ls", "/p", None, "s1")).await.unwrap();
        let outcome = store.delete_command_by_text("not-a-command").await.unwrap();
        assert_eq!(outcome.commands_removed, 0);
        assert_eq!(outcome.transitions_removed, 0);
        assert_eq!(store.count_commands().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_record_transition_refreshes_last_seen() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record_transition("/p", "/p", "cargo build", "cargo test")
            .await
            .unwrap();
        let first = store.get_transitions("/p", "cargo build").await.unwrap();
        assert_eq!(first.len(), 1);
        let t0 = first[0].last_seen;

        // Wait a moment, then upsert again.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        store
            .record_transition("/p", "/p", "cargo build", "cargo test")
            .await
            .unwrap();
        let second = store.get_transitions("/p", "cargo build").await.unwrap();
        assert!(second[0].last_seen > t0, "last_seen should advance on upsert");
        assert_eq!(second[0].count, 2);
    }

    #[tokio::test]
    async fn test_prune_transitions_noop_under_cap() {
        let store = SqliteStore::open_in_memory().unwrap();
        for i in 0..5 {
            store
                .record_transition("/p", "/p", "from", &format!("to-{i}"))
                .await
                .unwrap();
        }
        let n = store.prune_transitions(100, 24.0, 0.0).await.unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn test_prune_transitions_caps_by_decayed_weight() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Seed: 4 "fresh, high count" (survivors) + 6 "stale, low count" (victims).
        // We construct staleness by writing rows directly with past timestamps.
        let conn = store.conn.clone();
        {
            let conn = conn.lock().unwrap();
            let now = chrono::Utc::now();
            // 4 fresh edges with count=10
            for i in 0..4 {
                conn.execute(
                    "INSERT INTO transitions (repo, cwd, from_command, to_command, count, last_seen)
                     VALUES ('/p', '/p', 'from', ?1, 10, ?2)",
                    params![format!("fresh-{i}"), now.to_rfc3339()],
                ).unwrap();
            }
            // 6 stale edges, 30 days old, count=1
            let old = (now - chrono::Duration::days(30)).to_rfc3339();
            for i in 0..6 {
                conn.execute(
                    "INSERT INTO transitions (repo, cwd, from_command, to_command, count, last_seen)
                     VALUES ('/p', '/p', 'from', ?1, 1, ?2)",
                    params![format!("stale-{i}"), old],
                ).unwrap();
            }
        }
        // With half_life = 24 hours, the 30-day-old rows have weight ≈ 1 * 2^-30 → tiny.
        // The fresh rows have weight ≈ 10. Cap at 4 → drop all 6 stale ones.
        let deleted = store.prune_transitions(4, 24.0, 0.0).await.unwrap();
        assert_eq!(deleted, 6);

        let survivors = store.get_transitions("/p", "from").await.unwrap();
        assert_eq!(survivors.len(), 4);
        assert!(survivors.iter().all(|t| t.to_command.starts_with("fresh-")));
    }

    #[tokio::test]
    async fn test_migration_idempotent_with_last_seen() {
        // Open twice — the backfill UPDATE should run cleanly both times.
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("hist.db");
        let s1 = SqliteStore::open(&p, None).unwrap();
        s1.record_transition("/p", "/p", "a", "b").await.unwrap();
        let t1 = s1.get_transitions("/p", "a").await.unwrap()[0].last_seen;
        drop(s1);

        let s2 = SqliteStore::open(&p, None).unwrap();
        let t2 = s2.get_transitions("/p", "a").await.unwrap()[0].last_seen;
        // Backfill should NOT clobber already-set last_seen on re-open.
        assert_eq!(t1, t2, "last_seen must survive a re-open");
    }

    #[tokio::test]
    async fn test_record_transition_bulk_increments_in_one_call() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record_transition_bulk("/p", "/p", "cargo build", "cargo test", 5)
            .await
            .unwrap();
        store
            .record_transition_bulk("/p", "/p", "cargo build", "cargo test", 3)
            .await
            .unwrap();
        let t = store.get_transitions("/p", "cargo build").await.unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].count, 8);
    }

    #[tokio::test]
    async fn test_prefix_only_search() {
        let store = SqliteStore::open_in_memory().unwrap();
        for cmd in &["git status", "git commit -m 'test'", "git push", "cargo build", "ls -la"] {
            store.save_command(&Command {
                command: cmd.to_string(),
                cwd: "/repo".to_string(),
                repo: Some("/repo".to_string()),
                timestamp: Utc::now(),
                exit_code: 0,
                session_id: "s1".to_string(),
            }).await.unwrap();
        }

        let query = SearchQuery {
            query: "git".to_string(),
            repo: None,
            cwd: None,
            previous_command: None,
            limit: 10,
            candidate_pool_size: Some(200),
            prefix_only: true,
            markov_candidates: Vec::new(),
        };
        let results = store.search_commands(&query).await.unwrap();
        // Only "git *" commands should match
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.command.command.starts_with("git")));

        // Non-prefix query should return nothing via prefix_only
        let query2 = SearchQuery {
            query: "status".to_string(),
            prefix_only: true,
            markov_candidates: Vec::new(),
            ..query
        };
        let results2 = store.search_commands(&query2).await.unwrap();
        assert!(results2.is_empty());
    }
}
