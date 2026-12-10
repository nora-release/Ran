use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RanError {
    #[error("could not find ran.toml starting from {0}")]
    ConfigNotFound(PathBuf),

    #[error("failed to read config {path}: {source}")]
    ConfigRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse config {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    #[error("invalid config: {0}")]
    InvalidConfig(String),

    #[error("unknown plugin '{0}'")]
    UnknownPlugin(String),

    #[error("dependency cycle detected involving target '{0}'")]
    DependencyCycle(String),

    #[error("target '{target}' depends on unknown target '{dependency}'")]
    UnknownDependency { target: String, dependency: String },

    #[error("unknown target '{0}'")]
    UnknownTarget(String),

    #[error("invalid glob pattern '{pattern}': {source}")]
    InvalidGlob {
        pattern: String,
        #[source]
        source: Box<globset::Error>,
    },

    #[error("plugin '{plugin}' failed: {message}")]
    Plugin { plugin: String, message: String },

    #[error("not ready: {0}")]
    NotReady(String),

    #[error("watcher error: {0}")]
    Watcher(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, RanError>;
