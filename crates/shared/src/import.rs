use chrono::{DateTime, TimeZone, Utc};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;

use crate::storage::{HistoryStore, StorageError};
use crate::types::Command;

/// Shell type for history import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellType {
    Zsh,
    Bash,
    Fish,
}

/// Result of an import operation.
#[derive(Debug)]
pub struct ImportResult {
    pub total_parsed: usize,
    pub imported: usize,
    pub skipped_duplicates: usize,
}

/// Auto-detect which shell history files exist on the system.
pub fn detect_history_files() -> Vec<(ShellType, PathBuf)> {
    let mut found = Vec::new();
    if let Some(home) = dirs::home_dir() {
        let zsh = home.join(".zsh_history");
        if zsh.exists() {
            found.push((ShellType::Zsh, zsh));
        }
        let bash = home.join(".bash_history");
        if bash.exists() {
            found.push((ShellType::Bash, bash));
        }
    }
    let fish = fish_history_path();
    if fish.exists() {
        found.push((ShellType::Fish, fish));
    }
    found
}

fn fish_history_path() -> PathBuf {
    if let Some(data) = dirs::data_local_dir() {
        data.join("fish").join("fish_history")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".local/share/fish/fish_history")
    } else {
        PathBuf::from("~/.local/share/fish/fish_history")
    }
}

/// Parse a zsh history file (extended format or plain).
///
/// Extended format lines look like: `: 1234567890:0;command text`
/// Plain format is just one command per line.
pub fn parse_zsh_history<R: Read>(reader: R) -> Vec<(String, Option<DateTime<Utc>>)> {
    let buf = BufReader::new(reader);
    let mut results = Vec::new();
    let mut continuation: Option<(String, Option<DateTime<Utc>>)> = None;

    for line_result in buf.lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };

        // Check for extended history format: `: timestamp:duration;command`
        if let Some(parsed) = parse_zsh_extended_line(&line) {
            // Flush any pending continuation
            if let Some(cont) = continuation.take() {
                if !cont.0.trim().is_empty() {
                    results.push(cont);
                }
            }
            continuation = Some(parsed);
        } else if !line.trim().is_empty() {
            if let Some(ref mut cont) = continuation {
                // Continuation of a multi-line command
                cont.0.push('\n');
                cont.0.push_str(&line);
            } else {
                // Plain format: just the command
                results.push((line, None));
            }
        }
    }

    // Flush last entry
    if let Some(cont) = continuation {
        if !cont.0.trim().is_empty() {
            results.push(cont);
        }
    }

    results
}

fn parse_zsh_extended_line(line: &str) -> Option<(String, Option<DateTime<Utc>>)> {
    // Format: `: 1234567890:0;command text`
    let line = line.strip_prefix(": ")?;
    let colon_pos = line.find(':')?;
    let timestamp_str = &line[..colon_pos];
    let rest = &line[colon_pos + 1..];
    let semi_pos = rest.find(';')?;
    let command = &rest[semi_pos + 1..];

    let ts = timestamp_str
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|secs| Utc.timestamp_opt(secs, 0).single());

    Some((command.to_string(), ts))
}

/// Parse a bash history file (one command per line, no timestamps by default).
pub fn parse_bash_history<R: Read>(reader: R) -> Vec<(String, Option<DateTime<Utc>>)> {
    let buf = BufReader::new(reader);
    let mut results = Vec::new();
    let mut pending_ts: Option<DateTime<Utc>> = None;

    for line_result in buf.lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };

        // Bash HISTTIMEFORMAT lines start with #timestamp
        if let Some(ts_str) = line.strip_prefix('#') {
            if let Ok(secs) = ts_str.trim().parse::<i64>() {
                pending_ts = Utc.timestamp_opt(secs, 0).single();
                continue;
            }
        }

        if !line.trim().is_empty() {
            results.push((line, pending_ts.take()));
        }
    }

    results
}

/// Parse a fish history file.
///
/// Fish history format:
/// ```text
/// - cmd: some command
///   when: 1234567890
/// ```
pub fn parse_fish_history<R: Read>(reader: R) -> Vec<(String, Option<DateTime<Utc>>)> {
    let buf = BufReader::new(reader);
    let mut results = Vec::new();
    let mut current_cmd: Option<String> = None;
    let mut current_ts: Option<DateTime<Utc>> = None;

    for line_result in buf.lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };

        if let Some(cmd) = line.strip_prefix("- cmd: ") {
            // Flush previous entry
            if let Some(c) = current_cmd.take() {
                if !c.trim().is_empty() {
                    results.push((c, current_ts.take()));
                }
            }
            current_cmd = Some(cmd.to_string());
            current_ts = None;
        } else if let Some(when) = line.strip_prefix("  when: ") {
            if let Ok(secs) = when.trim().parse::<i64>() {
                current_ts = Utc.timestamp_opt(secs, 0).single();
            }
        }
        // Ignore other lines (paths, etc.)
    }

    // Flush last entry
    if let Some(c) = current_cmd {
        if !c.trim().is_empty() {
            results.push((c, current_ts));
        }
    }

    results
}

/// Import parsed commands into a HistoryStore.
///
/// Uses a deduplicate set of (command_text, timestamp_rfc3339) to ensure idempotency.
/// Commands are imported with no repo/cwd context and a synthetic session ID.
pub async fn import_commands(
    store: &dyn HistoryStore,
    entries: Vec<(String, Option<DateTime<Utc>>)>,
    existing_commands: &HashSet<(String, String)>,
) -> Result<ImportResult, StorageError> {
    let session_id = format!("import-{}", uuid::Uuid::new_v4());
    let total_parsed = entries.len();
    let mut imported = 0usize;
    let mut skipped = 0usize;

    for (cmd_text, ts) in entries {
        let timestamp = ts.unwrap_or_else(Utc::now);
        let key = (cmd_text.clone(), timestamp.to_rfc3339());

        if existing_commands.contains(&key) {
            skipped += 1;
            continue;
        }

        let command = Command {
            command: cmd_text,
            cwd: String::new(),
            repo: None,
            timestamp,
            exit_code: 0,
            session_id: session_id.clone(),
        };

        store.save_command(&command).await?;
        imported += 1;
    }

    Ok(ImportResult {
        total_parsed,
        imported,
        skipped_duplicates: skipped,
    })
}

/// Fetch existing (command, timestamp) pairs from the store for dedup.
/// Queries all commands with empty cwd (the import signature) to build the dedup set.
pub async fn build_dedup_set(store: &dyn HistoryStore) -> Result<HashSet<(String, String)>, StorageError> {
    store.get_imported_commands().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_zsh_extended_history() {
        let input = b": 1700000000:0;echo hello\n: 1700000001:0;git status\n";
        let results = parse_zsh_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "echo hello");
        assert!(results[0].1.is_some());
        assert_eq!(results[0].1.unwrap().timestamp(), 1700000000);
        assert_eq!(results[1].0, "git status");
    }

    #[test]
    fn test_parse_zsh_plain_history() {
        let input = b"echo hello\ngit status\n";
        let results = parse_zsh_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "echo hello");
        assert!(results[0].1.is_none());
    }

    #[test]
    fn test_parse_zsh_multiline_command() {
        let input = b": 1700000000:0;for i in 1 2 3\ndo echo $i\ndone\n: 1700000001:0;ls\n";
        let results = parse_zsh_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert!(results[0].0.contains("for i in 1 2 3"));
        assert!(results[0].0.contains("do echo $i"));
        assert!(results[0].0.contains("done"));
        assert_eq!(results[1].0, "ls");
    }

    #[test]
    fn test_parse_bash_history() {
        let input = b"echo hello\ngit status\nls -la\n";
        let results = parse_bash_history(&input[..]);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, "echo hello");
        assert!(results[0].1.is_none());
    }

    #[test]
    fn test_parse_bash_history_with_timestamps() {
        let input = b"#1700000000\necho hello\n#1700000001\ngit status\n";
        let results = parse_bash_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "echo hello");
        assert!(results[0].1.is_some());
        assert_eq!(results[0].1.unwrap().timestamp(), 1700000000);
        assert_eq!(results[1].0, "git status");
        assert!(results[1].1.is_some());
    }

    #[test]
    fn test_parse_fish_history() {
        let input = b"- cmd: echo hello\n  when: 1700000000\n- cmd: git status\n  when: 1700000001\n";
        let results = parse_fish_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "echo hello");
        assert!(results[0].1.is_some());
        assert_eq!(results[0].1.unwrap().timestamp(), 1700000000);
        assert_eq!(results[1].0, "git status");
    }

    #[test]
    fn test_parse_fish_history_no_timestamp() {
        let input = b"- cmd: echo hello\n- cmd: git status\n";
        let results = parse_fish_history(&input[..]);
        assert_eq!(results.len(), 2);
        assert!(results[0].1.is_none());
    }

    #[test]
    fn test_parse_empty_inputs() {
        assert!(parse_zsh_history(&b""[..]).is_empty());
        assert!(parse_bash_history(&b""[..]).is_empty());
        assert!(parse_fish_history(&b""[..]).is_empty());
    }

    #[test]
    fn test_parse_zsh_skips_blank_lines() {
        let input = b"\n\n: 1700000000:0;echo hello\n\n";
        let results = parse_zsh_history(&input[..]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "echo hello");
    }

    #[tokio::test]
    async fn test_import_commands_basic() {
        let store = crate::storage::sqlite::SqliteStore::open_in_memory().unwrap();
        let entries = vec![
            ("echo hello".to_string(), Some(Utc::now())),
            ("git status".to_string(), None),
        ];
        let dedup = HashSet::new();
        let result = import_commands(&store, entries, &dedup).await.unwrap();
        assert_eq!(result.total_parsed, 2);
        assert_eq!(result.imported, 2);
        assert_eq!(result.skipped_duplicates, 0);
    }

    #[tokio::test]
    async fn test_import_commands_dedup() {
        let ts = Utc::now();
        let store = crate::storage::sqlite::SqliteStore::open_in_memory().unwrap();
        let mut dedup = HashSet::new();
        dedup.insert(("echo hello".to_string(), ts.to_rfc3339()));

        let entries = vec![
            ("echo hello".to_string(), Some(ts)),
            ("git status".to_string(), None),
        ];
        let result = import_commands(&store, entries, &dedup).await.unwrap();
        assert_eq!(result.imported, 1);
        assert_eq!(result.skipped_duplicates, 1);
    }

    #[tokio::test]
    async fn test_build_dedup_set_returns_imported_commands() {
        let store = crate::storage::sqlite::SqliteStore::open_in_memory().unwrap();

        // Import some commands (empty cwd)
        let ts = Utc::now();
        let entries = vec![
            ("echo hello".to_string(), Some(ts)),
            ("git status".to_string(), Some(ts)),
        ];
        let dedup = HashSet::new();
        import_commands(&store, entries, &dedup).await.unwrap();

        // build_dedup_set should now find them
        let set = build_dedup_set(&store).await.unwrap();
        assert_eq!(set.len(), 2);
        assert!(set.contains(&("echo hello".to_string(), ts.to_rfc3339())));
        assert!(set.contains(&("git status".to_string(), ts.to_rfc3339())));
    }

    #[tokio::test]
    async fn test_reimport_is_idempotent() {
        let store = crate::storage::sqlite::SqliteStore::open_in_memory().unwrap();
        let ts = Utc::now();

        let entries = vec![
            ("echo hello".to_string(), Some(ts)),
            ("git status".to_string(), Some(ts)),
        ];

        // First import
        let dedup1 = build_dedup_set(&store).await.unwrap();
        let result1 = import_commands(&store, entries.clone(), &dedup1).await.unwrap();
        assert_eq!(result1.imported, 2);
        assert_eq!(result1.skipped_duplicates, 0);

        // Second import — should skip all duplicates
        let dedup2 = build_dedup_set(&store).await.unwrap();
        let result2 = import_commands(&store, entries, &dedup2).await.unwrap();
        assert_eq!(result2.imported, 0);
        assert_eq!(result2.skipped_duplicates, 2);

        // Total count should still be 2
        assert_eq!(store.count_commands().await.unwrap(), 2);
    }
}
