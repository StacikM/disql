//! Working out the types of `$1`, `$2`, ... parameters in prepared statements.
//!
//! Postgres clients often send parameters as plain text without saying their type. GlueSQL is
//! strict (`'9'` doesn't go into an `INT` column), so DisQL looks at where each parameter is
//! used: which column it's compared with, inserted into or assigned to.

use gluesql_core::ast::DataType;
use sqlparser::{
    ast::{
        AssignmentTarget, Expr, Ident, ObjectName, Query, SetExpr, Statement, TableFactor,
        Value as SqlValue, Visit, Visitor,
    },
    dialect::GenericDialect,
    parser::Parser,
};
use std::{collections::HashMap, ops::ControlFlow};

/// Table name → its columns and their types.
pub type Columns = HashMap<String, Vec<(String, DataType)>>;

/// Parameter number (1-based) → the type it should have, where it can be worked out.
pub fn infer(sql: &str, columns: &Columns) -> HashMap<usize, DataType> {
    let Ok(statements) = Parser::parse_sql(&GenericDialect {}, sql) else {
        return HashMap::new();
    };
    let mut v = Infer {
        columns,
        tables: Vec::new(),
        found: HashMap::new(),
    };
    for s in &statements {
        let _ = s.visit(&mut v);
    }
    v.found
}

struct Infer<'a> {
    columns: &'a Columns,
    /// Tables named in the statement, to resolve column names.
    tables: Vec<String>,
    found: HashMap<usize, DataType>,
}

fn placeholder(e: &Expr) -> Option<usize> {
    match e {
        Expr::Value(SqlValue::Placeholder(p)) => p.strip_prefix('$')?.parse().ok(),
        Expr::Nested(inner) => placeholder(inner),
        _ => None,
    }
}

fn last(name: &ObjectName) -> String {
    name.0.last().map(|i| i.value.clone()).unwrap_or_default()
}

impl Infer<'_> {
    fn table_columns(&self, table: &str) -> Option<&Vec<(String, DataType)>> {
        self.columns
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case(table))
            .map(|(_, c)| c)
    }

    /// The type of a column, looking in the given table or else every table in the statement.
    fn column_type(&self, table: Option<&str>, column: &str) -> Option<DataType> {
        let find = |t: &str| {
            self.table_columns(t)?
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(column))
                .map(|(_, ty)| ty.clone())
        };
        if let Some(t) = table
            && let Some(ty) = find(t)
        {
            return Some(ty);
        }
        let mut types = self.tables.iter().filter_map(|t| find(t));
        let first = types.next()?;
        // Only trust it if every table with that column agrees.
        types.all(|t| t == first).then_some(first)
    }

    fn expr_type(&self, e: &Expr) -> Option<DataType> {
        match e {
            Expr::Identifier(Ident { value, .. }) => self.column_type(None, value),
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let col = &parts[parts.len() - 1].value;
                let table = &parts[parts.len() - 2].value;
                self.column_type(Some(table), col)
            }
            Expr::Nested(inner) => self.expr_type(inner),
            _ => None,
        }
    }

    fn set(&mut self, n: usize, ty: DataType) {
        self.found.entry(n).or_insert(ty);
    }

    fn pair(&mut self, a: &Expr, b: &Expr) {
        if let (Some(n), Some(ty)) = (placeholder(a), self.expr_type(b)) {
            self.set(n, ty);
        }
        if let (Some(n), Some(ty)) = (placeholder(b), self.expr_type(a)) {
            self.set(n, ty);
        }
    }
}

impl Visitor for Infer<'_> {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        self.tables.push(last(relation));
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, tf: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table { name, .. } = tf {
            self.tables.push(last(name));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<()> {
        match s {
            Statement::Insert(insert) => {
                let table = last(&insert.table_name);
                self.tables.push(table.clone());
                let cols: Vec<String> = if insert.columns.is_empty() {
                    self.table_columns(&table)
                        .map(|c| c.iter().map(|(n, _)| n.clone()).collect())
                        .unwrap_or_default()
                } else {
                    insert.columns.iter().map(|i| i.value.clone()).collect()
                };
                if let Some(source) = &insert.source
                    && let SetExpr::Values(values) = source.body.as_ref()
                {
                    for row in &values.rows {
                        for (expr, col) in row.iter().zip(&cols) {
                            if let (Some(n), Some(ty)) =
                                (placeholder(expr), self.column_type(Some(&table), col))
                            {
                                self.set(n, ty);
                            }
                        }
                    }
                }
            }
            Statement::Update {
                table, assignments, ..
            } => {
                let name = match &table.relation {
                    TableFactor::Table { name, .. } => Some(last(name)),
                    _ => None,
                };
                if let Some(name) = &name {
                    self.tables.push(name.clone());
                }
                for a in assignments {
                    if let AssignmentTarget::ColumnName(col) = &a.target
                        && let (Some(n), Some(ty)) = (
                            placeholder(&a.value),
                            self.column_type(name.as_deref(), &last(col)),
                        )
                    {
                        self.set(n, ty);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
        if let Some(n) = q.limit.as_ref().and_then(placeholder) {
            self.set(n, DataType::Int);
        }
        if let Some(n) = q.offset.as_ref().and_then(|o| placeholder(&o.value)) {
            self.set(n, DataType::Int);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
        match e {
            Expr::BinaryOp { left, right, .. } => self.pair(left, right),
            Expr::InList { expr, list, .. } => {
                for item in list {
                    self.pair(expr, item);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.pair(expr, low);
                self.pair(expr, high);
            }
            Expr::Like { pattern, .. } | Expr::ILike { pattern, .. } => {
                if let Some(n) = placeholder(pattern) {
                    self.set(n, DataType::Text);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// How a parameter's text is written into SQL, given the type it should have.
pub fn literal(text: Option<&str>, ty: Option<&DataType>) -> String {
    let Some(text) = text else {
        return "NULL".into();
    };
    let is_number = !text.is_empty() && text.trim().parse::<f64>().is_ok();
    match ty {
        Some(
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int
            | DataType::Int128
            | DataType::Uint8
            | DataType::Uint16
            | DataType::Uint32
            | DataType::Uint64
            | DataType::Uint128
            | DataType::Float32
            | DataType::Float
            | DataType::Decimal,
        ) if is_number => text.trim().to_owned(),
        Some(DataType::Boolean) => match text.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "yes" | "on" => "TRUE".into(),
            "f" | "false" | "0" | "no" | "off" => "FALSE".into(),
            _ => crate::codec::quote(text),
        },
        Some(_) => crate::codec::quote(text),
        // Unknown: numbers as numbers, everything else as text.
        None if is_number && !text.starts_with('0') || text == "0" => text.to_owned(),
        None if text.contains('.') && is_number => text.to_owned(),
        None => crate::codec::quote(text),
    }
}

/// The Postgres type to report for a parameter.
pub fn pg_type(ty: Option<&DataType>) -> pgwire::api::Type {
    use pgwire::api::Type;
    match ty {
        Some(DataType::Boolean) => Type::BOOL,
        Some(DataType::Int8 | DataType::Int16) => Type::INT2,
        Some(DataType::Int32 | DataType::Uint8 | DataType::Uint16) => Type::INT4,
        Some(DataType::Int | DataType::Uint32) => Type::INT8,
        Some(DataType::Float32) => Type::FLOAT4,
        Some(DataType::Float) => Type::FLOAT8,
        _ => Type::TEXT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols() -> Columns {
        HashMap::from([
            (
                "users".to_string(),
                vec![
                    ("id".into(), DataType::Int),
                    ("name".into(), DataType::Text),
                    ("ok".into(), DataType::Boolean),
                ],
            ),
            ("posts".to_string(), vec![("user_id".into(), DataType::Int)]),
        ])
    }

    #[test]
    fn infers_types() {
        let c = cols();
        let t = infer(
            "SELECT * FROM users WHERE id > $1 AND name = $2 LIMIT $3",
            &c,
        );
        assert_eq!(t[&1], DataType::Int);
        assert_eq!(t[&2], DataType::Text);
        assert_eq!(t[&3], DataType::Int);
        let t = infer("INSERT INTO users VALUES ($1, $2, $3)", &c);
        assert_eq!(
            (t[&1].clone(), t[&2].clone(), t[&3].clone()),
            (DataType::Int, DataType::Text, DataType::Boolean)
        );
        let t = infer("INSERT INTO users (name, id) VALUES ($1, $2)", &c);
        assert_eq!(
            (t[&1].clone(), t[&2].clone()),
            (DataType::Text, DataType::Int)
        );
        let t = infer("UPDATE users SET name = $1 WHERE id IN ($2, $3)", &c);
        assert_eq!(
            (t[&1].clone(), t[&3].clone()),
            (DataType::Text, DataType::Int)
        );
        let t = infer(
            "SELECT * FROM users u JOIN posts p ON p.user_id = u.id WHERE p.user_id = $1",
            &c,
        );
        assert_eq!(t[&1], DataType::Int);
    }

    #[test]
    fn writes_literals() {
        assert_eq!(literal(Some("9"), Some(&DataType::Int)), "9");
        assert_eq!(literal(Some("9"), Some(&DataType::Text)), "'9'");
        assert_eq!(literal(Some("007"), None), "'007'");
        assert_eq!(literal(Some("42"), None), "42");
        assert_eq!(literal(Some("t"), Some(&DataType::Boolean)), "TRUE");
        assert_eq!(literal(None, Some(&DataType::Int)), "NULL");
        assert_eq!(
            literal(Some("x'); DROP"), Some(&DataType::Int)),
            "'x''); DROP'"
        );
    }
}
