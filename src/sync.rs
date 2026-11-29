//! Moving data between the in-memory copy and Discord.
//!
//! [`load_state`] builds the in-memory database from what's on Discord when DisQL starts.
//! [`flush`] writes everything marked dirty back to Discord.

use crate::{
    codec,
    error::{DisqlError, Result},
    remote::{Id, MetaKind, Remote, Snapshot},
    storage::{DiscordStorage, Loc, Page, State, TableId, TableState},
};
use futures::future::join_all;
use gluesql_core::data::{CustomFunction, Key, Schema};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use tracing::{debug, warn};

/// Settings for how rows are spread over pages.
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// A page is marked full and stops getting new rows after this many.
    pub page_size: usize,
    /// How many pages per table take new rows at the same time. Discord rate-limits each
    /// thread separately, so more pages means faster inserts.
    pub write_pages: usize,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            page_size: 500,
            write_pages: 4,
        }
    }
}

/// The IDs of the posts in the `_disql` forum.
#[derive(Debug, Clone, Default)]
pub struct MetaThreads(pub HashMap<MetaKind, Id>);

impl MetaThreads {
    pub fn get(&self, kind: MetaKind) -> Result<Id> {
        self.0
            .get(&kind)
            .copied()
            .ok_or_else(|| DisqlError::Discord(format!("missing _disql/{} post", kind.title())))
    }
}

/// A message in `_disql/schemas`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SchemaRecord {
    Table { channel: Id, schema: Schema },
    Functions { functions: Vec<CustomFunction> },
}

/// A message in `_disql/journal`: a transaction that is being written.
/// If DisQL crashes halfway, the next start finishes it.
#[derive(Debug, Serialize, Deserialize)]
pub struct JournalRecord {
    pub rows: Vec<JournalRow>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JournalRow {
    pub table: String,
    /// The primary key, for tables that have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<Key>,
    /// The message that held the row before, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Id>,
    /// The row's new contents, or `None` if it was deleted.
    pub row: Option<String>,
}

/// Something odd found while loading.
#[derive(Debug, Clone)]
pub struct LoadWarning {
    pub thread: Id,
    pub message: Option<Id>,
    pub text: String,
}

/// What [`load_state`] found.
#[derive(Debug, Default)]
pub struct Loaded {
    pub state: State,
    pub meta: MetaThreads,
    pub warnings: Vec<LoadWarning>,
    /// Old copies of rows that a newer message replaced (left over from a crash). They should be deleted.
    pub stale: Vec<(Id, Id)>,
    /// Schema messages for tables whose forum was deleted while DisQL was off.
    pub orphan_schemas: Vec<Id>,
    /// Rows whose message doesn't match the encryption setting; they're marked to be rewritten.
    pub rewrite: usize,
}

/// Builds the in-memory database from what was read from Discord.
pub fn load_state(
    snap: &Snapshot,
    cipher: std::sync::Arc<crate::crypto::Cipher>,
) -> Result<Loaded> {
    let mut out = Loaded::default();
    out.state.cipher = cipher;
    for (kind, id, _) in &snap.meta {
        out.meta.0.insert(*kind, *id);
    }
    let (schema_thread, schema_records) = snap
        .meta_thread(MetaKind::Schemas)
        .ok_or_else(|| DisqlError::Discord("missing _disql/schemas post".into()))?;

    for record in schema_records {
        let parsed: SchemaRecord = match serde_json::from_str(codec::strip_code_block(&record.body))
        {
            Ok(r) => r,
            Err(e) => {
                out.warnings.push(LoadWarning {
                    thread: schema_thread,
                    message: Some(record.id),
                    text: format!("unreadable schema message: {e}"),
                });
                continue;
            }
        };
        match parsed {
            SchemaRecord::Functions { functions } => {
                out.state.functions_message = Some(record.id);
                for f in functions {
                    out.state.functions.insert(f.func_name.to_uppercase(), f);
                }
            }
            SchemaRecord::Table { channel, schema } => {
                let Some(snapshot) = snap.tables.iter().find(|t| t.channel == channel) else {
                    // Someone deleted the forum while DisQL was off: the table is gone.
                    out.orphan_schemas.push(record.id);
                    continue;
                };
                if out.state.names.contains_key(&schema.table_name) {
                    out.warnings.push(LoadWarning {
                        thread: schema_thread,
                        message: Some(record.id),
                        text: format!(
                            "two tables named `{}`, ignoring this one",
                            schema.table_name
                        ),
                    });
                    continue;
                }
                let id = out.state.next_id();
                let mut table = TableState::new(id, schema);
                table.channel = Some(channel);
                table.schema_message = Some(record.id);
                let rewrite = load_rows(&mut table, snapshot, &mut out);
                out.rewrite += rewrite.len();
                out.state.names.insert(table.schema.table_name.clone(), id);
                out.state.tables.insert(id, table);
                for key in rewrite {
                    out.state.dirty_rows.insert((id, key));
                }
            }
        }
    }

    for t in &snap.tables {
        if out.state.table_of_channel(t.channel).is_none() {
            debug!("forum #{} has no DisQL schema, ignoring it", t.name);
        }
    }

    // Rebuild the message → row lookup.
    for table in out.state.tables.values() {
        for (key, loc) in table.locs.iter() {
            out.state
                .by_message
                .insert(loc.message, (table.id, key.clone()));
        }
    }
    Ok(out)
}

/// Reads a table's rows. Returns the keys of rows that should be rewritten to match the
/// encryption setting.
fn load_rows(
    table: &mut TableState,
    snap: &crate::remote::TableSnapshot,
    out: &mut Loaded,
) -> Vec<Key> {
    let cipher = out.state.cipher.clone();
    let mut rewrite = Vec::new();
    // Sort every message by ID (= by time), so if one primary key shows up twice, the newest wins.
    let mut messages = Vec::new();
    for page in &snap.pages {
        table.pages.push(Page {
            thread: page.thread,
            count: 0,
            full: page.full,
        });
        for record in &page.rows {
            messages.push((page.thread, record));
        }
    }
    messages.sort_by_key(|(_, r)| r.id);

    for (thread, record) in messages {
        let opened = match cipher.open(&record.body) {
            Ok(o) => o,
            Err(e) => {
                out.warnings.push(LoadWarning {
                    thread,
                    message: Some(record.id),
                    text: format!("table `{}`: {e}", table.schema.table_name),
                });
                continue;
            }
        };
        let row = match codec::decode_row(&table.schema, &opened.text) {
            Ok(row) => row,
            Err(e) => {
                out.warnings.push(LoadWarning {
                    thread,
                    message: Some(record.id),
                    text: format!("table `{}`: {e}", table.schema.table_name),
                });
                continue;
            }
        };
        let key = match codec::row_key(&table.schema, &row) {
            Ok(Some(key)) => key,
            Ok(None) => Key::U64(record.id),
            Err(e) => {
                out.warnings.push(LoadWarning {
                    thread,
                    message: Some(record.id),
                    text: format!("bad primary key: {e}"),
                });
                continue;
            }
        };
        if let Some(old) = table.locs.get(&key) {
            out.stale.push((old.thread, old.message));
            if let Some(p) = table.pages.iter_mut().find(|p| p.thread == old.thread) {
                p.count -= 1;
            }
        }
        table.rows.insert(key.clone(), row);
        if opened.rewrite {
            rewrite.push(key.clone());
        } else {
            rewrite.retain(|k| *k != key); // a newer copy is already right
        }
        table.locs.insert(
            key,
            Loc {
                thread,
                message: record.id,
                own: record.own,
            },
        );
        if let Some(p) = table.pages.iter_mut().find(|p| p.thread == thread) {
            p.count += 1;
        }
    }
    rewrite
}

/// Re-applies transactions that were being written when DisQL last stopped.
/// Afterwards the affected rows are dirty, so the next [`flush`] finishes writing them.
pub fn replay_journal(state: &mut State, record: &JournalRecord) {
    for entry in &record.rows {
        let Some(table) = state.table(&entry.table) else {
            continue;
        };
        let id = table.id;
        let schema = table.schema.clone();
        let row = match &entry.row {
            Some(text) => match state
                .cipher
                .open(text)
                .and_then(|o| codec::decode_row(&schema, &o.text))
            {
                Ok(row) => Some(row),
                Err(e) => {
                    warn!("journal: skipping unreadable row: {e}");
                    continue;
                }
            },
            None => None,
        };

        let key = if let Some(key) = &entry.key {
            Some(key.clone())
        } else if let Some(message) = entry.message {
            state
                .by_message
                .get(&message)
                .filter(|(t, _)| *t == id)
                .map(|(_, k)| k.clone())
        } else {
            None
        };
        match (key, row) {
            (Some(key), row) => {
                let table = &state.tables[&id];
                if table.rows.get(&key) != row.as_ref() {
                    state.apply_row(id, key, row, false, true);
                }
            }
            (None, Some(row)) => {
                // A new row in a table with no primary key. Only add it if it isn't there yet
                // (it may have been written before the crash).
                let exists = state.tables[&id].rows.values().any(|r| *r == row);
                if !exists {
                    let key = Key::U64(state.next_id());
                    state.apply_row(id, key, Some(row), false, true);
                }
            }
            (None, None) => {}
        }
    }
}

/// A Discord channel name for a table: lowercase, with only letters, numbers, `-` and `_`.
pub fn channel_name(table: &str) -> String {
    let mut name: String = table
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    name.truncate(100);
    if name.is_empty() {
        name = "table".into();
    }
    name
}

/// The forum's description: the table's `CREATE TABLE` statement.
pub fn table_topic(schema: &Schema) -> String {
    let mut topic = format!(
        "DisQL table. Every message in the posts below is one row, as JSON. \
         Post a message to insert, delete one to delete.\n\n{}",
        schema.to_ddl()
    );
    if topic.chars().count() > 4000 {
        topic = topic.chars().take(3997).collect::<String>() + "...";
    }
    topic
}

/// A row: its table and key.
type RowTarget = (TableId, Key);

enum RowOp {
    Send {
        thread: Id,
        body: String,
    },
    Edit {
        loc: Loc,
        body: String,
    },
    /// Rewrite a row a person wrote (DisQL can't edit their message): post a new one and delete theirs.
    Replace {
        thread: Id,
        old: Loc,
        body: String,
    },
    Delete {
        loc: Loc,
    },
}

impl RowOp {
    fn thread(&self) -> Id {
        match self {
            RowOp::Send { thread, .. } | RowOp::Replace { thread, .. } => *thread,
            RowOp::Edit { loc, .. } | RowOp::Delete { loc } => loc.thread,
        }
    }
}

/// Writes everything marked dirty to Discord.
///
/// If a request fails, whatever didn't get written stays dirty, so calling `flush` again retries it.
pub async fn flush(
    storage: &mut DiscordStorage,
    remote: &dyn Remote,
    meta: &MetaThreads,
    cfg: &SyncConfig,
) -> Result<()> {
    let state = &mut storage.state;
    if !state.has_unsynced_changes() {
        return Ok(());
    }

    // 1. Journal. Writing several rows can fail halfway, so note down the whole change first.
    let journal = if state.dirty_rows.len() > 1 {
        let record = journal_record(state);
        let body = serde_json::to_string(&record).map_err(DisqlError::discord)?;
        Some(remote.send(0, meta.get(MetaKind::Journal)?, &body).await?)
    } else {
        None
    };

    // 2. Dropped tables.
    while let Some(table) = state.dropped.front().cloned() {
        if let Some(channel) = table.channel {
            remote.drop_table(channel).await?;
        }
        if let Some(msg) = table.schema_message {
            remote.delete(0, meta.get(MetaKind::Schemas)?, msg).await?;
        }
        for loc in table.locs.values() {
            state.by_message.remove(&loc.message);
        }
        state.dropped.pop_front();
    }

    // 3. New or changed tables.
    let mut dirty_tables: Vec<TableId> = state.dirty_tables.iter().copied().collect();
    dirty_tables.sort();
    for id in dirty_tables {
        let Some(table) = state.tables.get(&id).cloned() else {
            state.dirty_tables.remove(&id);
            continue;
        };
        let name = channel_name(&table.schema.table_name);
        let topic = table_topic(&table.schema);
        let channel = match table.channel {
            Some(channel) => {
                remote.update_table(channel, &name, &topic).await?;
                channel
            }
            None => remote.create_table(&name, &topic).await?,
        };
        state.tables.get_mut(&id).unwrap().channel = Some(channel);

        let record = SchemaRecord::Table {
            channel,
            schema: table.schema.clone(),
        };
        let body = serde_json::to_string(&record).map_err(DisqlError::discord)?;
        let schemas = meta.get(MetaKind::Schemas)?;
        let msg = match table.schema_message {
            Some(msg) => {
                remote.edit(0, schemas, msg, &body).await?;
                msg
            }
            None => remote.send(0, schemas, &body).await?,
        };
        state.tables.get_mut(&id).unwrap().schema_message = Some(msg);
        state.dirty_tables.remove(&id);
    }

    // 4. Functions made with CREATE FUNCTION.
    if state.dirty_functions {
        let mut functions: Vec<CustomFunction> = state.functions.values().cloned().collect();
        functions.sort_by(|a, b| a.func_name.cmp(&b.func_name));
        let body = serde_json::to_string(&SchemaRecord::Functions { functions })
            .map_err(DisqlError::discord)?;
        let schemas = meta.get(MetaKind::Schemas)?;
        state.functions_message = Some(match state.functions_message {
            Some(msg) => {
                remote.edit(0, schemas, msg, &body).await?;
                msg
            }
            None => remote.send(0, schemas, &body).await?,
        });
        state.dirty_functions = false;
    }

    // 5. Rows.
    flush_rows(state, remote, cfg).await?;

    if let Some(msg) = journal {
        remote.delete(0, meta.get(MetaKind::Journal)?, msg).await?;
    }
    Ok(())
}

fn journal_record(state: &State) -> JournalRecord {
    let rows = state
        .dirty_rows
        .iter()
        .filter_map(|(id, key)| {
            let table = state.tables.get(id)?;
            let has_pk = codec::primary_key_index(&table.schema).is_some();
            Some(JournalRow {
                table: table.schema.table_name.clone(),
                key: has_pk.then(|| key.clone()),
                message: table.locs.get(key).map(|l| l.message),
                row: table
                    .rows
                    .get(key)
                    .map(|row| state.cipher.seal(&codec::encode_row(&table.schema, row))),
            })
        })
        .collect();
    JournalRecord { rows }
}

async fn flush_rows(state: &mut State, remote: &dyn Remote, cfg: &SyncConfig) -> Result<()> {
    let mut dirty: Vec<(TableId, Key)> = state.dirty_rows.iter().cloned().collect();
    dirty.sort();

    // Work out what to do for each row, and which page each new row goes to.
    let mut batch: HashMap<Id, usize> = HashMap::new();
    let mut ops: Vec<((TableId, Key), RowOp)> = Vec::new();
    for (id, key) in dirty {
        let Some(table) = state.tables.get(&id) else {
            state.dirty_rows.remove(&(id, key));
            continue;
        };
        let body = table
            .rows
            .get(&key)
            .map(|row| state.cipher.seal(&codec::encode_row(&table.schema, row)));
        let loc = table.locs.get(&key).cloned();
        let op = match (body, loc) {
            (Some(body), Some(loc)) if loc.own => RowOp::Edit { loc, body },
            (Some(body), Some(old)) => RowOp::Replace {
                thread: pick_page(state, id, remote, cfg, &mut batch).await?,
                old,
                body,
            },
            (Some(body), None) => RowOp::Send {
                thread: pick_page(state, id, remote, cfg, &mut batch).await?,
                body,
            },
            (None, Some(loc)) => RowOp::Delete { loc },
            (None, None) => {
                state.dirty_rows.remove(&(id, key));
                continue;
            }
        };
        // Stop listening for this message: DisQL itself is about to edit or delete it.
        if let RowOp::Delete { loc } | RowOp::Replace { old: loc, .. } = &op {
            state.by_message.remove(&loc.message);
        }
        ops.push(((id, key), op));
    }
    if ops.is_empty() {
        return Ok(());
    }

    // Each thread has its own rate limit, so threads are written in parallel. Inside a
    // thread the requests go one after another. Threads are shared out between the bots.
    let mut by_thread: BTreeMap<Id, Vec<(RowTarget, RowOp)>> = BTreeMap::new();
    for (target, op) in ops {
        by_thread.entry(op.thread()).or_default().push((target, op));
    }
    let bots = remote.bot_count().max(1);
    let groups = by_thread
        .into_values()
        .enumerate()
        .map(|(i, ops)| async move {
            let bot = i % bots;
            let mut results = Vec::with_capacity(ops.len());
            for (target, op) in ops {
                let result = run_op(remote, bot, &op).await;
                let failed = result.is_err();
                results.push((target, op, result));
                if failed {
                    break; // Leave the rest of this thread dirty.
                }
            }
            results
        });
    let results: Vec<_> = join_all(groups).await.into_iter().flatten().collect();

    // Record where each row ended up.
    let mut first_error = None;
    for ((id, key), op, result) in results {
        let new_message = match result {
            Ok(m) => m,
            Err(e) => {
                warn!("writing a row to Discord failed: {e}");
                // Keep listening for the message we didn't manage to change.
                if let RowOp::Delete { loc } | RowOp::Replace { old: loc, .. } = &op {
                    state.by_message.insert(loc.message, (id, key.clone()));
                }
                first_error.get_or_insert(e);
                continue;
            }
        };
        state.dirty_rows.remove(&(id, key.clone()));
        let Some(table) = state.tables.get_mut(&id) else {
            continue;
        };
        match op {
            RowOp::Send { thread, .. } | RowOp::Replace { thread, .. } => {
                if let RowOp::Replace { old, .. } = &op {
                    count_page(table, old.thread, -1);
                }
                let loc = Loc {
                    thread,
                    message: new_message.expect("send returns an ID"),
                    own: true,
                };
                state.by_message.insert(loc.message, (id, key.clone()));
                table.locs.insert(key, loc);
            }
            RowOp::Edit { .. } => {}
            RowOp::Delete { loc } => {
                count_page(table, loc.thread, -1);
                table.locs.remove(&key);
            }
        }
    }
    // Rows that were deleted and re-added before reaching Discord leave rows that no longer exist; drop them.
    for (id, key) in state.dirty_rows.clone() {
        if !state.tables.contains_key(&id) {
            state.dirty_rows.remove(&(id, key));
        }
    }
    let to_mark: Vec<(TableId, Id, Id)> = state
        .tables
        .values()
        .filter_map(|t| Some((t.id, t.channel?, t)))
        .flat_map(|(id, channel, t)| {
            t.pages
                .iter()
                .filter(|p| p.count >= cfg.page_size && !p.full)
                .map(move |p| (id, channel, p.thread))
        })
        .collect();
    for (id, channel, thread) in to_mark {
        if remote.set_page_full(channel, thread, true).await.is_ok()
            && let Some(p) = state
                .tables
                .get_mut(&id)
                .and_then(|t| t.pages.iter_mut().find(|p| p.thread == thread))
        {
            p.full = true;
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn count_page(table: &mut TableState, thread: Id, delta: isize) {
    if let Some(p) = table.pages.iter_mut().find(|p| p.thread == thread) {
        p.count = p.count.saturating_add_signed(delta);
    }
}

/// Discord lets a channel take about 5 messages per 5 seconds. Up to this many new rows in one
/// write go to the same page; past that, DisQL opens more pages to write them in parallel.
const PAGE_BURST: usize = 5;

/// Picks a page for a new row, making a new page when needed, and counts the row towards it.
///
/// `batch` counts the rows already given to each page in this write. A small write (a few rows)
/// stays on one page, so small tables don't get a pile of nearly empty pages. A big write is
/// spread over up to `write_pages` pages, because each page has its own rate limit.
async fn pick_page(
    state: &mut State,
    id: TableId,
    remote: &dyn Remote,
    cfg: &SyncConfig,
    batch: &mut HashMap<Id, usize>,
) -> Result<Id> {
    let table = state.tables.get_mut(&id).expect("table exists");
    let channel = table
        .channel
        .ok_or_else(|| DisqlError::Discord("table has no forum yet".into()))?;
    let is_open = |p: &Page| !p.full && p.count < cfg.page_size;
    let open = table.pages.iter().filter(|p| is_open(p)).count();
    let least_busy = table
        .pages
        .iter()
        .filter(|p| is_open(p))
        .map(|p| batch.get(&p.thread).copied().unwrap_or(0))
        .min();
    let need_page = match least_busy {
        None => true,
        Some(busy) => busy >= PAGE_BURST && open < cfg.write_pages.max(1),
    };
    if need_page {
        let number = table.pages.len() + 1;
        let thread = remote
            .create_page(channel, &format!("page {number}"))
            .await?;
        table.pages.push(Page {
            thread,
            count: 0,
            full: false,
        });
    }
    let page = table
        .pages
        .iter_mut()
        .filter(|p| is_open(p))
        .min_by_key(|p| (batch.get(&p.thread).copied().unwrap_or(0), p.count))
        .expect("there is an open page");
    page.count += 1;
    *batch.entry(page.thread).or_default() += 1;
    Ok(page.thread)
}

async fn run_op(remote: &dyn Remote, bot: usize, op: &RowOp) -> Result<Option<Id>> {
    match op {
        RowOp::Send { thread, body } => Ok(Some(remote.send(bot, *thread, body).await?)),
        RowOp::Edit { loc, body } => {
            remote.edit(bot, loc.thread, loc.message, body).await?;
            Ok(None)
        }
        RowOp::Replace { thread, old, body } => {
            let id = remote.send(bot, *thread, body).await?;
            if let Err(e) = remote.delete(bot, old.thread, old.message).await {
                // The new copy is newer, so it wins when loading; the old one is just clutter.
                warn!("couldn't delete the old copy of a row: {e}");
            }
            Ok(Some(id))
        }
        RowOp::Delete { loc } => {
            remote.delete(bot, loc.thread, loc.message).await?;
            Ok(None)
        }
    }
}
