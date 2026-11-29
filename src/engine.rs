//! [`Disql`]: a database stored on a Discord server.

use crate::{
    codec,
    commands::{self, Command, Procedure, Trigger, TriggerAction},
    error::{DisqlError, Result},
    output::{Output, one_column},
    remote::{Id, MetaKind, Remote},
    storage::{Change, DiscordStorage, Loc, Page},
    sync::{self, JournalRecord, LoadWarning, MetaThreads, SyncConfig},
};
use futures::future::BoxFuture;
use gluesql_core::{
    data::{Key, Value},
    prelude::Glue,
    store::Transaction,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    task::JoinHandle,
};
use tracing::{info, warn};

/// Settings for [`Disql::open`].
#[derive(Debug, Clone)]
pub struct Options {
    pub sync: SyncConfig,
    /// How many triggers deep a trigger's SQL may set off more triggers.
    pub max_trigger_depth: usize,
    /// Start even if another DisQL instance seems to be running this database.
    pub force: bool,
    /// Shown in the lock message, to tell instances apart.
    pub instance_name: String,
    /// Only read the database (for `disql export`): don't take the lock, don't finish
    /// interrupted transactions, and don't write anything. Works while another instance runs.
    /// Don't run statements that change data on a read-only `Disql`.
    pub read_only: bool,
    /// Encryption of row messages. `None` = plain.
    pub cipher: Option<Arc<crate::crypto::Cipher>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            sync: SyncConfig::default(),
            max_trigger_depth: 8,
            force: false,
            instance_name: default_instance_name(),
            read_only: false,
            cipher: None,
        }
    }
}

fn default_instance_name() -> String {
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "disql".into());
    format!("{host}-{}", std::process::id())
}

/// A lock message: which DisQL instance runs the database. Two instances writing the same
/// database would overwrite each other, so a second one refuses to start.
#[derive(Debug, Serialize, Deserialize)]
struct LockRecord {
    instance: String,
    /// Unix seconds. Updated every 30 seconds while the instance runs.
    heartbeat: u64,
}

const HEARTBEAT: Duration = Duration::from_secs(30);
const LOCK_TIMEOUT: u64 = 90;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What [`Disql::open`] found.
#[derive(Debug, Default)]
pub struct OpenReport {
    pub tables: usize,
    pub rows: usize,
    /// Messages that couldn't be read as rows (they're ignored).
    pub warnings: Vec<LoadWarning>,
    /// Transactions finished after a crash.
    pub recovered_transactions: usize,
    /// Rows rewritten to match the encryption setting (encrypted, decrypted or re-keyed).
    pub rewritten_rows: usize,
}

/// A change made on Discord directly: a person posting, editing or deleting a message.
#[derive(Debug, Clone)]
pub enum External {
    MessageCreated {
        thread: Id,
        message: Id,
        body: String,
    },
    MessageEdited {
        thread: Id,
        message: Id,
        body: String,
    },
    MessageDeleted {
        thread: Id,
        message: Id,
    },
    ThreadDeleted {
        thread: Id,
    },
    ChannelDeleted {
        channel: Id,
    },
}

/// What happened with an [`External`] change.
#[derive(Debug, Clone, PartialEq)]
pub enum ExternalOutcome {
    /// Not about DisQL data.
    Ignored,
    Applied,
    /// The message isn't a valid row. It's left on Discord but isn't in the database.
    Rejected(String),
}

pub(crate) struct Inner {
    pub glue: Glue<DiscordStorage>,
    pub meta: MetaThreads,
    pub triggers: Vec<(Id, Trigger)>,
    pub procedures: Vec<(Id, Procedure)>,
    /// Backup messages in `_disql/backups`, oldest first.
    pub backups: Vec<Id>,
    lock_message: Option<Id>,
}

impl Inner {
    fn column_types(&self) -> crate::params::Columns {
        self.glue
            .storage
            .state
            .tables
            .values()
            .map(|t| {
                let cols = t
                    .schema
                    .column_defs
                    .iter()
                    .flatten()
                    .map(|c| (c.name.clone(), c.data_type.clone()))
                    .collect();
                (t.schema.table_name.clone(), cols)
            })
            .collect()
    }
}

struct Heartbeat(JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A database stored on a Discord server. Cheap to clone: clones share the database.
///
/// ```no_run
/// # async fn example(remote: std::sync::Arc<dyn disql::Remote>) -> disql::Result<()> {
/// let (db, _report) = disql::Disql::open(remote, disql::Options::default()).await?;
/// db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT)").await?;
/// db.execute("INSERT INTO users VALUES (1, 'bob')").await?;
/// let results = db.execute("SELECT * FROM users").await?;
/// println!("{}", disql::render(&results[0]));
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Disql {
    inner: Arc<Mutex<Inner>>,
    remote: Arc<dyn Remote>,
    opts: Arc<Options>,
    _heartbeat: Arc<std::sync::Mutex<Option<Heartbeat>>>,
}

impl Disql {
    /// Reads the whole database from Discord and gets it ready for queries.
    pub async fn open(remote: Arc<dyn Remote>, opts: Options) -> Result<(Self, OpenReport)> {
        let snap = remote.load().await?;
        let mut loaded = sync::load_state(&snap, opts.cipher.clone().unwrap_or_default())?;
        let meta = loaded.meta.clone();

        // Make sure no other instance is running this database.
        let (lock_thread, lock_records) = snap
            .meta_thread(MetaKind::Lock)
            .ok_or_else(|| DisqlError::Discord("missing _disql/lock post".into()))?;
        for record in lock_records.iter().filter(|_| !opts.read_only) {
            if let Ok(lock) = serde_json::from_str::<LockRecord>(&record.body) {
                let age = now().saturating_sub(lock.heartbeat);
                if age < LOCK_TIMEOUT && !opts.force {
                    return Err(DisqlError::Discord(format!(
                        "another DisQL instance (`{}`) is running this database (seen {age}s ago). \
                         Stop it first, or start with --force if it crashed",
                        lock.instance
                    )));
                }
            }
            let _ = remote.delete(0, lock_thread, record.id).await;
        }
        let lock_body = |instance: &str| {
            serde_json::to_string(&LockRecord {
                instance: instance.to_owned(),
                heartbeat: now(),
            })
            .unwrap()
        };
        let lock_message = if opts.read_only {
            None
        } else {
            Some(
                remote
                    .send(0, lock_thread, &lock_body(&opts.instance_name))
                    .await?,
            )
        };

        // Finish transactions that were cut off by a crash.
        let mut report = OpenReport::default();
        let mut journal_messages = Vec::new();
        if let Some((_, records)) = snap
            .meta_thread(MetaKind::Journal)
            .filter(|_| !opts.read_only)
        {
            for record in records {
                match serde_json::from_str::<JournalRecord>(&record.body) {
                    Ok(j) => {
                        sync::replay_journal(&mut loaded.state, &j);
                        report.recovered_transactions += 1;
                    }
                    Err(e) => warn!("unreadable journal message {}: {e}", record.id),
                }
                journal_messages.push(record.id);
            }
        }

        let triggers = read_records::<Trigger>(&snap, MetaKind::Triggers);
        let procedures = read_records::<Procedure>(&snap, MetaKind::Procedures);
        let mut backups: Vec<Id> = snap
            .meta_thread(MetaKind::Backups)
            .map(|(_, records)| records.iter().filter(|r| r.own).map(|r| r.id).collect())
            .unwrap_or_default();
        backups.sort();

        report.tables = loaded.state.tables.len();
        report.rows = loaded.state.tables.values().map(|t| t.rows.len()).sum();
        report.warnings = loaded.warnings;
        report.rewritten_rows = loaded.rewrite;
        if loaded.rewrite > 0 && !opts.read_only {
            info!(
                "rewriting {} row(s) to match the encryption setting...",
                loaded.rewrite
            );
        }

        let mut storage = DiscordStorage::new(loaded.state);
        if !opts.read_only {
            sync::flush(&mut storage, remote.as_ref(), &meta, &opts.sync).await?;
            for msg in journal_messages {
                remote.delete(0, meta.get(MetaKind::Journal)?, msg).await?;
            }
            // Clean up leftovers: old copies of rows, and schemas of tables whose forum was deleted.
            for (thread, msg) in loaded.stale {
                let _ = remote.delete(0, thread, msg).await;
            }
            for msg in loaded.orphan_schemas {
                let _ = remote.delete(0, meta.get(MetaKind::Schemas)?, msg).await;
            }
        }

        let inner = Inner {
            glue: Glue::new(storage),
            meta,
            triggers,
            procedures,
            backups,
            lock_message,
        };

        let heartbeat = lock_message.map(|lock_message| {
            let remote = remote.clone();
            let instance = opts.instance_name.clone();
            Heartbeat(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(HEARTBEAT).await;
                    if let Err(e) = remote
                        .edit(0, lock_thread, lock_message, &lock_body(&instance))
                        .await
                    {
                        warn!("couldn't update the lock message: {e}");
                    }
                }
            }))
        });

        info!(
            "opened database: {} tables, {} rows",
            report.tables, report.rows
        );
        Ok((
            Self {
                inner: Arc::new(Mutex::new(inner)),
                remote,
                opts: Arc::new(opts),
                _heartbeat: Arc::new(std::sync::Mutex::new(heartbeat)),
            },
            report,
        ))
    }

    /// Starts a session. Each connection (psql client, REPL...) gets its own, so their
    /// transactions stay apart.
    pub fn session(&self) -> Session {
        Session {
            db: self.clone(),
            guard: None,
        }
    }

    /// Runs SQL in a new session. A transaction left open at the end is rolled back.
    pub async fn execute(&self, sql: &str) -> Result<Vec<Output>> {
        self.session().execute(sql).await
    }

    /// Writes anything that failed to reach Discord earlier.
    pub async fn sync(&self) -> Result<()> {
        let mut inner = self.inner.lock().await;
        let inner = &mut *inner;
        sync::flush(
            &mut inner.glue.storage,
            self.remote.as_ref(),
            &inner.meta,
            &self.opts.sync,
        )
        .await
    }

    /// Writes what's left, and releases the lock so another instance can start straight away.
    pub async fn close(&self) -> Result<()> {
        if let Some(hb) = self._heartbeat.lock().unwrap().take() {
            drop(hb);
        }
        let mut inner = self.inner.lock().await;
        let inner = &mut *inner;
        let _ = inner.glue.storage.rollback();
        let result = sync::flush(
            &mut inner.glue.storage,
            self.remote.as_ref(),
            &inner.meta,
            &self.opts.sync,
        )
        .await;
        if let Some(msg) = inner.lock_message.take() {
            let _ = self
                .remote
                .delete(0, inner.meta.get(MetaKind::Lock)?, msg)
                .await;
        }
        result
    }

    pub fn remote(&self) -> &Arc<dyn Remote> {
        &self.remote
    }

    /// Table names, sorted.
    pub async fn table_names(&self) -> Vec<String> {
        let inner = self.inner.lock().await;
        let mut names: Vec<String> = inner.glue.storage.state.names.keys().cloned().collect();
        names.sort();
        names
    }

    /// Every table's columns and their types.
    pub async fn column_types(&self) -> crate::params::Columns {
        self.inner.lock().await.column_types()
    }

    /// A copy of everything in the database, for exports and backups.
    pub async fn export_data(&self) -> ExportData {
        let inner = self.inner.lock().await;
        let state = &inner.glue.storage.state;
        let mut tables: Vec<(gluesql_core::data::Schema, Vec<Vec<Value>>)> = state
            .tables
            .values()
            .map(|t| (t.schema.clone(), t.rows.values().cloned().collect()))
            .collect();
        tables.sort_by(|a, b| a.0.table_name.cmp(&b.0.table_name));
        let mut functions: Vec<_> = state.functions.values().cloned().collect();
        functions.sort_by(|a, b| a.func_name.cmp(&b.func_name));
        ExportData {
            tables,
            functions,
            triggers: inner.triggers.iter().map(|(_, t)| t.clone()).collect(),
            procedures: inner.procedures.iter().map(|(_, p)| p.clone()).collect(),
        }
    }

    /// When the newest backup on Discord was made (Unix milliseconds), if there is one.
    pub async fn last_discord_backup_ms(&self) -> Option<u64> {
        let inner = self.inner.lock().await;
        inner.backups.last().map(|id| snowflake_ms(*id))
    }

    /// Posts a backup file in `_disql/backups`, then deletes the oldest ones so only `keep` stay.
    pub async fn post_backup(
        &self,
        text: &str,
        file_name: &str,
        data: Vec<u8>,
        keep: usize,
    ) -> Result<()> {
        let thread = self.inner.lock().await.meta.get(MetaKind::Backups)?;
        let id = self.remote.send_file(thread, text, file_name, data).await?;
        let old: Vec<Id> = {
            let mut inner = self.inner.lock().await;
            inner.backups.push(id);
            let extra = inner.backups.len().saturating_sub(keep.max(1));
            inner.backups.drain(..extra).collect()
        };
        for msg in old {
            if let Err(e) = self.remote.delete(0, thread, msg).await {
                warn!("couldn't delete an old backup message: {e}");
            }
        }
        Ok(())
    }

    /// How row messages are encrypted (or not).
    pub async fn cipher(&self) -> Arc<crate::crypto::Cipher> {
        self.inner.lock().await.glue.storage.state.cipher.clone()
    }

    /// Every table's schema, sorted by name.
    pub async fn schemas(&self) -> Vec<gluesql_core::data::Schema> {
        let inner = self.inner.lock().await;
        let mut out: Vec<_> = inner
            .glue
            .storage
            .state
            .tables
            .values()
            .map(|t| t.schema.clone())
            .collect();
        out.sort_by(|a, b| a.table_name.cmp(&b.table_name));
        out
    }

    /// A stored procedure, by name (any letter case).
    pub async fn procedure(&self, name: &str) -> Option<Procedure> {
        let inner = self.inner.lock().await;
        inner
            .procedures
            .iter()
            .find(|(_, p)| p.name.eq_ignore_ascii_case(name))
            .map(|(_, p)| p.clone())
    }

    /// Procedure names, sorted.
    pub async fn procedure_names(&self) -> Vec<String> {
        let inner = self.inner.lock().await;
        let mut names: Vec<String> = inner
            .procedures
            .iter()
            .map(|(_, p)| p.name.clone())
            .collect();
        names.sort();
        names
    }

    /// The row stored in a message, as pretty JSON (for the "Edit row" window on Discord).
    pub async fn row_json(&self, message: Id) -> Option<(String, String)> {
        let inner = self.inner.lock().await;
        let state = &inner.glue.storage.state;
        let (id, key) = state.by_message.get(&message)?;
        let table = state.tables.get(id)?;
        let row = table.rows.get(key)?;
        let json: serde_json::Value =
            serde_json::from_str(&codec::encode_row(&table.schema, row)).ok()?;
        Some((
            table.schema.table_name.clone(),
            serde_json::to_string_pretty(&json).ok()?,
        ))
    }

    /// Replaces the row stored in a message with new JSON (from the "Edit row" window).
    /// Works on rows anyone wrote, because DisQL re-posts rows it can't edit.
    pub async fn edit_row(&self, message: Id, body: &str) -> Result<()> {
        let mut inner = self.inner.clone().lock_owned().await;
        let state = &mut inner.glue.storage.state;
        let (id, key) = state
            .by_message
            .get(&message)
            .cloned()
            .ok_or_else(|| DisqlError::Row("that message isn't a row".into()))?;
        let table = &state.tables[&id];
        let row = codec::decode_row(&table.schema, body)?;
        let new_key = codec::row_key(&table.schema, &row)?.unwrap_or_else(|| key.clone());
        if new_key != key {
            if table.rows.contains_key(&new_key) {
                return Err(DisqlError::Row(
                    "another row already has that primary key".into(),
                ));
            }
            // A new primary key: the old row goes, the new one gets the message.
            let loc = state.tables.get_mut(&id).unwrap().locs.remove(&key);
            state.put_row(id, key, None);
            if let Some(loc) = loc {
                state
                    .tables
                    .get_mut(&id)
                    .unwrap()
                    .locs
                    .insert(new_key.clone(), loc);
                state.by_message.insert(message, (id, new_key.clone()));
            }
        }
        state.put_row(id, new_key, Some(row));
        let notices = self.after_commit(&mut inner, 0).await?;
        log_notices(&notices);
        Ok(())
    }

    /// Applies a change someone made on Discord directly.
    pub async fn external(&self, event: External) -> Result<ExternalOutcome> {
        let mut inner = self.inner.clone().lock_owned().await;
        let outcome = apply_external(&mut inner, event);
        if outcome == ExternalOutcome::Applied {
            let notices = self.after_commit(&mut inner, 0).await?;
            log_notices(&notices);
        }
        Ok(outcome)
    }

    // ---- running statements ----

    fn run_statement<'a>(
        &'a self,
        inner: &'a mut Inner,
        stmt: &'a str,
        depth: usize,
    ) -> BoxFuture<'a, Result<Vec<Output>>> {
        Box::pin(async move {
            if let Some(cmd) = commands::parse_command(stmt)? {
                return self.run_command(inner, cmd, depth).await;
            }
            let payloads = inner.glue.execute(stmt)?;
            let mut outputs: Vec<Output> = payloads.into_iter().map(Output::from).collect();
            if !inner.glue.storage.in_transaction() {
                outputs.extend(self.after_commit(inner, depth).await?);
            }
            Ok(outputs)
        })
    }

    /// After a statement or transaction: write it to Discord, then run triggers.
    async fn after_commit(&self, inner: &mut Inner, depth: usize) -> Result<Vec<Output>> {
        let flushed = sync::flush(
            &mut inner.glue.storage,
            self.remote.as_ref(),
            &inner.meta,
            &self.opts.sync,
        )
        .await;
        let changes: Vec<Change> = std::mem::take(&mut inner.glue.storage.state.changes)
            .into_iter()
            .collect();
        let notices = self.fire_triggers(inner, changes, depth).await;
        if let Err(e) = flushed {
            return Err(DisqlError::Discord(format!(
                "the change is saved in memory, but writing it to Discord failed \
                 (DisQL will try again on the next write): {e}"
            )));
        }
        Ok(notices)
    }

    /// Runs the triggers for some changes. Problems come back as notices, because the
    /// change itself already happened.
    async fn fire_triggers(
        &self,
        inner: &mut Inner,
        changes: Vec<Change>,
        depth: usize,
    ) -> Vec<Output> {
        let mut notices = Vec::new();
        if inner.triggers.is_empty() {
            return notices;
        }
        for change in changes {
            let triggers: Vec<Trigger> = inner
                .triggers
                .iter()
                .filter(|(_, t)| t.fires_on(&change.table, change.kind))
                .map(|(_, t)| t.clone())
                .collect();
            for trigger in triggers {
                let result = match &trigger.action {
                    TriggerAction::Notify { channel, text } => {
                        let text = commands::substitute_text(text, |n| {
                            change_value(&change, n).map(|v| match v {
                                Value::Null => "NULL".into(),
                                v => crate::output::display_value(&v),
                            })
                        });
                        self.remote.notify(channel, &text).await.map(|_| ())
                    }
                    TriggerAction::Sql { sql } => {
                        if depth >= self.opts.max_trigger_depth {
                            Err(DisqlError::Command(format!(
                                "triggers set each other off more than {} times in a row, stopping",
                                self.opts.max_trigger_depth
                            )))
                        } else {
                            let sql = commands::substitute_sql(sql, |n| {
                                change_value(&change, n).map(|v| codec::value_to_sql_literal(&v))
                            });
                            self.run_statement(inner, &sql, depth + 1).await.map(|out| {
                                notices.extend(out.into_iter().filter(is_notice));
                            })
                        }
                    }
                };
                if let Err(e) = result {
                    warn!("trigger `{}` failed: {e}", trigger.name);
                    notices.push(notice(format!("trigger `{}` failed: {e}", trigger.name)));
                }
            }
        }
        notices
    }

    async fn run_command(
        &self,
        inner: &mut Inner,
        cmd: Command,
        depth: usize,
    ) -> Result<Vec<Output>> {
        let remote = self.remote.as_ref();
        match cmd {
            Command::CreateTrigger { trigger, replace } => {
                if inner.glue.storage.state.table(&trigger.table).is_none() {
                    return Err(DisqlError::Command(format!(
                        "table `{}` doesn't exist",
                        trigger.table
                    )));
                }
                let thread = inner.meta.get(MetaKind::Triggers)?;
                let body = serde_json::to_string(&trigger).map_err(DisqlError::discord)?;
                upsert_record(
                    remote,
                    thread,
                    &mut inner.triggers,
                    trigger,
                    replace,
                    &body,
                    |t| &t.name,
                    "trigger",
                )
                .await?;
                Ok(vec![done("CREATE TRIGGER")])
            }
            Command::DropTrigger { name, if_exists } => {
                let thread = inner.meta.get(MetaKind::Triggers)?;
                remove_record(
                    remote,
                    thread,
                    &mut inner.triggers,
                    &name,
                    if_exists,
                    |t| &t.name,
                    "trigger",
                )
                .await?;
                Ok(vec![done("DROP TRIGGER")])
            }
            Command::ShowTriggers => {
                let rows = inner
                    .triggers
                    .iter()
                    .map(|(_, t)| {
                        let action = match &t.action {
                            TriggerAction::Notify { channel, text } => {
                                format!("NOTIFY #{channel} '{text}'")
                            }
                            TriggerAction::Sql { sql } => format!("DO {sql}"),
                        };
                        vec![
                            Value::Str(t.name.clone()),
                            Value::Str(t.table.clone()),
                            Value::Str(t.events.join(" OR ")),
                            Value::Str(action),
                        ]
                    })
                    .collect();
                Ok(vec![Output::Rows {
                    labels: vec![
                        "name".into(),
                        "table".into(),
                        "events".into(),
                        "action".into(),
                    ],
                    rows,
                }])
            }
            Command::CreateProcedure { procedure, replace } => {
                let thread = inner.meta.get(MetaKind::Procedures)?;
                let body = serde_json::to_string(&procedure).map_err(DisqlError::discord)?;
                upsert_record(
                    remote,
                    thread,
                    &mut inner.procedures,
                    procedure,
                    replace,
                    &body,
                    |p| &p.name,
                    "procedure",
                )
                .await?;
                Ok(vec![done("CREATE PROCEDURE")])
            }
            Command::DropProcedure { name, if_exists } => {
                let thread = inner.meta.get(MetaKind::Procedures)?;
                remove_record(
                    remote,
                    thread,
                    &mut inner.procedures,
                    &name,
                    if_exists,
                    |p| &p.name,
                    "procedure",
                )
                .await?;
                Ok(vec![done("DROP PROCEDURE")])
            }
            Command::ShowProcedures => Ok(vec![Output::Rows {
                labels: vec!["name".into(), "parameters".into(), "body".into()],
                rows: inner
                    .procedures
                    .iter()
                    .map(|(_, p)| {
                        vec![
                            Value::Str(p.name.clone()),
                            Value::Str(p.params.join(", ")),
                            Value::Str(p.body.clone()),
                        ]
                    })
                    .collect(),
            }]),
            Command::Call { name, args } => {
                let procedure = inner
                    .procedures
                    .iter()
                    .find(|(_, p)| p.name.eq_ignore_ascii_case(&name))
                    .map(|(_, p)| p.clone())
                    .ok_or_else(|| {
                        DisqlError::Command(format!("procedure `{name}` doesn't exist"))
                    })?;
                let values = if args.is_empty() {
                    Vec::new()
                } else {
                    // Work out the arguments by SELECTing them, so any SQL expression works.
                    let out = inner.glue.execute(format!("SELECT {args}"))?;
                    match out.into_iter().next().map(Output::from) {
                        Some(Output::Rows { mut rows, .. }) if !rows.is_empty() => {
                            rows.swap_remove(0)
                        }
                        _ => Vec::new(),
                    }
                };
                if values.len() != procedure.params.len() {
                    return Err(DisqlError::Command(format!(
                        "procedure `{}` takes {} argument(s) ({}), got {}",
                        procedure.name,
                        procedure.params.len(),
                        procedure.params.join(", "),
                        values.len()
                    )));
                }
                let body = commands::substitute_sql(&procedure.body, |n| {
                    procedure
                        .params
                        .iter()
                        .position(|p| p.eq_ignore_ascii_case(n))
                        .map(|i| codec::value_to_sql_literal(&values[i]))
                });
                let mut outputs = Vec::new();
                for stmt in commands::split_statements(&body) {
                    outputs.extend(self.run_statement(inner, &stmt, depth + 1).await?);
                }
                Ok(outputs)
            }
        }
    }
}

/// Everything in a database: see [`Disql::export_data`].
#[derive(Debug, Clone, Default)]
pub struct ExportData {
    pub tables: Vec<(gluesql_core::data::Schema, Vec<Vec<Value>>)>,
    pub functions: Vec<gluesql_core::data::CustomFunction>,
    pub triggers: Vec<Trigger>,
    pub procedures: Vec<Procedure>,
}

/// The time a Discord ID was made, in Unix milliseconds.
pub fn snowflake_ms(id: Id) -> u64 {
    (id >> 22) + 1_420_070_400_000
}

fn read_records<T: for<'de> Deserialize<'de>>(
    snap: &crate::remote::Snapshot,
    kind: MetaKind,
) -> Vec<(Id, T)> {
    let Some((_, records)) = snap.meta_thread(kind) else {
        return Vec::new();
    };
    records
        .iter()
        .filter_map(
            |r| match serde_json::from_str(codec::strip_code_block(&r.body)) {
                Ok(t) => Some((r.id, t)),
                Err(e) => {
                    warn!("unreadable {} message {}: {e}", kind.title(), r.id);
                    None
                }
            },
        )
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn upsert_record<T>(
    remote: &dyn Remote,
    thread: Id,
    list: &mut Vec<(Id, T)>,
    item: T,
    replace: bool,
    body: &str,
    name: impl Fn(&T) -> &String,
    what: &str,
) -> Result<()> {
    let existing = list
        .iter()
        .position(|(_, t)| name(t).eq_ignore_ascii_case(name(&item)));
    match existing {
        Some(_) if !replace => Err(DisqlError::Command(format!(
            "{what} `{}` already exists (use CREATE OR REPLACE)",
            name(&item)
        ))),
        Some(i) => {
            remote.edit(0, thread, list[i].0, body).await?;
            list[i].1 = item;
            Ok(())
        }
        None => {
            let id = remote.send(0, thread, body).await?;
            list.push((id, item));
            Ok(())
        }
    }
}

async fn remove_record<T>(
    remote: &dyn Remote,
    thread: Id,
    list: &mut Vec<(Id, T)>,
    target: &str,
    if_exists: bool,
    name: impl Fn(&T) -> &String,
    what: &str,
) -> Result<()> {
    match list
        .iter()
        .position(|(_, t)| name(t).eq_ignore_ascii_case(target))
    {
        Some(i) => {
            remote.delete(0, thread, list[i].0).await?;
            list.remove(i);
            Ok(())
        }
        None if if_exists => Ok(()),
        None => Err(DisqlError::Command(format!(
            "{what} `{target}` doesn't exist"
        ))),
    }
}

fn done(tag: &str) -> Output {
    Output::Done {
        tag: tag.into(),
        rows: None,
    }
}

/// A message shown to the user without failing the statement (e.g. a trigger that broke).
fn notice(text: String) -> Output {
    one_column("notice", vec![text])
}

fn is_notice(o: &Output) -> bool {
    matches!(o, Output::Rows { labels, .. } if labels.len() == 1 && labels[0] == "notice")
}

fn log_notices(notices: &[Output]) {
    for n in notices {
        if let Output::Rows { rows, .. } = n {
            for r in rows {
                warn!("{}", crate::output::display_value(&r[0]));
            }
        }
    }
}

/// Looks up `new.col`, `old.col`, `col`, `table` or `event` for a trigger.
fn change_value(change: &Change, name: &str) -> Option<Value> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "table" => return Some(Value::Str(change.table.clone())),
        "event" | "op" => return Some(Value::Str(change.kind.as_str().into())),
        _ => {}
    }
    let (row, column) = if let Some(c) = lower.strip_prefix("new.") {
        {
            let _ = c;
            (change.new.as_ref(), &name[4..])
        }
    } else if let Some(c) = lower.strip_prefix("old.") {
        {
            let _ = c;
            (change.old.as_ref(), &name[4..])
        }
    } else {
        (change.new.as_ref().or(change.old.as_ref()), name)
    };
    let Some(row) = row else {
        return Some(Value::Null);
    };
    if change.columns.is_empty() {
        // Schemaless row: one map value.
        return match row.first() {
            Some(Value::Map(m)) => Some(m.get(column).cloned().unwrap_or(Value::Null)),
            _ => None,
        };
    }
    let i = change
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(column))?;
    row.get(i).cloned()
}

fn apply_external(inner: &mut OwnedMutexGuard<Inner>, event: External) -> ExternalOutcome {
    let state = &mut inner.glue.storage.state;
    match event {
        External::MessageCreated {
            thread,
            message,
            body,
        }
        | External::MessageEdited {
            thread,
            message,
            body,
        } => {
            let (id, old_key) = match state.by_message.get(&message) {
                Some((id, key)) => (*id, Some(key.clone())),
                None => match state.table_of_thread(thread) {
                    Some(id) => (id, None),
                    None => return ExternalOutcome::Ignored,
                },
            };
            let table = &state.tables[&id];
            let opened = match state.cipher.open(&body) {
                Ok(o) => o,
                Err(e) => return ExternalOutcome::Rejected(e.to_string()),
            };
            let row = match codec::decode_row(&table.schema, &opened.text) {
                Ok(row) => row,
                Err(e) => return ExternalOutcome::Rejected(e.to_string()),
            };
            let key = match codec::row_key(&table.schema, &row) {
                Ok(Some(k)) => k,
                Ok(None) => old_key.clone().unwrap_or(Key::U64(message)),
                Err(e) => return ExternalOutcome::Rejected(e.to_string()),
            };
            if Some(&key) != old_key.as_ref() && table.rows.contains_key(&key) {
                return ExternalOutcome::Rejected(
                    "another row already has that primary key".into(),
                );
            }
            if let Some(old_key) = &old_key {
                if *old_key != key {
                    // The person changed the primary key: the old row is gone.
                    let t = state.tables.get_mut(&id).unwrap();
                    t.locs.remove(old_key);
                    state.apply_row(id, old_key.clone(), None, true, false);
                }
            } else if let Some(page) = state
                .tables
                .get_mut(&id)
                .unwrap()
                .pages
                .iter_mut()
                .find(|p| p.thread == thread)
            {
                page.count += 1;
            }
            state.apply_row(id, key.clone(), Some(row), true, false);
            state.tables.get_mut(&id).unwrap().locs.insert(
                key.clone(),
                Loc {
                    thread,
                    message,
                    own: false,
                },
            );
            state.by_message.insert(message, (id, key.clone()));
            if opened.rewrite {
                // Encryption is on: replace the person's plain message with an encrypted one.
                state.dirty_rows.insert((id, key));
            }
            ExternalOutcome::Applied
        }
        External::MessageDeleted { message, .. } => {
            let Some((id, key)) = state.by_message.remove(&message) else {
                return ExternalOutcome::Ignored;
            };
            if let Some(t) = state.tables.get_mut(&id)
                && let Some(loc) = t.locs.remove(&key)
                && let Some(p) = t.pages.iter_mut().find(|p| p.thread == loc.thread)
            {
                p.count = p.count.saturating_sub(1);
            }
            state.apply_row(id, key, None, true, false);
            ExternalOutcome::Applied
        }
        External::ThreadDeleted { thread } => {
            let Some(id) = state.table_of_thread(thread) else {
                return ExternalOutcome::Ignored;
            };
            let t = state.tables.get_mut(&id).unwrap();
            t.pages.retain(|p: &Page| p.thread != thread);
            let gone: Vec<(Key, Loc)> = t
                .locs
                .iter()
                .filter(|(_, l)| l.thread == thread)
                .map(|(k, l)| (k.clone(), l.clone()))
                .collect();
            for (key, loc) in gone {
                state.tables.get_mut(&id).unwrap().locs.remove(&key);
                state.by_message.remove(&loc.message);
                state.apply_row(id, key, None, true, false);
            }
            ExternalOutcome::Applied
        }
        External::ChannelDeleted { channel } => {
            let Some(id) = state.table_of_channel(channel) else {
                return ExternalOutcome::Ignored;
            };
            // Someone deleted the table's forum: drop the table.
            let mut table = state.tables.remove(&id).unwrap();
            state.names.remove(&table.schema.table_name);
            state.dirty_rows.retain(|(t, _)| *t != id);
            state.dirty_tables.remove(&id);
            for loc in table.locs.values() {
                state.by_message.remove(&loc.message);
            }
            table.channel = None; // already gone; just delete the schema message
            state.dropped.push_back(table);
            ExternalOutcome::Applied
        }
    }
}

/// A connection to the database. Statements run one at a time per session.
///
/// While a session has a transaction open (`BEGIN` without `COMMIT` yet), other sessions
/// wait, so transactions never mix. If a session is dropped mid-transaction, the
/// transaction is rolled back.
pub struct Session {
    db: Disql,
    guard: Option<OwnedMutexGuard<Inner>>,
}

impl Session {
    /// Runs one or more `;`-separated statements. Returns one result per statement.
    pub async fn execute(&mut self, sql: &str) -> Result<Vec<Output>> {
        let mut outputs = Vec::new();
        for stmt in commands::split_statements(sql) {
            let mut guard = match self.guard.take() {
                Some(g) => g,
                None => self.db.inner.clone().lock_owned().await,
            };
            let result = self.db.run_statement(&mut guard, &stmt, 0).await;
            if guard.glue.storage.in_transaction() {
                self.guard = Some(guard);
            }
            outputs.extend(result?);
        }
        Ok(outputs)
    }

    /// Whether this session has a transaction open.
    pub fn in_transaction(&self) -> bool {
        self.guard.is_some()
    }

    /// Every table's columns and their types (works inside this session's transaction).
    pub async fn column_types(&self) -> crate::params::Columns {
        match &self.guard {
            Some(g) => g.column_types(),
            None => self.db.column_types().await,
        }
    }

    pub fn database(&self) -> &Disql {
        &self.db
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            let _ = guard.glue.storage.rollback();
        }
    }
}
