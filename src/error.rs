//! Error type used across DisQL.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DisqlError {
    /// An error from the SQL engine (bad SQL, type mismatch, missing table...).
    #[error("{}", friendly_sql_error(.0))]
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

/// GlueSQL's errors, reworded where they show internal names (like `I64(4)` for the number 4).
pub fn friendly_sql_error(e: &gluesql_core::error::Error) -> String {
    use gluesql_core::{error::Error, executor::ValidateError};
    match e {
        Error::Validate(ValidateError::DuplicateEntryOnPrimaryKeyField(key)) => format!(
            "a row with primary key {} already exists",
            plain_values(&format!("{key:?}"))
        ),
        Error::Validate(ValidateError::DuplicateEntryOnUniqueField(value, column)) => format!(
            "another row already has {} in column `{column}`, which must be unique",
            plain_values(&format!("{value:?}"))
        ),
        Error::Parser(msg) => format!("syntax error: {}", parser_message(msg)),
        other => plain_values(&other.to_string()),
    }
}

/// `ParserError("Unsupported statement REPLACE at Line: 1, Column: 9")` → the text inside.
fn parser_message(msg: &str) -> String {
    let inner = msg
        .trim()
        .strip_prefix("ParserError(")
        .or_else(|| msg.trim().strip_prefix("TokenizerError("))
        .and_then(|m| m.strip_suffix(')'))
        .unwrap_or(msg)
        .trim()
        .trim_end_matches(',')
        .trim();
    let inner = inner
        .strip_prefix('"')
        .and_then(|m| m.strip_suffix('"'))
        .unwrap_or(inner);
    inner.replace("\\\"", "\"")
}

/// Turns Rust debug output of SQL values into plain values: `I64(4)` → `4`, `Str("a")` → `'a'`.
pub fn plain_values(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:I8|I16|I32|I64|I128|U8|U16|U32|U64|U128|F32|F64|Decimal|Bool|OrderedFloat)\(([^()]*)\)").unwrap()
    });
    static TEXT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\bStr\("((?:[^"\\]|\\.)*)"\)"#).unwrap());
    let mut out = text.to_owned();
    // Twice, for nested ones like F64(OrderedFloat(1.5)).
    for _ in 0..2 {
        out = NUMBER.replace_all(&out, "$1").into_owned();
    }
    TEXT.replace_all(&out, "'$1'").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_errors() {
        assert_eq!(
            plain_values("duplicate entry 'I64(4)'"),
            "duplicate entry '4'"
        );
        assert_eq!(
            plain_values(r#"non-numeric values Str("a") + I32(1)"#),
            "non-numeric values 'a' + 1"
        );
        assert_eq!(plain_values("F64(OrderedFloat(1.5))"), "1.5");
        assert_eq!(
            parser_message(
                "ParserError(\n    \"Unsupported statement REPLACE at Line: 1, Column: 9\",\n)"
            ),
            "Unsupported statement REPLACE at Line: 1, Column: 9"
        );
    }
}
