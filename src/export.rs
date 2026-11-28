//! `disql export`: the whole database as a `.sql` file (statements that rebuild it) or as JSON.

use crate::{
    codec,
    commands::{Procedure, Trigger, TriggerAction},
    engine::ExportData,
};
use gluesql_core::{
    ast::ToSql,
    data::{CustomFunction, Schema, Value},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Rows per `INSERT` statement in a `.sql` export.
const ROWS_PER_INSERT: usize = 100;

/// Puts tables that others reference (with `REFERENCES`) first, so the file can be imported in order.
fn ordered(tables: &[(Schema, Vec<Vec<Value>>)]) -> Vec<usize> {
    let names: BTreeMap<&str, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, (s, _))| (s.table_name.as_str(), i))
        .collect();
    let mut done: BTreeSet<usize> = BTreeSet::new();
    let mut order = Vec::new();
    fn visit(
        i: usize,
        tables: &[(Schema, Vec<Vec<Value>>)],
        names: &BTreeMap<&str, usize>,
        done: &mut BTreeSet<usize>,
        visiting: &mut BTreeSet<usize>,
        order: &mut Vec<usize>,
    ) {
        if done.contains(&i) || !visiting.insert(i) {
            return; // already placed, or a loop of references
        }
        for fk in &tables[i].0.foreign_keys {
            if let Some(&j) = names.get(fk.referenced_table_name.as_str())
                && j != i
            {
                visit(j, tables, names, done, visiting, order);
            }
        }
        visiting.remove(&i);
        if done.insert(i) {
            order.push(i);
        }
    }
    for i in 0..tables.len() {
        visit(
            i,
            tables,
            &names,
            &mut done,
            &mut BTreeSet::new(),
            &mut order,
        );
    }
    order
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `CREATE FUNCTION ...` for a function made with `CREATE FUNCTION`.
pub fn function_sql(f: &CustomFunction) -> String {
    let args = f
        .args
        .iter()
        .map(|a| match &a.default {
            Some(d) => format!("{} {} DEFAULT {}", a.name, a.data_type, d.to_sql()),
            None => format!("{} {}", a.name, a.data_type),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE FUNCTION {}({args}) RETURN {}",
        f.func_name,
        f.body.to_sql()
    )
}

/// `CREATE TRIGGER ...` that recreates a trigger.
pub fn trigger_sql(t: &Trigger) -> String {
    let action = match &t.action {
        TriggerAction::Notify { channel, text } => {
            format!("NOTIFY {} {}", quote_ident(channel), codec::quote(text))
        }
        TriggerAction::Sql { sql } => format!("DO $$ {sql} $$"),
    };
    format!(
        "CREATE TRIGGER {} AFTER {} ON {} {action}",
        quote_ident(&t.name),
        t.events.join(" OR "),
        quote_ident(&t.table)
    )
}

/// `CREATE PROCEDURE ...` that recreates a procedure.
pub fn procedure_sql(p: &Procedure) -> String {
    format!(
        "CREATE PROCEDURE {}({}) AS $$\n{}\n$$",
        quote_ident(&p.name),
        p.params.join(", "),
        p.body.trim()
    )
}

fn row_count(data: &ExportData) -> usize {
    data.tables.iter().map(|(_, r)| r.len()).sum()
}

/// A one-line description, like `3 tables, 1,204 rows`.
pub fn summary(data: &ExportData) -> String {
    let t = data.tables.len();
    let r = row_count(data);
    format!(
        "{t} table{}, {r} row{}",
        if t == 1 { "" } else { "s" },
        if r == 1 { "" } else { "s" }
    )
}

/// The whole database as SQL. Running it on an empty database (`disql import`) rebuilds everything.
pub fn to_sql(data: &ExportData, database: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "-- DisQL export of database `{database}`\n-- {}, made by DisQL {} on {}\n-- Restore with: disql import <this file>\n\n",
        summary(data),
        env!("CARGO_PKG_VERSION"),
        gluesql_core::chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
    ));

    for i in ordered(&data.tables) {
        let (schema, rows) = &data.tables[i];
        out.push_str(&format!("-- Table {}\n", schema.table_name));
        out.push_str(&schema.to_ddl());
        out.push('\n');
        let columns = schema.column_defs.as_ref().map(|c| {
            c.iter()
                .map(|c| quote_ident(&c.name))
                .collect::<Vec<_>>()
                .join(", ")
        });
        for chunk in rows.chunks(ROWS_PER_INSERT) {
            let values = chunk
                .iter()
                .map(|row| {
                    let vals = row
                        .iter()
                        .map(codec::value_to_sql_literal)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("({vals})")
                })
                .collect::<Vec<_>>()
                .join(",\n  ");
            match &columns {
                Some(cols) => out.push_str(&format!(
                    "INSERT INTO {} ({cols}) VALUES\n  {values};\n",
                    quote_ident(&schema.table_name)
                )),
                None => out.push_str(&format!(
                    "INSERT INTO {} VALUES\n  {values};\n",
                    quote_ident(&schema.table_name)
                )),
            }
        }
        out.push('\n');
    }
    if !data.functions.is_empty() {
        out.push_str("-- Functions\n");
        for f in &data.functions {
            out.push_str(&function_sql(f));
            out.push_str(";\n");
        }
        out.push('\n');
    }
    if !data.procedures.is_empty() {
        out.push_str("-- Procedures\n");
        for p in &data.procedures {
            out.push_str(&procedure_sql(p));
            out.push_str(";\n");
        }
        out.push('\n');
    }
    if !data.triggers.is_empty() {
        // Last, so importing the rows above doesn't set them off.
        out.push_str("-- Triggers\n");
        for t in &data.triggers {
            out.push_str(&trigger_sql(t));
            out.push_str(";\n");
        }
    }
    out
}

/// The whole database as JSON: every table with its `CREATE TABLE` and its rows as objects.
pub fn to_json(data: &ExportData, database: &str) -> serde_json::Value {
    let tables: Vec<serde_json::Value> = ordered(&data.tables)
        .into_iter()
        .map(|i| {
            let (schema, rows) = &data.tables[i];
            let rows: Vec<serde_json::Value> = rows
                .iter()
                .map(|r| {
                    serde_json::from_str(&codec::encode_row(schema, r))
                        .unwrap_or(serde_json::Value::Null)
                })
                .collect();
            json!({ "name": schema.table_name, "ddl": schema.to_ddl(), "rows": rows })
        })
        .collect();
    json!({
        "disql_export": 1,
        "database": database,
        "exported_at": gluesql_core::chrono::Utc::now().to_rfc3339(),
        "tables": tables,
        "functions": data.functions.iter().map(function_sql).collect::<Vec<_>>(),
        "procedures": data.procedures.iter().map(procedure_sql).collect::<Vec<_>>(),
        "triggers": data.triggers.iter().map(trigger_sql).collect::<Vec<_>>(),
    })
}
