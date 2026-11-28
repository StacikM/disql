//! Converting rows to and from the JSON text stored in Discord messages.
//!
//! A row in a table with columns is stored as a JSON object, `{"column": value, ...}`,
//! in column order. A row in a schemaless table (`CREATE TABLE t;`) is the JSON document itself.
//! Values are written as plain JSON so people can read and write them by hand. The table's
//! schema says how to turn them back into SQL values.

use crate::error::{DisqlError, Result};
use gluesql_core::{
    ast::{ColumnUniqueOption, DataType},
    data::{Key, Schema, Value},
};
use serde_json::{Map, Number, Value as Json};
use std::str::FromStr;

/// Turns a SQL value into plain JSON.
pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(v) => Json::Bool(*v),
        Value::I8(v) => (*v).into(),
        Value::I16(v) => (*v).into(),
        Value::I32(v) => (*v).into(),
        Value::I64(v) => (*v).into(),
        Value::U8(v) => (*v).into(),
        Value::U16(v) => (*v).into(),
        Value::U32(v) => (*v).into(),
        Value::U64(v) => (*v).into(),
        // Numbers that don't fit in 64 bits or would lose precision are written as strings.
        Value::I128(v) => match i64::try_from(*v) {
            Ok(v) => v.into(),
            Err(_) => Json::String(v.to_string()),
        },
        Value::U128(v) => match u64::try_from(*v) {
            Ok(v) => v.into(),
            Err(_) => Json::String(v.to_string()),
        },
        Value::F32(v) => float_json(f64::from(*v)),
        Value::F64(v) => float_json(*v),
        Value::Decimal(v) => Json::String(v.to_string()),
        Value::Str(v) => Json::String(v.clone()),
        Value::Map(map) => Json::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
        Value::List(list) => Json::Array(list.iter().map(value_to_json).collect()),
        // Everything else (dates, times, bytes as hex, UUIDs, IPs, intervals, points)
        // uses GlueSQL's text form, which `cast` can read back.
        other => Json::String(String::from(other)),
    }
}

fn float_json(v: f64) -> Json {
    match Number::from_f64(v) {
        Some(n) => Json::Number(n),
        None => Json::String(v.to_string()), // NaN / inf
    }
}

/// Turns plain JSON into a SQL value of the given type.
pub fn json_to_value(json: &Json, data_type: &DataType) -> Result<Value> {
    let value = match (json, data_type) {
        (Json::Null, _) => return Ok(Value::Null),
        (Json::Object(_) | Json::Array(_), DataType::Map | DataType::List) => {
            Value::try_from(json.clone())?
        }
        (Json::Object(_) | Json::Array(_), _) => {
            return Err(DisqlError::Row(format!(
                "expected a {data_type} value, got a JSON object or array"
            )));
        }
        (Json::Bool(b), DataType::Boolean) => Value::Bool(*b),
        (Json::Bool(b), _) => Value::Bool(*b).cast(data_type)?,
        (Json::Number(n), DataType::Text) => Value::Str(n.to_string()),
        (Json::Number(n), _) => Value::Str(n.to_string()).cast(data_type)?,
        (Json::String(s), DataType::Text) => Value::Str(s.clone()),
        (Json::String(s), DataType::Map) => Value::parse_json_map(s)?,
        (Json::String(s), DataType::List) => Value::parse_json_list(s)?,
        (Json::String(s), DataType::Float | DataType::Float32) if is_special_float(s) => {
            let f = f64::from_str(s).map_err(|e| DisqlError::Row(e.to_string()))?;
            Value::F64(f).cast(data_type)?
        }
        (Json::String(s), _) => Value::Str(s.clone()).cast(data_type)?,
    };
    Ok(value)
}

fn is_special_float(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "nan" | "inf" | "-inf" | "+inf" | "infinity" | "-infinity"
    )
}

/// The position of the primary key column, if the table has one.
pub fn primary_key_index(schema: &Schema) -> Option<usize> {
    schema
        .column_defs
        .as_ref()?
        .iter()
        .position(|c| c.unique == Some(ColumnUniqueOption { is_primary: true }))
}

/// Writes a row as JSON text, ready to be stored in a message.
pub fn encode_row(schema: &Schema, row: &[Value]) -> String {
    let json = match &schema.column_defs {
        Some(columns) => {
            let mut map = Map::new();
            for (column, value) in columns.iter().zip(row) {
                map.insert(column.name.clone(), value_to_json(value));
            }
            Json::Object(map)
        }
        None => row.first().map(value_to_json).unwrap_or(Json::Null),
    };
    json.to_string()
}

/// Reads JSON text from a message back into a row, checking it against the schema.
pub fn decode_row(schema: &Schema, text: &str) -> Result<Vec<Value>> {
    let text = strip_code_block(text);
    let json: Json =
        serde_json::from_str(text).map_err(|e| DisqlError::Row(format!("not valid JSON: {e}")))?;
    let Json::Object(mut map) = json else {
        return Err(DisqlError::Row("a row must be a JSON object".into()));
    };

    let Some(columns) = &schema.column_defs else {
        // Schemaless: the whole object is the row.
        return Ok(vec![Value::try_from(Json::Object(map))?]);
    };

    let mut row = Vec::with_capacity(columns.len());
    for column in columns {
        let value = match map.remove(&column.name) {
            Some(json) => json_to_value(&json, &column.data_type)
                .map_err(|e| DisqlError::Row(format!("column `{}`: {e}", column.name)))?,
            None => Value::Null,
        };
        if value.is_null() && !column.nullable {
            return Err(DisqlError::Row(format!(
                "column `{}` can't be empty (NOT NULL)",
                column.name
            )));
        }
        row.push(value);
    }
    if let Some(extra) = map.keys().next() {
        return Err(DisqlError::Row(format!(
            "table `{}` has no column named `{extra}`",
            schema.table_name
        )));
    }
    Ok(row)
}

/// The primary key of a row, if the table has one.
pub fn row_key(schema: &Schema, row: &[Value]) -> Result<Option<Key>> {
    match primary_key_index(schema) {
        Some(i) => Ok(Some(Key::try_from(&row[i])?)),
        None => Ok(None),
    }
}

/// People often paste rows wrapped in ```json ... ``` blocks, so accept that too.
pub fn strip_code_block(text: &str) -> &str {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.strip_suffix("```").unwrap_or(rest);
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        return rest.trim();
    }
    t
}

/// Writes a value as a SQL literal, for putting values into trigger and procedure SQL.
pub fn value_to_sql_literal(value: &Value) -> String {
    use gluesql_core::ast::ToSql;
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::I8(_)
        | Value::I16(_)
        | Value::I32(_)
        | Value::I64(_)
        | Value::I128(_)
        | Value::U8(_)
        | Value::U16(_)
        | Value::U32(_)
        | Value::U64(_)
        | Value::U128(_)
        | Value::F32(_)
        | Value::F64(_)
        | Value::Decimal(_) => String::from(value),
        Value::Map(_) | Value::List(_) => quote(&value_to_json(value).to_string()),
        Value::Str(s) => quote(s),
        other => {
            let sql = other.to_sql();
            if sql.is_empty() {
                quote(&String::from(other))
            } else {
                sql
            }
        }
    }
}

/// Quotes text as a SQL string literal.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gluesql_core::prelude::Glue;
    use gluesql_memory_storage::MemoryStorage;

    /// Every type survives a trip to JSON text and back.
    #[test]
    fn round_trip_all_types() {
        let mut glue = Glue::new(MemoryStorage::default());
        glue.execute(
            "CREATE TABLE t (
                a BOOLEAN, b INT8, c INT16, d INT32, e INT, f INT128, g UINT8, h UINT16,
                i UINT32, j UINT64, k UINT128, l FLOAT32, m FLOAT, n TEXT, o BYTEA, p INET,
                q DATE, r TIMESTAMP, s TIME, t INTERVAL, u UUID, v MAP, w LIST,
                x DECIMAL, y POINT, z TEXT NULL
            );
            INSERT INTO t VALUES (
                TRUE, 1, 2, 3, 4, 170141183460469231731687303715884105727, 5, 6, 7,
                18446744073709551615, 340282366920938463463374607431768211455, 1.5, 2.25,
                'hello ''quoted''', X'DEADBEEF', '192.168.0.1', '2024-02-29',
                '2024-02-29 13:45:01.123', '13:45:01', INTERVAL '3' DAY,
                '936DA01F9ABD4d9d80C702AF85C822A8', '{\"a\": {\"b\": [1, 2]}}', '[1, \"x\", null]',
                12.3456789012345678901234, POINT(1.5, -2), NULL
            );",
        )
        .unwrap();
        let schema = glue.storage.items["t"].schema.clone();
        let row = glue.storage.items["t"]
            .rows
            .values()
            .next()
            .unwrap()
            .clone();

        let text = encode_row(&schema, &row);
        let back = decode_row(&schema, &text).unwrap();
        assert_eq!(row, back, "json was: {text}");
    }

    #[test]
    fn rejects_bad_rows() {
        let mut glue = Glue::new(MemoryStorage::default());
        glue.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL)")
            .unwrap();
        let schema = glue.storage.items["t"].schema.clone();
        assert!(decode_row(&schema, r#"{"id": 1, "name": "ok"}"#).is_ok());
        assert!(decode_row(&schema, "```json\n{\"id\": 1, \"name\": \"ok\"}\n```").is_ok());
        assert!(decode_row(&schema, r#"{"id": 1}"#).is_err());
        assert!(decode_row(&schema, r#"{"id": "x", "name": "a"}"#).is_err());
        assert!(decode_row(&schema, r#"{"id": 1, "name": "a", "age": 3}"#).is_err());
        assert!(decode_row(&schema, "not json").is_err());
    }
}
