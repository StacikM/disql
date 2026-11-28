//! The interface between DisQL and Discord.
//!
//! [`DiscordRemote`](crate::discord::DiscordRemote) is the real one. [`MockRemote`](crate::mock::MockRemote)
//! keeps everything in memory. It's used for tests and for `disql repl --offline`.
//!
//! How a database is laid out on a Discord server:
//!
//! ```text
//! 📁 DisQL: main                  ← category = the database
//!    💬 _disql                    ← forum with DisQL's own records, one post each:
//!        📌 schemas               ←   one message per table (its schema as JSON)
//!        📌 triggers / procedures ←   one message per trigger / procedure
//!        📌 journal               ←   transactions being written right now (crash recovery)
//!        📌 lock                  ←   which DisQL instance is running this database
//!    💬 users                     ← forum = a table
//!        📄 page 1                ← post = a page of rows (rows are spread over pages
//!        📄 page 2                    so writes go in parallel)
//!            {"id":1,"name":"bob"}  ← message = a row
//! ```

use crate::error::Result;
use async_trait::async_trait;

/// A Discord snowflake ID (channel, thread or message).
pub type Id = u64;

/// The posts in the `_disql` forum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetaKind {
    Schemas,
    Triggers,
    Procedures,
    Journal,
    Lock,
    Backups,
}

impl MetaKind {
    pub const ALL: [MetaKind; 6] = [
        MetaKind::Schemas,
        MetaKind::Triggers,
        MetaKind::Procedures,
        MetaKind::Journal,
        MetaKind::Lock,
        MetaKind::Backups,
    ];

    /// The post's title in the `_disql` forum.
    pub fn title(self) -> &'static str {
        match self {
            MetaKind::Schemas => "schemas",
            MetaKind::Triggers => "triggers",
            MetaKind::Procedures => "procedures",
            MetaKind::Journal => "journal",
            MetaKind::Lock => "lock",
            MetaKind::Backups => "backups",
        }
    }
}

/// A message, with its text. If the text was too long and went into an attachment,
/// this is the attachment's contents.
#[derive(Debug, Clone)]
pub struct Record {
    pub id: Id,
    pub body: String,
    /// True if one of DisQL's own bots wrote it. People can only edit their own messages,
    /// so DisQL has to replace (not edit) rows a person wrote.
    pub own: bool,
}

/// A page of rows (a forum post in a table's forum).
#[derive(Debug, Clone)]
pub struct PageSnapshot {
    pub thread: Id,
    pub full: bool,
    pub rows: Vec<Record>,
}

/// A table's forum channel.
#[derive(Debug, Clone)]
pub struct TableSnapshot {
    pub channel: Id,
    pub name: String,
    pub pages: Vec<PageSnapshot>,
}

/// Everything DisQL reads from Discord when it starts.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Messages in each `_disql` post (thread ID, messages).
    pub meta: Vec<(MetaKind, Id, Vec<Record>)>,
    pub tables: Vec<TableSnapshot>,
}

impl Snapshot {
    pub fn meta_thread(&self, kind: MetaKind) -> Option<(Id, &[Record])> {
        self.meta
            .iter()
            .find(|(k, _, _)| *k == kind)
            .map(|(_, id, records)| (*id, records.as_slice()))
    }
}

/// Everything DisQL needs Discord to do.
///
/// `bot` picks which bot token sends the request (`0..bot_count()`). Each bot has its own
/// rate limits, so spreading writes over several bots makes them faster.
#[async_trait]
pub trait Remote: Send + Sync {
    /// Finds (creating if needed) the database's category and `_disql` forum, then reads
    /// all of it.
    async fn load(&self) -> Result<Snapshot>;

    /// Creates a forum channel for a new table. Returns its ID.
    async fn create_table(&self, name: &str, topic: &str) -> Result<Id>;
    /// Renames a table's forum and/or changes its description.
    async fn update_table(&self, channel: Id, name: &str, topic: &str) -> Result<()>;
    /// Deletes a table's forum and every row in it.
    async fn drop_table(&self, channel: Id) -> Result<()>;

    /// Creates a new page (forum post) in a table. Returns the thread ID.
    async fn create_page(&self, table: Id, title: &str) -> Result<Id>;
    /// Tags a page as full (or not), so people browsing can tell which pages are still filling up.
    async fn set_page_full(&self, table: Id, page: Id, full: bool) -> Result<()>;

    /// Posts a message in a thread. Text over Discord's limit goes into an attachment.
    async fn send(&self, bot: usize, thread: Id, body: &str) -> Result<Id>;
    /// Edits a message one of DisQL's bots wrote.
    async fn edit(&self, bot: usize, thread: Id, message: Id, body: &str) -> Result<()>;
    /// Deletes a message.
    async fn delete(&self, bot: usize, thread: Id, message: Id) -> Result<()>;

    /// Posts a message in any channel (for `NOTIFY` triggers). `channel` is a name or ID.
    async fn notify(&self, channel: &str, text: &str) -> Result<()>;

    /// Posts a message with a file attached (for backups). Returns the message ID.
    async fn send_file(&self, thread: Id, text: &str, file_name: &str, data: Vec<u8>)
    -> Result<Id>;

    /// How many bot tokens are configured.
    fn bot_count(&self) -> usize {
        1
    }
}
