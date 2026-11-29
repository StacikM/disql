//! `disql import`: load data from a `.sql` file, JSON, or a SQLite database.
//!
//! Everything is imported in one transaction: it either all goes in or nothing does, and the
//! rows are written to Discord together at the end (spread over pages, so it's faster).

use crate::{
    Session, codec,
    error::{DisqlError, Result},
};
use gluesql_core::{ast::DataType, data::Value};
use serde_json::{Map, Value as Json};
use std::{collections::BTreeMap, io::Read, path::Path};

const ROWS_PER_INSERT: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// The table to put JSON data in (default: the file's name). Ignored for `.sql` and DisQL exports.
    pub table: Option<String>,
    /// Add rows to tables that already exist, instead of refusing.
    pub append: bool,
}

/// What an import did.
#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    /// (table, rows added, whether the table was created)
    pub tables: Vec<(String, usize, bool)>,
    pub statements: usize,
}

impl ImportReport {
    pub fn summary(&self) -> String {
        if self.tables.is_empty() {
            return format!("ran {} statement(s)", self.statements);
        }
        self.tables
            .iter()
            .map(|(t, n, created)| {
                format!(
                    "{t}: {n} row{}{}",
                    if *n == 1 { "" } else { "s" },
                    if *created { " (new table)" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn err(e: impl std::fmt::Display) -> DisqlError {
    DisqlError::Command(format!("import: {e}"))
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Imports a file, picking the format from its extension (`.sql`, `.sql.gz`, `.json`, `.db`/`.sqlite`).
pub async fn import_file(
    session: &mut Session,
    path: &Path,
    opts: &ImportOptions,
) -> Result<ImportReport> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let read =
        || std::fs::read(path).map_err(|e| err(format!("can't read {}: {e}", path.display())));
    if name.ends_with(".enc") {
        // An encrypted backup from Discord: needs the database's encryption key.
        let cipher = session.database().cipher().await;
        let plain = cipher.open_bytes(&read()?)?;
        let inner = name.trim_end_matches(".enc");
        if inner.ends_with(".gz") {
            let mut text = String::new();
            flate2::read::GzDecoder::new(&plain[..])
                .read_to_string(&mut text)
                .map_err(err)?;
            return import_sql(session, &text).await;
        }
        return import_sql(session, &String::from_utf8(plain).map_err(err)?).await;
    }
    if name.ends_with(".sql.gz") || name.ends_with(".gz") {
        let mut text = String::new();
        flate2::read::GzDecoder::new(&read()?[..])
            .read_to_string(&mut text)
            .map_err(err)?;
        import_sql(session, &text).await
    } else if name.ends_with(".sql") {
        import_sql(session, &String::from_utf8(read()?).map_err(err)?).await
    } else if name.ends_with(".json") {
        let json: Json =
            serde_json::from_slice(&read()?).map_err(|e| err(format!("not valid JSON: {e}")))?;
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "data".into());
        import_json(session, json, &stem, opts).await
    } else if [".db", ".sqlite", ".sqlite3", ".db3"]
        .iter()
        .any(|e| name.ends_with(e))
    {
        import_sqlite(session, path, opts).await
    } else {
        Err(err(
            "unknown file type: use a .sql, .sql.gz, .sql.gz.enc, .json, .db or .sqlite file",
        ))
    }
}

/// Runs `f` inside a transaction (unless one is already open): all or nothing.
async fn in_transaction(session: &mut Session, sql: Vec<String>) -> Result<usize> {
    let own = !session.in_transaction();
    if own {
        session.execute("BEGIN").await?;
    }
    let mut count = 0;
    for stmt in &sql {
        if let Err(e) = session.execute(stmt).await {
            if own {
                let _ = session.execute("ROLLBACK").await;
            }
            let preview: String = stmt.chars().take(120).collect();
            return Err(err(format!("{e}\n  in: {preview}")));
        }
        count += 1;
    }
    if own {
        session.execute("COMMIT").await?;
    }
    Ok(count)
}

/// Runs a file of SQL statements (a DisQL `.sql` export, or any SQL).
pub async fn import_sql(session: &mut Session, text: &str) -> Result<ImportReport> {
    let statements = crate::commands::split_statements(text);
    let has_own_transaction = statements.iter().any(|s| {
        let first = s
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        matches!(first.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK" | "START")
    });
    let count = if has_own_transaction {
        let mut n = 0;
        for s in &statements {
            session.execute(s).await?;
            n += 1;
        }
        n
    } else {
        in_transaction(session, statements).await?
    };
    Ok(ImportReport {
        tables: Vec::new(),
        statements: count,
    })
}

// ---------------------------------------------------------------- JSON

/// Imports JSON: a DisQL JSON export, or ordinary JSON data:
/// - a list of objects → one table (named after the file, or `opts.table`)
/// - an object whose values are lists → one table per key
/// - an object whose values are objects (like `{"bob": {...}, "alice": {...}}`) → one table, with
///   the keys in a `key` column
/// - a list of plain values (like `["bob", "alice"]`) → one table with a `value` column
pub async fn import_json(
    session: &mut Session,
    json: Json,
    default_name: &str,
    opts: &ImportOptions,
) -> Result<ImportReport> {
    if json.get("disql_export").is_some() {
        return import_disql_json(session, &json).await;
    }
    let name = opts
        .table
        .clone()
        .unwrap_or_else(|| default_name.to_owned());
    // (table, rows, primary key column)
    type Set = (String, Vec<Map<String, Json>>, Option<&'static str>);
    let mut sets: Vec<Set> = Vec::new();
    match json {
        Json::Array(items) => sets.push((name, objects(items, "value"), None)),
        // `{"waitlist": [...]}` with --table: use that one list.
        Json::Object(map)
            if opts.table.is_some() && !map.is_empty() && map.values().all(|v| v.is_array()) =>
        {
            if map.len() > 1 {
                let keys = map.keys().cloned().collect::<Vec<_>>().join(", ");
                return Err(err(format!(
                    "the file has several lists ({keys}), so --table can't name them all. Leave out --table to get one table per list"
                )));
            }
            let (_, items) = map.into_iter().next().expect("one entry");
            if let Json::Array(items) = items {
                sets.push((name, objects(items, "value"), None));
            }
        }
        Json::Object(map)
            if !map.is_empty() && map.values().all(|v| v.is_array()) && opts.table.is_none() =>
        {
            for (key, v) in map {
                if let Json::Array(items) = v {
                    sets.push((key, objects(items, "value"), None));
                }
            }
        }
        Json::Object(map) if !map.is_empty() && map.values().all(|v| v.is_object()) => {
            let rows = map
                .into_iter()
                .map(|(k, v)| {
                    let mut obj = Map::new();
                    obj.insert("key".into(), Json::String(k));
                    if let Json::Object(fields) = v {
                        for (f, val) in fields {
                            if f != "key" {
                                obj.insert(f, val);
                            }
                        }
                    }
                    obj
                })
                .collect();
            sets.push((name, rows, Some("key")));
        }
        Json::Object(map) => sets.push((name, vec![map], None)),
        other => sets.push((name, objects(vec![other], "value"), None)),
    }

    let existing = session.column_types().await;
    let mut report = ImportReport::default();
    let mut sql = Vec::new();
    for (table, rows, pk) in sets {
        let existing_cols = existing
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case(&table))
            .map(|(_, c)| c.clone());
        let created = existing_cols.is_none();
        let columns: Vec<(String, DataType)> = match existing_cols {
            Some(_) if !opts.append => {
                return Err(err(format!(
                    "table `{table}` already exists. Use --append to add the rows to it, or --table to pick another name"
                )));
            }
            Some(cols) => cols,
            None => {
                let (create, cols) = infer_table(&table, &rows, pk);
                sql.push(create);
                cols
            }
        };
        let col_names: Vec<&str> = columns.iter().map(|(c, _)| c.as_str()).collect();
        for chunk in rows.chunks(ROWS_PER_INSERT) {
            let mut values = Vec::new();
            for row in chunk {
                let mut vals = Vec::new();
                for (col, ty) in &columns {
                    let json = row.get(col).cloned().unwrap_or(Json::Null);
                    vals.push(codec::value_to_sql_literal(&json_cell(&json, ty).map_err(
                        |e| err(format!("table `{table}`, column `{col}`: {e}")),
                    )?));
                }
                if let Some(extra) = row
                    .keys()
                    .find(|k| !col_names.iter().any(|c| c.eq_ignore_ascii_case(k)))
                {
                    return Err(err(format!("table `{table}` has no column `{extra}`")));
                }
                values.push(format!("({})", vals.join(", ")));
            }
            sql.push(format!(
                "INSERT INTO {} ({}) VALUES {}",
                quote_ident(&table),
                col_names
                    .iter()
                    .map(|c| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", "),
                values.join(", ")
            ));
        }
        report.tables.push((table, rows.len(), created));
    }
    report.statements = in_transaction(session, sql).await?;
    Ok(report)
}

/// Turns list items into objects; plain values go into a column called `column`.
fn objects(items: Vec<Json>, column: &str) -> Vec<Map<String, Json>> {
    items
        .into_iter()
        .map(|item| match item {
            Json::Object(m) => m,
            other => {
                let mut m = Map::new();
                m.insert(column.into(), other);
                m
            }
        })
        .collect()
}

/// A JSON value as a SQL value for a column. Values that don't fit a TEXT column are stored as JSON text.
fn json_cell(json: &Json, ty: &DataType) -> Result<Value> {
    match (json, ty) {
        (Json::Null, _) => Ok(Value::Null),
        (Json::String(s), DataType::Text) => Ok(Value::Str(s.clone())),
        (other, DataType::Text) => Ok(Value::Str(other.to_string())),
        _ => codec::json_to_value(json, ty),
    }
}

/// Works out a table's columns from its rows, and the `CREATE TABLE` for them.
fn infer_table(
    table: &str,
    rows: &[Map<String, Json>],
    pk: Option<&str>,
) -> (String, Vec<(String, DataType)>) {
    // Columns in the order they first appear.
    let mut order: Vec<String> = Vec::new();
    let mut kinds: BTreeMap<String, Vec<&Json>> = BTreeMap::new();
    for row in rows {
        for (k, v) in row {
            if !kinds.contains_key(k) {
                order.push(k.clone());
            }
            kinds.entry(k.clone()).or_default().push(v);
        }
    }
    let mut columns = Vec::new();
    let mut defs = Vec::new();
    for name in &order {
        let values = &kinds[name];
        let present: Vec<&&Json> = values.iter().filter(|v| !v.is_null()).collect();
        let ty = if present.is_empty() {
            DataType::Text
        } else if present.iter().all(|v| v.is_boolean()) {
            DataType::Boolean
        } else if present.iter().all(|v| v.as_i64().is_some()) {
            DataType::Int
        } else if present.iter().all(|v| v.is_number()) {
            DataType::Float
        } else if present.iter().all(|v| v.is_object()) {
            DataType::Map
        } else if present.iter().all(|v| v.is_array()) {
            DataType::List
        } else {
            DataType::Text
        };
        let all_rows_have_it = values.len() == rows.len() && present.len() == rows.len();
        let unique = {
            let mut seen = std::collections::HashSet::new();
            present.iter().all(|v| seen.insert(v.to_string()))
        };
        let is_pk = match pk {
            Some(p) => p == name,
            None => {
                name.eq_ignore_ascii_case("id")
                    && all_rows_have_it
                    && unique
                    && matches!(ty, DataType::Int | DataType::Text)
            }
        };
        let mut def = format!("{} {ty}", quote_ident(name));
        if is_pk {
            def.push_str(" PRIMARY KEY");
        } else if !all_rows_have_it {
            def.push_str(" NULL");
        }
        defs.push(def);
        columns.push((name.clone(), ty));
    }
    if defs.is_empty() {
        defs.push(format!("{} TEXT NULL", quote_ident("value")));
        columns.push(("value".into(), DataType::Text));
    }
    (
        format!("CREATE TABLE {} ({})", quote_ident(table), defs.join(", ")),
        columns,
    )
}

/// Imports a DisQL JSON export (see [`crate::export::to_json`]).
async fn import_disql_json(session: &mut Session, json: &Json) -> Result<ImportReport> {
    let mut sql = Vec::new();
    let mut report = ImportReport::default();
    let tables = json
        .get("tables")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    for t in &tables {
        let ddl = t
            .get("ddl")
            .and_then(|d| d.as_str())
            .ok_or_else(|| err("a table has no `ddl`"))?;
        let schema = gluesql_core::data::Schema::from_ddl(ddl.split(";\n").next().unwrap_or(ddl))?;
        sql.extend(crate::commands::split_statements(ddl));
        let rows = t
            .get("rows")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        for chunk in rows.chunks(ROWS_PER_INSERT) {
            let mut values = Vec::new();
            for row in chunk {
                let decoded = codec::decode_row(&schema, &row.to_string())?;
                let vals = decoded
                    .iter()
                    .map(codec::value_to_sql_literal)
                    .collect::<Vec<_>>();
                values.push(format!("({})", vals.join(", ")));
            }
            sql.push(format!(
                "INSERT INTO {} VALUES {}",
                quote_ident(&schema.table_name),
                values.join(", ")
            ));
        }
        report
            .tables
            .push((schema.table_name.clone(), rows.len(), true));
    }
    for key in ["functions", "procedures", "triggers"] {
        for s in json
            .get(key)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(s) = s.as_str() {
                sql.push(s.to_owned());
            }
        }
    }
    report.statements = in_transaction(session, sql).await?;
    Ok(report)
}

// ---------------------------------------------------------------- SQLite

/// The DisQL type for a SQLite column, from its declared type (SQLite's "type affinity" rules).
fn sqlite_type(declared: &str) -> DataType {
    let d = declared.to_ascii_uppercase();
    if d.contains("INT") {
        DataType::Int
    } else if d.contains("CHAR") || d.contains("CLOB") || d.contains("TEXT") {
        DataType::Text
    } else if d.contains("BLOB") {
        DataType::Bytea
    } else if d.contains("REAL") || d.contains("FLOA") || d.contains("DOUB") {
        DataType::Float
    } else if d.contains("BOOL") {
        DataType::Boolean
    } else if d.is_empty() {
        DataType::Text
    } else {
        // NUMERIC, DECIMAL, DATE, ... SQLite stores these however it likes; checked below.
        DataType::Float
    }
}

fn sqlite_value(v: rusqlite::types::Value) -> Value {
    use rusqlite::types::Value as S;
    match v {
        S::Null => Value::Null,
        S::Integer(i) => Value::I64(i),
        S::Real(f) => Value::F64(f),
        S::Text(t) => Value::Str(t),
        S::Blob(b) => Value::Bytea(b),
    }
}

/// Makes a value fit a column type, or says it doesn't.
fn fit(v: &Value, ty: &DataType) -> Option<Value> {
    Some(match (v, ty) {
        (Value::Null, _) => Value::Null,
        (Value::I64(_), DataType::Int)
        | (Value::F64(_), DataType::Float)
        | (Value::Bytea(_), DataType::Bytea) => v.clone(),
        (Value::I64(i), DataType::Float) => Value::F64(*i as f64),
        (Value::I64(i), DataType::Boolean) if *i == 0 || *i == 1 => Value::Bool(*i == 1),
        (Value::Str(s), DataType::Int) => Value::I64(s.trim().parse().ok()?),
        (Value::Str(s), DataType::Float) => Value::F64(s.trim().parse().ok()?),
        (Value::Str(_), DataType::Text) => v.clone(),
        (other, DataType::Text) => Value::Str(crate::output::display_value(other)),
        _ => return None,
    })
}

/// Copies every table from a SQLite database file.
pub async fn import_sqlite(
    session: &mut Session,
    path: &Path,
    opts: &ImportOptions,
) -> Result<ImportReport> {
    // Read everything first (rusqlite isn't async), then import.
    let path = path.to_owned();
    let tables = tokio::task::spawn_blocking(move || read_sqlite(&path))
        .await
        .map_err(err)??;
    let existing = session.column_types().await;
    let mut sql = Vec::new();
    let mut report = ImportReport::default();
    for t in tables {
        let exists = existing.keys().any(|k| k.eq_ignore_ascii_case(&t.name));
        if exists && !opts.append {
            return Err(err(format!(
                "table `{}` already exists. Use --append to add the rows to it",
                t.name
            )));
        }
        if !exists {
            let defs: Vec<String> = t
                .columns
                .iter()
                .map(|c| {
                    let mut d = format!("{} {}", quote_ident(&c.name), c.ty);
                    if c.primary_key {
                        d.push_str(" PRIMARY KEY");
                    } else if !c.not_null {
                        d.push_str(" NULL");
                    }
                    d
                })
                .collect();
            sql.push(format!(
                "CREATE TABLE {} ({})",
                quote_ident(&t.name),
                defs.join(", ")
            ));
        }
        let cols = t
            .columns
            .iter()
            .map(|c| quote_ident(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        for chunk in t.rows.chunks(ROWS_PER_INSERT) {
            let values: Vec<String> = chunk
                .iter()
                .map(|r| {
                    format!(
                        "({})",
                        r.iter()
                            .map(codec::value_to_sql_literal)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })
                .collect();
            sql.push(format!(
                "INSERT INTO {} ({cols}) VALUES {}",
                quote_ident(&t.name),
                values.join(", ")
            ));
        }
        report.tables.push((t.name, t.rows.len(), !exists));
    }
    report.statements = in_transaction(session, sql).await?;
    Ok(report)
}

struct SqliteColumn {
    name: String,
    ty: DataType,
    not_null: bool,
    primary_key: bool,
}

struct SqliteTable {
    name: String,
    columns: Vec<SqliteColumn>,
    rows: Vec<Vec<Value>>,
}

fn read_sqlite(path: &Path) -> Result<Vec<SqliteTable>> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| err(format!("can't open {}: {e}", path.display())))?;
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY rowid")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .map_err(err)?;
    let mut out = Vec::new();
    for name in names {
        // (name, declared type, not null, pk position)
        let info: Vec<(String, String, bool, i64)> = conn
            .prepare(&format!("PRAGMA table_info({})", quote_ident(&name)))
            .and_then(|mut s| {
                s.query_map([], |r| {
                    Ok((
                        r.get(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(5)?,
                    ))
                })?
                .collect()
            })
            .map_err(err)?;
        let single_pk = info.iter().filter(|c| c.3 > 0).count() == 1;
        let mut columns: Vec<SqliteColumn> = info
            .iter()
            .map(|(n, t, nn, pk)| SqliteColumn {
                name: n.clone(),
                ty: sqlite_type(t),
                not_null: *nn,
                primary_key: single_pk && *pk > 0,
            })
            .collect();
        let select = format!(
            "SELECT {} FROM {}",
            info.iter()
                .map(|c| quote_ident(&c.0))
                .collect::<Vec<_>>()
                .join(", "),
            quote_ident(&name)
        );
        let raw: Vec<Vec<Value>> = conn
            .prepare(&select)
            .and_then(|mut s| {
                let n = info.len();
                s.query_map([], |r| {
                    (0..n)
                        .map(|i| r.get::<_, rusqlite::types::Value>(i).map(sqlite_value))
                        .collect()
                })?
                .collect()
            })
            .map_err(err)?;
        // SQLite lets any value go in any column. If a column has values that don't fit its type, make it TEXT.
        for (i, col) in columns.iter_mut().enumerate() {
            if raw.iter().any(|r| fit(&r[i], &col.ty).is_none()) {
                col.ty = DataType::Text;
            }
        }
        let rows = raw
            .iter()
            .map(|r| {
                r.iter()
                    .zip(&columns)
                    .map(|(v, c)| fit(v, &c.ty).unwrap_or(Value::Null))
                    .collect()
            })
            .collect();
        out.push(SqliteTable {
            name,
            columns,
            rows,
        });
    }
    Ok(out)
}
