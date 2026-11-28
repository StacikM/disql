//! A Postgres-compatible server, so any Postgres client can use DisQL: `psql`, DBeaver,
//! or a Postgres library in any language.
//!
//! ```text
//! psql -h 127.0.0.1 -p 5432 -U disql
//! ```
//!
//! Each connection gets its own [`Session`], so transactions work per connection.
//! Postgres's own catalog tables (`pg_catalog`, `information_schema`) don't exist, so
//! commands like psql's `\d` don't work. Use `SHOW TABLES` and `SHOW COLUMNS FROM t` instead.

use crate::{Disql, Output, Session, commands, error::DisqlError, output::display_value, params};
use async_trait::async_trait;
use futures::stream;
use gluesql_core::{ast::DataType, data::Value};
use pgwire::{
    api::{
        ClientInfo, PgWireServerHandlers, Type,
        auth::{
            AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler,
            cleartext::CleartextPasswordAuthStartupHandler, noop::NoopStartupHandler,
        },
        portal::{Format, Portal},
        query::{ExtendedQueryHandler, SimpleQueryHandler},
        results::{
            DataRowEncoder, DescribePortalResponse, DescribeStatementResponse, FieldInfo,
            QueryResponse, Response, Tag,
        },
        stmt::{NoopQueryParser, StoredStatement},
    },
    error::{ErrorInfo, PgWireError, PgWireResult},
    tokio::process_socket,
    types::format::FormatOptions,
};
use std::{fmt::Debug, sync::Arc};
use tokio::{net::TcpListener, sync::Mutex};
use tracing::{info, warn};

fn pg_error(e: DisqlError) -> PgWireError {
    let code = match &e {
        DisqlError::Sql(_) | DisqlError::Command(_) => "42000",
        DisqlError::Row(_) => "22000",
        DisqlError::Discord(_) => "58000",
        DisqlError::Config(_) => "F0000",
    };
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        e.to_string(),
    )))
}

/// One client connection.
pub struct Connection {
    session: Mutex<Session>,
    parser: Arc<NoopQueryParser>,
}

impl Connection {
    fn new(db: &Disql) -> Self {
        Self {
            session: Mutex::new(db.session()),
            parser: Arc::new(NoopQueryParser::new()),
        }
    }

    async fn run(&self, sql: &str) -> PgWireResult<Vec<Output>> {
        let mut outputs = Vec::new();
        let mut session = self.session.lock().await;
        for stmt in commands::split_statements(sql) {
            match compat(&stmt) {
                Some(out) => outputs.push(out),
                None => outputs.extend(session.execute(&stmt).await.map_err(pg_error)?),
            }
        }
        Ok(outputs)
    }
}

/// Things Postgres clients send that DisQL doesn't do, answered so the clients keep working.
fn compat(stmt: &str) -> Option<Output> {
    let lower = stmt.trim().to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    let done = |tag: &str| {
        Some(Output::Done {
            tag: tag.into(),
            rows: None,
        })
    };
    match first {
        "set" => done("SET"),
        "reset" => done("RESET"),
        "discard" => done("DISCARD"),
        "deallocate" => done("DEALLOCATE"),
        "listen" | "unlisten" => done(&first.to_ascii_uppercase()),
        "show" => {
            let what = lower.trim_start_matches("show").trim();
            let ours = [
                "tables",
                "columns",
                "functions",
                "version",
                "triggers",
                "procedures",
                "indexes",
            ];
            if ours.iter().any(|w| what.starts_with(w)) {
                return None;
            }
            let value = match what {
                "transaction isolation level" => "serializable",
                "server_version" => "16.0",
                "standard_conforming_strings" => "on",
                "client_encoding" | "server_encoding" => "UTF8",
                _ => "",
            };
            Some(Output::Rows {
                labels: vec![what.replace(' ', "_")],
                rows: vec![vec![Value::Str(value.into())]],
            })
        }
        "select" if lower.replace(' ', "") == "selectversion()" => Some(Output::Rows {
            labels: vec!["version".into()],
            rows: vec![vec![Value::Str(format!(
                "PostgreSQL 16.0 (DisQL {}, a database stored on Discord)",
                env!("CARGO_PKG_VERSION")
            ))]],
        }),
        _ => None,
    }
}

fn pg_type(v: &Value) -> Type {
    match v {
        Value::Bool(_) => Type::BOOL,
        Value::I8(_) | Value::I16(_) => Type::INT2,
        Value::I32(_) | Value::U8(_) | Value::U16(_) => Type::INT4,
        Value::I64(_) | Value::U32(_) => Type::INT8,
        Value::I128(_) | Value::U64(_) | Value::U128(_) | Value::Decimal(_) => Type::NUMERIC,
        Value::F32(_) => Type::FLOAT4,
        Value::F64(_) => Type::FLOAT8,
        Value::Bytea(_) => Type::BYTEA,
        Value::Date(_) => Type::DATE,
        Value::Timestamp(_) => Type::TIMESTAMP,
        Value::Time(_) => Type::TIME,
        Value::Uuid(_) => Type::UUID,
        Value::Inet(_) => Type::INET,
        Value::Map(_) | Value::List(_) => Type::JSON,
        _ => Type::TEXT,
    }
}

/// A value in Postgres's text format.
fn pg_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "t" } else { "f" }.into()),
        Value::Bytea(b) => Some(format!("\\x{}", hex(b))),
        other => Some(display_value(other)),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Column info for a result. `typed`: use each column's real type (for the simple protocol);
/// otherwise every column is TEXT, which always matches what was described beforehand.
fn fields(labels: &[String], rows: &[Vec<Value>], typed: bool, format: &Format) -> Vec<FieldInfo> {
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let ty = if typed {
                rows.iter()
                    .filter_map(|r| r.get(i))
                    .find(|v| !v.is_null())
                    .map(pg_type)
                    .unwrap_or(Type::TEXT)
            } else {
                Type::TEXT
            };
            FieldInfo::new(label.clone(), None, None, ty, format.format_for(i))
        })
        .collect()
}

fn to_response(output: Output, typed: bool, format: &Format) -> PgWireResult<Response> {
    match output {
        Output::Rows { labels, rows } => {
            let schema = Arc::new(fields(&labels, &rows, typed, format));
            let opts = FormatOptions::default();
            let mut encoded = Vec::with_capacity(rows.len());
            for row in rows {
                let mut enc = DataRowEncoder::new(schema.clone());
                for (i, v) in row.iter().enumerate() {
                    let f = &schema[i];
                    enc.encode_field_with_type_and_format(
                        &pg_text(v),
                        f.datatype(),
                        f.format(),
                        &opts,
                    )?;
                }
                encoded.push(Ok(enc.take_row()));
            }
            Ok(Response::Query(QueryResponse::new(
                schema,
                stream::iter(encoded),
            )))
        }
        Output::Done { tag, rows } => {
            let tag = match tag.as_str() {
                "CREATE" => "CREATE TABLE".to_owned(),
                _ => tag,
            };
            let mut t = Tag::new(&tag);
            if tag == "INSERT" {
                t = t.with_oid(0);
            }
            if let Some(n) = rows {
                t = t.with_rows(n);
            }
            Ok(Response::Execution(t))
        }
    }
}

#[async_trait]
impl SimpleQueryHandler for Connection {
    async fn do_query<C>(&self, _client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        self.run(query)
            .await?
            .into_iter()
            .map(|o| to_response(o, true, &Format::UnifiedText))
            .collect()
    }
}

/// Puts `$1`, `$2`, ... parameters into the SQL (already written as SQL literals).
fn bind_params(sql: &str, params: &[String]) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == c {
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(chars.len());
            out.extend(&chars[start..i]);
            continue;
        }
        if c == '$' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut end = i + 1;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            let n: usize = chars[i + 1..end]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            if let Some(p) = n.checked_sub(1).and_then(|n| params.get(n)) {
                out.push_str(p);
                i = end;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn count_params(sql: &str) -> usize {
    let mut max = 0;
    let chars: Vec<char> = sql.chars().collect();
    for i in 0..chars.len() {
        if chars[i] == '$' {
            let n: String = chars[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = n.parse::<usize>() {
                max = max.max(n);
            }
        }
    }
    max
}

/// Reads a parameter as text, whatever type and format the client sent it in.
fn param_text(portal: &Portal<String>, i: usize) -> PgWireResult<Option<String>> {
    let ty = portal
        .statement
        .parameter_types
        .get(i)
        .cloned()
        .flatten()
        .unwrap_or(Type::UNKNOWN);
    Ok(match ty {
        Type::BOOL => portal.parameter::<bool>(i, &ty)?.map(|b| b.to_string()),
        Type::INT2 => portal.parameter::<i16>(i, &ty)?.map(|v| v.to_string()),
        Type::INT4 => portal.parameter::<i32>(i, &ty)?.map(|v| v.to_string()),
        Type::INT8 => portal.parameter::<i64>(i, &ty)?.map(|v| v.to_string()),
        Type::FLOAT4 => portal.parameter::<f32>(i, &ty)?.map(|v| v.to_string()),
        Type::FLOAT8 => portal.parameter::<f64>(i, &ty)?.map(|v| v.to_string()),
        _ => portal.parameter::<String>(i, &Type::TEXT)?,
    })
}

/// Whether running the statement only reads (so it's safe to run it just to describe the result).
fn is_read_only(sql: &str) -> bool {
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(first.as_str(), "select" | "show" | "values" | "with")
}

fn client_type(t: &Type) -> Option<DataType> {
    Some(match *t {
        Type::INT2 | Type::INT4 | Type::INT8 => DataType::Int,
        Type::FLOAT4 | Type::FLOAT8 | Type::NUMERIC => DataType::Float,
        Type::BOOL => DataType::Boolean,
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => DataType::Text,
        _ => return None,
    })
}

impl Connection {
    /// Writes each parameter as a SQL literal of the right type (see [`crate::params`]).
    async fn literals(
        &self,
        sql: &str,
        texts: &[Option<String>],
        client_types: &[Option<Type>],
    ) -> Vec<String> {
        let inferred = params::infer(sql, &self.session.lock().await.column_types().await);
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let ty = inferred.get(&(i + 1)).cloned().or_else(|| {
                    client_types
                        .get(i)
                        .cloned()
                        .flatten()
                        .as_ref()
                        .and_then(client_type)
                });
                params::literal(text.as_deref(), ty.as_ref())
            })
            .collect()
    }

    /// The result columns of a statement, found by running it (only for read-only statements).
    async fn describe(
        &self,
        sql: &str,
        params: &[Option<String>],
        types: &[Option<Type>],
        format: &Format,
    ) -> Vec<FieldInfo> {
        if !is_read_only(sql) {
            return Vec::new();
        }
        let literals = self.literals(sql, params, types).await;
        let bound = bind_params(sql, &literals);
        match self.run(&bound).await {
            Ok(outputs) => match outputs.into_iter().last() {
                Some(Output::Rows { labels, rows }) => fields(&labels, &rows, false, format),
                _ => Vec::new(),
            },
            Err(e) => {
                warn!("couldn't describe a statement: {e}");
                Vec::new()
            }
        }
    }
}

#[async_trait]
impl ExtendedQueryHandler for Connection {
    type Statement = String;
    type QueryParser = NoopQueryParser;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        self.parser.clone()
    }

    async fn do_query<C>(
        &self,
        _client: &mut C,
        portal: &Portal<String>,
        _max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let params = (0..portal.parameter_len())
            .map(|i| param_text(portal, i))
            .collect::<PgWireResult<Vec<_>>>()?;
        let literals = self
            .literals(
                &portal.statement.statement,
                &params,
                &portal.statement.parameter_types,
            )
            .await;
        let sql = bind_params(&portal.statement.statement, &literals);
        let outputs = self.run(&sql).await?;
        // The extended protocol allows one result per Execute: take the last rows, or the last tag.
        let output = outputs
            .iter()
            .rev()
            .find(|o| matches!(o, Output::Rows { .. }))
            .or(outputs.last())
            .cloned()
            .unwrap_or(Output::Done {
                tag: "OK".into(),
                rows: None,
            });
        to_response(output, false, &portal.result_column_format)
    }

    async fn do_describe_statement<C>(
        &self,
        _client: &mut C,
        stmt: &StoredStatement<String>,
    ) -> PgWireResult<DescribeStatementResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let n = count_params(&stmt.statement).max(stmt.parameter_types.len());
        let inferred = params::infer(
            &stmt.statement,
            &self.session.lock().await.column_types().await,
        );
        let types: Vec<Type> = (0..n)
            .map(|i| {
                stmt.parameter_types
                    .get(i)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| params::pg_type(inferred.get(&(i + 1))))
            })
            .collect();
        let nulls = vec![None; n];
        let fields = self
            .describe(
                &stmt.statement,
                &nulls,
                &stmt.parameter_types,
                &Format::UnifiedBinary,
            )
            .await;
        Ok(DescribeStatementResponse::new(types, fields))
    }

    async fn do_describe_portal<C>(
        &self,
        _client: &mut C,
        portal: &Portal<String>,
    ) -> PgWireResult<DescribePortalResponse>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let params = (0..portal.parameter_len())
            .map(|i| param_text(portal, i))
            .collect::<PgWireResult<Vec<_>>>()?;
        let fields = self
            .describe(
                &portal.statement.statement,
                &params,
                &portal.statement.parameter_types,
                &portal.result_column_format,
            )
            .await;
        Ok(DescribePortalResponse::new(fields))
    }
}

#[derive(Debug)]
struct PasswordCheck {
    user: String,
    password: String,
}

#[async_trait]
impl AuthSource for PasswordCheck {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        if login.user() != Some(self.user.as_str()) {
            return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                "FATAL".into(),
                "28P01".into(),
                "wrong user name or password".into(),
            ))));
        }
        Ok(Password::new(None, self.password.as_bytes().to_vec()))
    }
}

struct NoAuth;
impl NoopStartupHandler for NoAuth {}

fn server_parameters() -> DefaultServerParameterProvider {
    let mut p = DefaultServerParameterProvider::default();
    p.server_version = "16.0".into();
    p
}

struct Handlers {
    connection: Arc<Connection>,
    user: String,
    password: String,
}

impl PgWireServerHandlers for Handlers {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.connection.clone()
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.connection.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        if self.password.is_empty() {
            Arc::new(Either::A(NoAuth))
        } else {
            Arc::new(Either::B(CleartextPasswordAuthStartupHandler::new(
                PasswordCheck {
                    user: self.user.clone(),
                    password: self.password.clone(),
                },
                server_parameters(),
            )))
        }
    }
}

/// One startup handler type that's either "no password" or "check the password".
enum Either<A, B> {
    A(A),
    B(B),
}

#[async_trait]
impl<A: StartupHandler, B: StartupHandler> StartupHandler for Either<A, B> {
    async fn on_startup<C>(
        &self,
        client: &mut C,
        message: pgwire::messages::PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        C: ClientInfo + futures::Sink<pgwire::messages::PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as futures::Sink<pgwire::messages::PgWireBackendMessage>>::Error>,
    {
        match self {
            Either::A(a) => a.on_startup(client, message).await,
            Either::B(b) => b.on_startup(client, message).await,
        }
    }
}

/// Listens for Postgres clients until the program stops.
pub async fn serve(db: Disql, listen: &str, user: &str, password: &str) -> crate::Result<()> {
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|e| DisqlError::Config(format!("can't listen on {listen}: {e}")))?;
    info!("Postgres server listening on {listen} (user `{user}`)");
    if password.is_empty() {
        warn!("no Postgres password is set: anyone who can reach {listen} can use the database");
    }
    loop {
        let (socket, addr) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                warn!("accepting a connection failed: {e}");
                continue;
            }
        };
        info!("client connected from {addr}");
        let handlers = Arc::new(Handlers {
            connection: Arc::new(Connection::new(&db)),
            user: user.to_owned(),
            password: password.to_owned(),
        });
        tokio::spawn(async move {
            if let Err(e) = process_socket(socket, None, handlers).await {
                warn!("client {addr}: {e}");
            }
            info!("client {addr} disconnected");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_parameters() {
        let p = vec!["'it''s'".to_string(), "NULL".to_string()];
        assert_eq!(
            bind_params("SELECT $1, '$1', $2, $3", &p),
            "SELECT 'it''s', '$1', NULL, $3"
        );
        assert_eq!(count_params("SELECT $1 + $12"), 12);
    }
}
