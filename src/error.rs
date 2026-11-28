//! Error type used across DisQL.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DisqlError {
    /// An error from the SQL engine (bad SQL, type mismatch, missing table...).
    #[error("{0}")]
    Sql(#[from] gluesql_core::error::Error),

    /// A row stored in Discord couldn't be read.
    #[error("bad row: {0}")]
    Row(String),

    /// Talking to Discord failed.
    #[error("discord: {0}")]
    Discord(String),

    /// A DisQL command (triggers, procedures...) was written wrong.
    #[error("{0}")]
    Command(String),

    /// Bad configuration.
    #[error("config: {0}")]
    Config(String),
}

impl DisqlError {
    pub fn discord(e: impl std::fmt::Display) -> Self {
        Self::Discord(e.to_string())
    }
}

pub type Result<T, E = DisqlError> = std::result::Result<T, E>;
