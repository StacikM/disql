//! `disql.toml`, the settings file.
//!
//! ```toml
//! guild_id = 123456789012345678   # the Discord server (right click it → Copy Server ID)
//! database = "main"               # category name will be "DisQL: main"
//! token = "your-bot-token"
//!
//! [postgres]
//! listen = "127.0.0.1:5432"
//! user = "disql"
//! password = "change-me"
//! ```
//!
//! Instead of putting the token in the file, you can set `DISQL_TOKEN`.
//! `DISQL_GUILD_ID`, `DISQL_DATABASE` and `DISQL_PG_PASSWORD` work too.

use crate::error::{DisqlError, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub guild_id: u64,
    #[serde(default = "default_database")]
    pub database: String,
    /// The bot's token.
    #[serde(default)]
    pub token: String,
    /// Older versions took a list of tokens. Only the first one is used now.
    #[serde(default, skip_serializing)]
    tokens: Vec<String>,
    /// Rows per page before it's marked full.
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    /// Pages per table taking new rows at the same time.
    #[serde(default = "default_write_pages")]
    pub write_pages: usize,
    #[serde(default)]
    pub postgres: PostgresConfig,
    #[serde(default)]
    pub discord_commands: CommandsConfig,
    #[serde(default)]
    pub access: AccessConfig,
    /// Check GitHub for a newer DisQL on startup (it only prints a note; it never updates by itself).
    #[serde(default = "yes")]
    pub check_updates: bool,
    #[serde(default)]
    pub backups: crate::backup::BackupConfig,
    #[serde(default)]
    pub http: crate::http::HttpConfig,
    #[serde(default)]
    pub encryption: EncryptionConfig,
}

/// Encryption of row messages on Discord. See [`crate::crypto`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 32 bytes, base64. `DISQL_KEY` overrides it.
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub old_keys: Vec<String>,
}

/// Who can see the database's channels on Discord.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessConfig {
    /// Hide the database's category from everyone except the bots and the roles/users below.
    /// Server admins can always see every channel; Discord doesn't allow hiding from them.
    #[serde(default = "yes")]
    pub private: bool,
    /// Role IDs that can see (and hand-edit) the database.
    #[serde(default)]
    pub roles: Vec<u64>,
    /// User IDs that can see (and hand-edit) the database.
    #[serde(default)]
    pub users: Vec<u64>,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            private: true,
            roles: Vec::new(),
            users: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    /// Run the Postgres server in `disql serve`.
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_user")]
    pub user: String,
    /// Leave empty to allow connecting without a password (only do that on 127.0.0.1).
    #[serde(default)]
    pub password: String,
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: default_listen(),
            user: default_user(),
            password: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandsConfig {
    /// Register `/sql`, `/call`, `/tables`, `/describe` and the "Edit row" menu.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// If not empty, only these user IDs may use the commands. Otherwise anyone with
    /// "Manage Server" can (change that in Server Settings → Integrations).
    #[serde(default)]
    pub allowed_users: Vec<u64>,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_users: Vec::new(),
        }
    }
}

fn yes() -> bool {
    true
}
fn default_database() -> String {
    "main".into()
}
fn default_page_size() -> usize {
    500
}
fn default_write_pages() -> usize {
    4
}
fn default_listen() -> String {
    "127.0.0.1:5432".into()
}
fn default_user() -> String {
    "disql".into()
}

impl Config {
    /// Reads the file if it exists, then applies environment variables.
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Config = if path.exists() {
            let text = std::fs::read_to_string(path)
                .map_err(|e| DisqlError::Config(format!("can't read {}: {e}", path.display())))?;
            toml::from_str(&text)
                .map_err(|e| DisqlError::Config(format!("{}: {e}", path.display())))?
        } else {
            toml::from_str("").expect("defaults")
        };

        // Older configs: `tokens = [...]`. DisQL uses a single bot now, because using several
        // bots to get past one bot's rate limits goes against Discord's developer policy.
        if config.token.trim().is_empty()
            && let Some(first) = config.tokens.first()
        {
            config.token = first.clone();
        }
        if config.tokens.len() > 1 {
            tracing::warn!(
                "disql.toml lists {} bot tokens; DisQL now uses only the first one \
                 (Discord's developer policy doesn't allow getting around rate limits with extra bots). \
                 Replace `tokens = [...]` with `token = \"...\"` to silence this",
                config.tokens.len()
            );
        }
        config.tokens.clear();
        // DISQL_TOKENS is the old name; with a comma-separated list, the first token is used.
        let env_token = std::env::var("DISQL_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| std::env::var("DISQL_TOKENS").ok());
        if let Some(token) = env_token.filter(|t| !t.trim().is_empty()) {
            config.token = token.split(',').next().unwrap_or("").trim().to_owned();
        }
        config.token = config.token.trim().trim_start_matches("Bot ").to_owned();
        if let Ok(id) = std::env::var("DISQL_GUILD_ID") {
            config.guild_id = id
                .trim()
                .parse()
                .map_err(|_| DisqlError::Config("DISQL_GUILD_ID must be a number".into()))?;
        }
        if let Ok(db) = std::env::var("DISQL_DATABASE") {
            config.database = db;
        }
        if let Ok(pw) = std::env::var("DISQL_PG_PASSWORD") {
            config.postgres.password = pw;
        }
        // Docker sets these, so the servers listen outside the container.
        if let Ok(listen) = std::env::var("DISQL_PG_LISTEN") {
            config.postgres.listen = listen;
        }
        if let Ok(listen) = std::env::var("DISQL_HTTP_LISTEN") {
            config.http.listen = listen;
        }
        if let Ok(key) = std::env::var("DISQL_KEY")
            && !key.trim().is_empty()
        {
            config.encryption.key = key;
        }
        Ok(config)
    }

    /// Checks the settings needed to connect to Discord.
    pub fn check_discord(&self) -> Result<()> {
        if self.token.is_empty() {
            return Err(DisqlError::Config(
                "no bot token: run `disql setup`, add `token = \"...\"` to disql.toml, or set DISQL_TOKEN"
                    .into(),
            ));
        }
        if self.guild_id == 0 {
            return Err(DisqlError::Config(
                "no server: add `guild_id = ...` to disql.toml or set DISQL_GUILD_ID".into(),
            ));
        }
        if self.database.trim().is_empty() || self.database.chars().count() > 80 {
            return Err(DisqlError::Config(
                "database name must be 1-80 characters".into(),
            ));
        }
        Ok(())
    }

    /// The encryption settings, ready to use.
    pub fn cipher(&self) -> Result<crate::crypto::Cipher> {
        let e = &self.encryption;
        crate::crypto::Cipher::new(e.enabled, Some(&e.key), &e.old_keys)
    }

    pub fn sync_config(&self) -> crate::SyncConfig {
        crate::SyncConfig {
            page_size: self.page_size.max(1),
            write_pages: self.write_pages.max(1),
        }
    }
}

/// A starting `disql.toml`, written by `disql init`.
pub const EXAMPLE: &str = r#"# DisQL settings. See README.md for how to make a bot and get these values.

# The Discord server to store the database on (right click the server → Copy Server ID;
# turn on Developer Mode in Discord's Advanced settings first).
guild_id = 0

# The database's name. Its category on the server is called "DisQL: <name>".
database = "main"

# The bot's token (Developer Portal → your app → Bot → Reset Token). Keep it secret!
# You can leave this empty and set DISQL_TOKEN="..." instead.
token = ""

# Rows per page (forum post) before DisQL starts a new one.
page_size = 500
# How many pages per table get new rows at the same time.
write_pages = 4

# Look for a newer DisQL on startup. It only prints a note; run `disql update` to install it.
check_updates = true

[postgres]
# Run the Postgres server in `disql serve`.
enabled = true
# Where `disql serve` listens for Postgres clients (psql, DBeaver, any Postgres library).
listen = "127.0.0.1:5432"
user = "disql"
# Leave empty for no password (fine on 127.0.0.1, not on a public address).
password = ""

[access]
# Hide the database from everyone on the server except the bots and the roles/users below.
# (Server admins can always see every channel; Discord doesn't allow hiding from them.)
private = true
# Role IDs that can see the database (right click a role → Copy Role ID).
roles = []
# User IDs that can see the database.
users = []

[backups]
# Back up the whole database automatically while DisQL runs.
enabled = true
# Hours between backups.
every_hours = 24
# How many backups to keep (in the folder and on Discord each).
keep = 7
# Folder for the .sql backup files ("" = don't save files).
folder = "backups"
# Also post a compressed copy in the _disql forum's "backups" post.
discord = true

[encryption]
# Scramble every row message on Discord, so only DisQL (with the key below) can read them.
# Turn it on with `disql encrypt`, off with `disql decrypt`, new key with `disql rekey`.
# KEEP A COPY OF THE KEY SOMEWHERE SAFE: without it, encrypted rows can't be read.
enabled = false
key = ""
# Older keys, still used to read rows written before a rekey.
old_keys = []

[http]
# A web API that `disql serve` runs next to the Postgres server: POST /query with SQL,
# REST endpoints per table (/tables/users), and POST /call/<procedure>. See README.md.
enabled = true
listen = "127.0.0.1:8080"
# Websites allowed to call the API from a browser, like "https://mysite.com" ("*" = any site).
cors_origins = []
# API keys are added with `disql settings` → HTTP API keys. Only a hash of each key is stored here.

[discord_commands]
# Slash commands: /sql, /call, /tables, /describe, and "Edit row" in a message's Apps menu.
enabled = true
# Only these Discord user IDs can use them. Empty = anyone with "Manage Server".
allowed_users = []
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_token_lists_still_work() {
        let dir = std::env::temp_dir().join(format!("disql-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disql.toml");
        std::fs::write(&path, "guild_id = 1\ntokens = [\"first\", \"second\"]\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.token, "first");
        std::fs::write(&path, "guild_id = 1\ntoken = \"Bot only\"\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().token, "only");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn example_config_parses() {
        let config: Config = toml::from_str(EXAMPLE).unwrap();
        assert!(config.access.private);
        assert!(config.check_updates);
    }
}
