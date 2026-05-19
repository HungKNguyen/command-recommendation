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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendChoice {
    Sqlite,
    Mongodb,
}

impl Default for BackendChoice {
    fn default() -> Self {
        Self::Sqlite
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_backend")]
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

    #[serde(default = "default_embedding_weight")]
    pub embedding_weight: f64,

    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
}

fn default_backend() -> BackendChoice {
    BackendChoice::Sqlite
}

fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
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

fn default_embedding_weight() -> f64 {
    2.0
}

fn default_debounce_ms() -> u64 {
    100
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            sqlite_db_path: default_sqlite_path(),
            mongodb_connection_string: None,
            mongodb_database_name: default_mongodb_database_name(),
            socket_path: default_socket_path(),
            keybinding: default_keybinding(),
            embedding_weight: default_embedding_weight(),
            debounce_ms: default_debounce_ms(),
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
        assert!((config.embedding_weight - 2.0).abs() < f64::EPSILON);
        assert_eq!(config.debounce_ms, 100);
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
    fn test_parse_toml_embedding_weight() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
backend = "mongodb"
mongodb_connection_string = "mongodb+srv://user:pass@cluster.example.com/db"
embedding_weight = 3.5
"#
        )
        .unwrap();

        let config = Config::load_from(f.path()).unwrap();
        assert!((config.embedding_weight - 3.5).abs() < f64::EPSILON);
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
}
