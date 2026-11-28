//! Statement results, and printing them as text tables.

use gluesql_core::{
    data::Value,
    executor::{Payload, PayloadVariable},
};
use std::collections::BTreeSet;

/// The result of one statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// Rows from a `SELECT` (or `SHOW ...`).
    Rows {
        labels: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// A statement that did something, like `INSERT` (with how many rows) or `CREATE TABLE`.
    Done { tag: String, rows: Option<usize> },
}

impl Output {
    fn done(tag: &str) -> Self {
        Output::Done {
            tag: tag.into(),
            rows: None,
        }
    }

    fn count(tag: &str, n: usize) -> Self {
        Output::Done {
            tag: tag.into(),
            rows: Some(n),
        }
    }
}

impl From<Payload> for Output {
    fn from(p: Payload) -> Self {
        match p {
            Payload::Select { labels, rows } => Output::Rows { labels, rows },
            Payload::SelectMap(maps) => {
                // Rows from schemaless tables can each have different fields: use them all.
                let labels: Vec<String> = maps
                    .iter()
                    .flat_map(|m| m.keys().cloned())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let rows = maps
                    .into_iter()
                    .map(|m| {
                        labels
                            .iter()
                            .map(|l| m.get(l).cloned().unwrap_or(Value::Null))
                            .collect()
                    })
                    .collect();
                Output::Rows { labels, rows }
            }
            Payload::ShowColumns(cols) => Output::Rows {
                labels: vec!["column".into(), "type".into()],
                rows: cols
                    .into_iter()
                    .map(|(name, ty)| vec![Value::Str(name), Value::Str(ty.to_string())])
                    .collect(),
            },
            Payload::ShowVariable(v) => match v {
                PayloadVariable::Tables(t) => one_column("table", t),
                PayloadVariable::Functions(f) => one_column("function", f),
                PayloadVariable::Version(v) => one_column("version", vec![v]),
            },
            Payload::Create => Output::done("CREATE"),
            Payload::Insert(n) => Output::count("INSERT", n),
            Payload::Delete(n) => Output::count("DELETE", n),
            Payload::Update(n) => Output::count("UPDATE", n),
            Payload::DropTable(n) => Output::count("DROP TABLE", n),
            Payload::DropFunction => Output::done("DROP FUNCTION"),
            Payload::AlterTable => Output::done("ALTER TABLE"),
            Payload::CreateIndex => Output::done("CREATE INDEX"),
            Payload::DropIndex => Output::done("DROP INDEX"),
            Payload::StartTransaction => Output::done("BEGIN"),
            Payload::Commit => Output::done("COMMIT"),
            Payload::Rollback => Output::done("ROLLBACK"),
        }
    }
}

pub(crate) fn one_column(label: &str, values: Vec<String>) -> Output {
    Output::Rows {
        labels: vec![label.into()],
        rows: values.into_iter().map(|v| vec![Value::Str(v)]).collect(),
    }
}

/// How a value is shown in tables.
pub fn display_value(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Map(_) | Value::List(_) => crate::codec::value_to_json(v).to_string(),
        other => String::from(other),
    }
}

/// Prints a result like `psql` does.
pub fn render(output: &Output) -> String {
    match output {
        Output::Done { tag, rows: Some(n) } => format!("{tag} {n}"),
        Output::Done { tag, rows: None } => tag.clone(),
        Output::Rows { labels, rows } => {
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|r| r.iter().map(display_value).map(|s| one_line(&s)).collect())
                .collect();
            let mut widths: Vec<usize> = labels.iter().map(|l| l.chars().count()).collect();
            for row in &cells {
                for (i, c) in row.iter().enumerate() {
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(c.chars().count());
                    }
                }
            }
            let line = |cols: &[String]| {
                cols.iter()
                    .zip(&widths)
                    .map(|(c, w)| format!(" {c:<w$} "))
                    .collect::<Vec<_>>()
                    .join("|")
                    .trim_end()
                    .to_owned()
            };
            let mut out = String::new();
            out.push_str(&line(labels));
            out.push('\n');
            out.push_str(
                &widths
                    .iter()
                    .map(|w| "-".repeat(w + 2))
                    .collect::<Vec<_>>()
                    .join("+"),
            );
            out.push('\n');
            for row in &cells {
                out.push_str(&line(row));
                out.push('\n');
            }
            let n = rows.len();
            out.push_str(&format!("({n} row{})", if n == 1 { "" } else { "s" }));
            out
        }
    }
}

fn one_line(s: &str) -> String {
    s.replace('\n', "\\n").replace('\r', "")
}
