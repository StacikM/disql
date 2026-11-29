//! The storage GlueSQL runs queries against.
//!
//! Every read comes from the copy of the database kept in memory. Writes change that copy
//! and also mark what changed as "dirty". Once a statement (or a whole transaction) finishes,
//! [`crate::sync`] writes the dirty parts to Discord.
//!
//! The in-memory state uses persistent data structures (the `im` crate), so copying it is
//! nearly free. That makes transactions simple: `BEGIN` keeps a copy and `ROLLBACK` puts it back.

use crate::remote::Id;
use gluesql_core::{
    ast::{ColumnDef, IndexOperator, OrderByExpr},
    chrono::Utc,
    data::{
        CustomFunction as StructCustomFunction, Key, Schema, SchemaIndex, SchemaIndexOrd, Value,
    },
    error::{AlterTableError, Error, IndexError, Result},
    store::{
        AlterTable, CustomFunction, CustomFunctionMut, Index, IndexMut, Metadata, NativeQuery,
        Planner, RowIter, ScanColumns, Store, StoreMut, Transaction,
    },
};
use im::{HashMap, HashSet, OrdMap, Vector};

/// DisQL's own number for a table. It stays the same when the table is renamed.
pub type TableId = u64;

/// Where a row is stored in Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loc {
    pub thread: Id,
    pub message: Id,
    /// Whether one of DisQL's bots wrote the message, which decides whether DisQL can edit it.
    pub own: bool,
}

/// A page (forum post) holding rows.
#[derive(Debug, Clone)]
pub struct Page {
    pub thread: Id,
    pub count: usize,
    pub full: bool,
}

#[derive(Debug, Clone)]
pub struct TableState {
    pub id: TableId,
    pub schema: Schema,
    /// The table's forum channel. `None` until the table has been created on Discord.
    pub channel: Option<Id>,
    /// The message in `_disql/schemas` describing this table.
    pub schema_message: Option<Id>,
    pub pages: Vec<Page>,
    pub rows: OrdMap<Key, Vec<Value>>,
    pub locs: HashMap<Key, Loc>,
}

impl TableState {
    pub fn new(id: TableId, schema: Schema) -> Self {
        Self {
            id,
            schema,
            channel: None,
            schema_message: None,
            pages: Vec::new(),
            rows: OrdMap::new(),
            locs: HashMap::new(),
        }
    }

    pub fn column_names(&self) -> Vec<String> {
        self.schema
            .column_defs
            .as_ref()
            .map(|c| c.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Insert,
    Update,
    Delete,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Insert => "INSERT",
            ChangeKind::Update => "UPDATE",
            ChangeKind::Delete => "DELETE",
        }
    }
}

/// One row that changed. Triggers run on these.
#[derive(Debug, Clone)]
pub struct Change {
    pub table: String,
    pub kind: ChangeKind,
    pub columns: Vec<String>,
    pub old: Option<Vec<Value>>,
    pub new: Option<Vec<Value>>,
}

/// The whole database, in memory.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub names: HashMap<String, TableId>,
    pub tables: HashMap<TableId, TableState>,
    pub functions: HashMap<String, StructCustomFunction>,
    /// Which message holds which row, so DisQL knows what changed when someone edits or
    /// deletes a message on Discord.
    pub by_message: HashMap<Id, (TableId, Key)>,

    // What needs writing to Discord:
    pub dirty_rows: HashSet<(TableId, Key)>,
    pub dirty_tables: HashSet<TableId>,
    pub dirty_functions: bool,
    pub dropped: Vector<TableState>,
    /// The message in `_disql/schemas` that holds `CREATE FUNCTION` functions.
    pub functions_message: Option<Id>,

    /// Row changes since the last time triggers ran.
    pub changes: Vector<Change>,
    /// Encrypts row messages written to Discord (or leaves them plain).
    pub cipher: std::sync::Arc<crate::crypto::Cipher>,
    next_id: u64,
}

impl State {
    pub fn next_id(&mut self) -> u64 {
        // Real Discord IDs are far bigger than this, so these never clash with
        // the message-ID keys of rows loaded from Discord.
        self.next_id += 1;
        self.next_id
    }

    pub fn table(&self, name: &str) -> Option<&TableState> {
        self.names.get(name).and_then(|id| self.tables.get(id))
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut TableState> {
        let id = *self.names.get(name)?;
        self.tables.get_mut(&id)
    }

    pub fn has_unsynced_changes(&self) -> bool {
        !self.dirty_rows.is_empty()
            || !self.dirty_tables.is_empty()
            || !self.dropped.is_empty()
            || self.dirty_functions
    }

    fn not_found(name: &str) -> Error {
        AlterTableError::TableNotFound(name.to_owned()).into()
    }

    /// Sets (or removes, with `None`) one row, records the change for triggers, and marks it
    /// to be written to Discord.
    pub fn put_row(&mut self, table_id: TableId, key: Key, row: Option<Vec<Value>>) {
        self.apply_row(table_id, key, row, true, true);
    }

    /// Sets or removes a row. `record` decides whether triggers see it, `dirty` whether
    /// it gets written to Discord (it doesn't when the change came *from* Discord).
    pub fn apply_row(
        &mut self,
        table_id: TableId,
        key: Key,
        row: Option<Vec<Value>>,
        record: bool,
        dirty: bool,
    ) {
        let Some(table) = self.tables.get_mut(&table_id) else {
            return;
        };
        let old = match &row {
            Some(row) => table.rows.insert(key.clone(), row.clone()),
            None => table.rows.remove(&key),
        };
        let kind = match (&old, &row) {
            (None, Some(_)) => ChangeKind::Insert,
            (Some(_), Some(_)) => ChangeKind::Update,
            (Some(_), None) => ChangeKind::Delete,
            (None, None) => return,
        };
        if dirty {
            self.dirty_rows.insert((table_id, key));
        }
        if !record {
            return;
        }
        let change = Change {
            table: table.schema.table_name.clone(),
            kind,
            columns: table.column_names(),
            old,
            new: row,
        };
        self.changes.push_back(change);
    }

    /// Finds the table that a page (thread) belongs to.
    pub fn table_of_thread(&self, thread: Id) -> Option<TableId> {
        self.tables
            .values()
            .find(|t| t.pages.iter().any(|p| p.thread == thread))
            .map(|t| t.id)
    }

    pub fn table_of_channel(&self, channel: Id) -> Option<TableId> {
        self.tables
            .values()
            .find(|t| t.channel == Some(channel))
            .map(|t| t.id)
    }
}

/// GlueSQL storage backed by Discord.
#[derive(Debug, Default)]
pub struct DiscordStorage {
    pub state: State,
    /// A copy of the state from before the current transaction, for `ROLLBACK`.
    saved: Option<State>,
    /// True inside `BEGIN ... COMMIT`. False for the one-statement transactions
    /// GlueSQL wraps around everything else.
    explicit: bool,
}

impl DiscordStorage {
    pub fn new(state: State) -> Self {
        Self {
            state,
            saved: None,
            explicit: false,
        }
    }

    /// Whether a `BEGIN` is waiting for its `COMMIT`/`ROLLBACK`.
    pub fn in_transaction(&self) -> bool {
        self.saved.is_some() && self.explicit
    }

    fn table_mut(&mut self, name: &str) -> Result<&mut TableState> {
        self.state
            .table_mut(name)
            .ok_or_else(|| State::not_found(name))
    }

    /// Changes a table's schema, given its rows' new values.
    fn rewrite_table(
        &mut self,
        table_name: &str,
        f: impl FnOnce(&mut Schema) -> Result<()>,
        row_fn: impl Fn(&mut Vec<Value>),
    ) -> Result<()> {
        let table = self.table_mut(table_name)?;
        f(&mut table.schema)?;
        let keys: Vec<Key> = table.rows.keys().cloned().collect();
        let id = table.id;
        table.rows = table
            .rows
            .iter()
            .map(|(key, row)| {
                let mut row = row.clone();
                row_fn(&mut row);
                (key.clone(), row)
            })
            .collect();
        self.state.dirty_tables.insert(id);
        // Every row has to be rewritten, because the message text has the column names in it.
        for key in keys {
            self.state.dirty_rows.insert((id, key));
        }
        Ok(())
    }
}

impl Store for DiscordStorage {
    fn fetch_schema(&self, table_name: &str) -> Result<Option<Schema>> {
        Ok(self.state.table(table_name).map(|t| t.schema.clone()))
    }

    fn fetch_all_schemas(&self) -> Result<Vec<Schema>> {
        let mut schemas: Vec<Schema> = self
            .state
            .tables
            .values()
            .map(|t| t.schema.clone())
            .collect();
        schemas.sort_by(|a, b| a.table_name.cmp(&b.table_name));
        Ok(schemas)
    }

    fn fetch_data(&self, table_name: &str, key: &Key) -> Result<Option<Vec<Value>>> {
        Ok(self
            .state
            .table(table_name)
            .and_then(|t| t.rows.get(key).cloned()))
    }

    fn scan_data<'a>(&'a self, table_name: &str, columns: ScanColumns<'_>) -> Result<RowIter<'a>> {
        let Some(table) = self.state.table(table_name) else {
            return Ok(Box::new(std::iter::empty()));
        };
        let selected: Option<Vec<usize>> = match columns {
            ScanColumns::All => None,
            ScanColumns::Selected(cols) => Some(cols.iter().map(|(_, i)| *i).collect()),
        };
        let iter = table.rows.iter().map(move |(key, row)| {
            let row = match &selected {
                None => row.clone(),
                Some(idx) => idx.iter().map(|i| row[*i].clone()).collect(),
            };
            Ok((key.clone(), row))
        });
        Ok(Box::new(iter))
    }
}

impl StoreMut for DiscordStorage {
    fn insert_schema(&mut self, schema: &Schema) -> Result<()> {
        let state = &mut self.state;
        match state.names.get(&schema.table_name) {
            Some(id) => {
                let id = *id;
                if let Some(t) = state.tables.get_mut(&id) {
                    t.schema = schema.clone();
                }
                state.dirty_tables.insert(id);
            }
            None => {
                let id = state.next_id();
                state.tables.insert(id, TableState::new(id, schema.clone()));
                state.names.insert(schema.table_name.clone(), id);
                state.dirty_tables.insert(id);
            }
        }
        Ok(())
    }

    fn delete_schema(&mut self, table_name: &str) -> Result<()> {
        let state = &mut self.state;
        let Some(id) = state.names.remove(table_name) else {
            return Ok(());
        };
        if let Some(table) = state.tables.remove(&id) {
            state.dirty_rows.retain(|(t, _)| *t != id);
            state.dirty_tables.remove(&id);
            if table.channel.is_some() || table.schema_message.is_some() {
                state.dropped.push_back(table);
            }
        }
        Ok(())
    }

    fn append_data(&mut self, table_name: &str, rows: Vec<Vec<Value>>) -> Result<()> {
        let id = self.table_mut(table_name)?.id;
        for row in rows {
            let key = Key::U64(self.state.next_id());
            self.state.put_row(id, key, Some(row));
        }
        Ok(())
    }

    fn insert_data(&mut self, table_name: &str, rows: Vec<(Key, Vec<Value>)>) -> Result<()> {
        let id = self.table_mut(table_name)?.id;
        for (key, row) in rows {
            self.state.put_row(id, key, Some(row));
        }
        Ok(())
    }

    fn delete_data(&mut self, table_name: &str, keys: Vec<Key>) -> Result<()> {
        let id = self.table_mut(table_name)?.id;
        for key in keys {
            self.state.put_row(id, key, None);
        }
        Ok(())
    }
}

impl AlterTable for DiscordStorage {
    fn rename_schema(&mut self, table_name: &str, new_table_name: &str) -> Result<()> {
        if self.state.names.contains_key(new_table_name) {
            return Err(Error::StorageMsg(format!(
                "table `{new_table_name}` already exists"
            )));
        }
        let id = self
            .state
            .names
            .remove(table_name)
            .ok_or_else(|| State::not_found(table_name))?;
        self.state.names.insert(new_table_name.to_owned(), id);
        if let Some(t) = self.state.tables.get_mut(&id) {
            new_table_name.clone_into(&mut t.schema.table_name);
        }
        // The rows don't contain the table name, so only the schema and the forum change.
        self.state.dirty_tables.insert(id);
        Ok(())
    }

    fn rename_column(&mut self, table_name: &str, old: &str, new: &str) -> Result<()> {
        self.rewrite_table(
            table_name,
            |schema| {
                let defs = schema
                    .column_defs
                    .as_mut()
                    .ok_or_else(|| AlterTableError::SchemalessTableFound(table_name.to_owned()))?;
                if defs.iter().any(|c| c.name == new) {
                    return Err(AlterTableError::AlreadyExistingColumn(new.to_owned()).into());
                }
                let col = defs
                    .iter_mut()
                    .find(|c| c.name == old)
                    .ok_or(AlterTableError::RenamingColumnNotFound)?;
                new.clone_into(&mut col.name);
                Ok(())
            },
            |_| {},
        )
    }

    fn add_column(
        &mut self,
        table_name: &str,
        column_def: &ColumnDef,
        default: Value,
    ) -> Result<()> {
        self.rewrite_table(
            table_name,
            |schema| {
                let defs = schema
                    .column_defs
                    .as_mut()
                    .ok_or_else(|| AlterTableError::SchemalessTableFound(table_name.to_owned()))?;
                if defs.iter().any(|c| c.name == column_def.name) {
                    return Err(
                        AlterTableError::AlreadyExistingColumn(column_def.name.clone()).into(),
                    );
                }
                defs.push(column_def.clone());
                Ok(())
            },
            |row| row.push(default.clone()),
        )
    }

    fn drop_column(&mut self, table_name: &str, column_name: &str, if_exists: bool) -> Result<()> {
        let Some(table) = self.state.table(table_name) else {
            return Err(State::not_found(table_name));
        };
        let defs = table
            .schema
            .column_defs
            .as_ref()
            .ok_or_else(|| AlterTableError::SchemalessTableFound(table_name.to_owned()))?;
        let Some(index) = defs.iter().position(|c| c.name == column_name) else {
            if if_exists {
                return Ok(());
            }
            return Err(AlterTableError::DroppingColumnNotFound(column_name.to_owned()).into());
        };
        self.rewrite_table(
            table_name,
            |schema| {
                if let Some(defs) = schema.column_defs.as_mut() {
                    defs.remove(index);
                }
                Ok(())
            },
            |row| {
                if row.len() > index {
                    row.remove(index);
                }
            },
        )
    }
}

impl Index for DiscordStorage {
    fn scan_indexed_data<'a>(
        &'a self,
        _table_name: &str,
        _index_name: &str,
        _asc: Option<bool>,
        _cmp_value: Option<(&IndexOperator, Value)>,
    ) -> Result<RowIter<'a>> {
        // GlueSQL's default planner never picks an index, so this is never called.
        // Every query already runs on the in-memory copy, which is fast anyway.
        Err(Error::StorageMsg(
            "[DisQL] index scans are not supported".to_owned(),
        ))
    }
}

/// `CREATE INDEX` is accepted and saved with the schema so tools that make indexes don't
/// break. Queries don't need it: they run on the in-memory copy.
impl IndexMut for DiscordStorage {
    fn create_index(
        &mut self,
        table_name: &str,
        index_name: &str,
        column: &OrderByExpr,
    ) -> Result<()> {
        let table = self.table_mut(table_name)?;
        if table.schema.indexes.iter().any(|i| i.name == index_name) {
            return Err(IndexError::IndexNameAlreadyExists(index_name.to_owned()).into());
        }
        table.schema.indexes.push(SchemaIndex {
            name: index_name.to_owned(),
            expr: column.expr.clone(),
            order: match column.asc {
                Some(true) => SchemaIndexOrd::Asc,
                Some(false) => SchemaIndexOrd::Desc,
                None => SchemaIndexOrd::Both,
            },
            created: Utc::now().naive_utc(),
        });
        let id = table.id;
        self.state.dirty_tables.insert(id);
        Ok(())
    }

    fn drop_index(&mut self, table_name: &str, index_name: &str) -> Result<()> {
        let table = self.table_mut(table_name)?;
        let before = table.schema.indexes.len();
        table.schema.indexes.retain(|i| i.name != index_name);
        if table.schema.indexes.len() == before {
            return Err(IndexError::IndexNameDoesNotExist(index_name.to_owned()).into());
        }
        let id = table.id;
        self.state.dirty_tables.insert(id);
        Ok(())
    }
}

impl Transaction for DiscordStorage {
    fn begin(&mut self, autocommit: bool) -> Result<bool> {
        if self.saved.is_some() {
            if autocommit {
                // Already inside BEGIN ... COMMIT: this statement is part of it.
                return Ok(false);
            }
            return Err(Error::StorageMsg(
                "a transaction is already running (nested transactions aren't supported)".into(),
            ));
        }
        self.saved = Some(self.state.clone());
        self.explicit = !autocommit;
        Ok(autocommit)
    }

    fn rollback(&mut self) -> Result<()> {
        if let Some(saved) = self.saved.take() {
            self.state = saved;
        }
        self.explicit = false;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.saved = None;
        self.explicit = false;
        Ok(())
    }
}

impl CustomFunction for DiscordStorage {
    fn fetch_function<'a>(&'a self, func_name: &str) -> Result<Option<&'a StructCustomFunction>> {
        Ok(self.state.functions.get(&func_name.to_uppercase()))
    }

    fn fetch_all_functions(&self) -> Result<Vec<&StructCustomFunction>> {
        Ok(self.state.functions.values().collect())
    }
}

impl CustomFunctionMut for DiscordStorage {
    fn insert_function(&mut self, func: StructCustomFunction) -> Result<()> {
        self.state
            .functions
            .insert(func.func_name.to_uppercase(), func);
        self.state.dirty_functions = true;
        Ok(())
    }

    fn delete_function(&mut self, func_name: &str) -> Result<()> {
        self.state.functions.remove(&func_name.to_uppercase());
        self.state.dirty_functions = true;
        Ok(())
    }
}

impl Metadata for DiscordStorage {}
impl NativeQuery for DiscordStorage {}
impl Planner for DiscordStorage {}
