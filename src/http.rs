//! The HTTP API that `disql serve` runs (port 8080 by default).
//!
//! Every request except `GET /health` needs an API key: `Authorization: Bearer dsql_...`
//! (or an `X-API-Key: dsql_...` header). Make keys with `disql settings`.
//!
//! | Request | What it does |
//! |---|---|
//! | `POST /query` `{"sql": "...", "params": [...]}` | Runs SQL. `?` or `$1` in the SQL are filled from `params`. |
//! | `GET /tables` | Lists tables and their columns. |
//! | `GET /tables/{table}?col=value&col.gt=5&order=-col&limit=10&offset=0&columns=a,b` | Lists rows. |
//! | `GET /tables/{table}/{id}` | One row, by primary key. |
//! | `POST /tables/{table}` with an object or a list of objects | Inserts rows. |
//! | `PATCH /tables/{table}/{id}` with an object | Changes some columns of a row. |
//! | `DELETE /tables/{table}/{id}` | Deletes a row. |
//! | `POST /call/{procedure}` with `[args]` or `{"param": value}` | Runs a stored procedure. |
//!
//! Read-only keys can only use `GET` requests and `/query` with `SELECT`/`SHOW`.

use crate::{Disql, DisqlError, Output, codec};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use gluesql_core::{
    ast::{ColumnUniqueOption, DataType},
    data::Schema,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, warn};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Websites that may call the API from a browser. `"*"` allows any.
    #[serde(default)]
    pub cors_origins: Vec<String>,
    #[serde(default)]
    pub keys: Vec<ApiKey>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: default_listen(),
            cors_origins: Vec::new(),
            keys: Vec::new(),
        }
    }
}

fn yes() -> bool {
    true
}
fn default_listen() -> String {
    "127.0.0.1:8080".into()
}

/// An API key. Only its SHA-256 hash is stored, so a leaked `disql.toml` doesn't leak working keys.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApiKey {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    pub read_only: bool,
}

pub fn hash_key(key: &str) -> String {
    Sha256::digest(key.trim().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A new random API key. Returns the key (show it once) and its hash (to store).
pub fn new_key() -> (String, String) {
    const CHARS: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let key: String = std::iter::once("dsql_".to_string())
        .chain((0..32).map(|_| (CHARS[rand::random_range(0..CHARS.len())] as char).to_string()))
        .collect();
    let hash = hash_key(&key);
    (key, hash)
}

// ------------------------------------------------------------------ errors

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<DisqlError> for ApiError {
    fn from(e: DisqlError) -> Self {
        let status = match &e {
            DisqlError::Discord(_) => StatusCode::BAD_GATEWAY,
            _ => StatusCode::BAD_REQUEST,
        };
        ApiError(status, e.to_string())
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn not_found(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, msg.into())
}

type ApiResult<T> = Result<T, ApiError>;

// ------------------------------------------------------------------ state & auth

struct AppState {
    db: Disql,
    keys: Vec<ApiKey>,
}

/// Which key a request used.
#[derive(Clone)]
struct Caller {
    read_only: bool,
}

async fn auth(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));
    let Some(presented) = presented else {
        return ApiError(
            StatusCode::UNAUTHORIZED,
            "missing API key: send `Authorization: Bearer <key>`".into(),
        )
        .into_response();
    };
    let hash = hash_key(presented);
    match state
        .keys
        .iter()
        .find(|k| k.sha256.eq_ignore_ascii_case(&hash))
    {
        Some(key) => {
            let caller = Caller {
                read_only: key.read_only,
            };
            if caller.read_only && req.method() != Method::GET && req.uri().path() != "/query" {
                return ApiError(
                    StatusCode::FORBIDDEN,
                    format!("key `{}` is read-only", key.name),
                )
                .into_response();
            }
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        None => ApiError(StatusCode::UNAUTHORIZED, "unknown API key".into()).into_response(),
    }
}

// ------------------------------------------------------------------ helpers

/// A result as JSON: rows as objects, or what a statement did.
fn output_json(o: &Output) -> JsonValue {
    match o {
        Output::Rows { labels, rows } => {
            let rows: Vec<JsonValue> = rows
                .iter()
                .map(|r| {
                    let mut m = Map::new();
                    for (l, v) in labels.iter().zip(r) {
                        m.insert(clean_label(l), codec::value_to_json(v));
                    }
                    JsonValue::Object(m)
                })
                .collect();
            let labels: Vec<String> = labels.iter().map(|l| clean_label(l)).collect();
            json!({ "columns": labels, "row_count": rows.len(), "rows": rows })
        }
        Output::Done { tag, rows } => json!({ "command": tag, "rows_affected": rows }),
    }
}

/// GlueSQL keeps the quotes of a quoted column name (`SELECT "name"` → `"name"`); drop them.
fn clean_label(label: &str) -> String {
    match label.strip_prefix('"').and_then(|l| l.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => label.to_owned(),
    }
}

/// A JSON value written as a SQL literal (for `/query` parameters).
fn json_literal(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => "NULL".into(),
        JsonValue::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => codec::quote(s),
        other => codec::quote(&other.to_string()),
    }
}

/// Fills `?` and `$1`-style placeholders (outside quotes) with literals.
fn bind(sql: &str, literals: &[String]) -> ApiResult<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut next = 0;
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
        if c == '?' {
            let lit = literals.get(next).ok_or_else(|| {
                bad(format!(
                    "the SQL has more `?` than params ({})",
                    literals.len()
                ))
            })?;
            out.push_str(lit);
            next += 1;
            i += 1;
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
            let lit = n
                .checked_sub(1)
                .and_then(|n| literals.get(n))
                .ok_or_else(|| bad(format!("${n} has no matching value in params")))?;
            out.push_str(lit);
            i = end;
            continue;
        }
        out.push(c);
        i += 1;
    }
    Ok(out)
}

fn is_read_only_sql(sql: &str) -> bool {
    crate::commands::split_statements(sql).iter().all(|s| {
        let first = s
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(first.as_str(), "select" | "show" | "values" | "with")
    })
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A table's schema, found by name (any letter case). Names in URLs are never put in SQL unchecked.
async fn find_table(db: &Disql, name: &str) -> ApiResult<Schema> {
    db.schemas()
        .await
        .into_iter()
        .find(|s| s.table_name.eq_ignore_ascii_case(name))
        .ok_or_else(|| not_found(format!("no table named `{name}`")))
}

fn columns(schema: &Schema) -> ApiResult<&Vec<gluesql_core::ast::ColumnDef>> {
    schema.column_defs.as_ref().ok_or_else(|| {
        bad(format!(
            "`{}` is a schemaless table: use POST /query for it",
            schema.table_name
        ))
    })
}

fn column<'a>(schema: &'a Schema, name: &str) -> ApiResult<&'a gluesql_core::ast::ColumnDef> {
    columns(schema)?
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            bad(format!(
                "table `{}` has no column `{name}`",
                schema.table_name
            ))
        })
}

fn primary_key(schema: &Schema) -> ApiResult<&gluesql_core::ast::ColumnDef> {
    columns(schema)?
        .iter()
        .find(|c| c.unique == Some(ColumnUniqueOption { is_primary: true }))
        .ok_or_else(|| {
            bad(format!(
                "table `{}` has no PRIMARY KEY; use POST /query for it",
                schema.table_name
            ))
        })
}

/// A JSON value as a SQL literal of a column's type (checks that it fits).
fn typed_literal(col: &gluesql_core::ast::ColumnDef, v: &JsonValue) -> ApiResult<String> {
    let value = match (v, &col.data_type) {
        (JsonValue::String(s), DataType::Text) => gluesql_core::data::Value::Str(s.clone()),
        _ => codec::json_to_value(v, &col.data_type)
            .map_err(|e| bad(format!("column `{}`: {e}", col.name)))?,
    };
    Ok(codec::value_to_sql_literal(&value))
}

/// A value from a URL (always text) as a SQL literal of a column's type.
fn url_literal(col: &gluesql_core::ast::ColumnDef, text: &str) -> ApiResult<String> {
    if text.eq_ignore_ascii_case("null") && col.data_type != DataType::Text {
        return Ok("NULL".into());
    }
    typed_literal(col, &JsonValue::String(text.to_owned()))
}

async fn run(db: &Disql, sql: &str) -> ApiResult<Vec<Output>> {
    Ok(db.execute(sql).await?)
}

// ------------------------------------------------------------------ handlers

async fn health() -> Json<JsonValue> {
    Json(json!({ "ok": true, "name": "DisQL", "version": env!("CARGO_PKG_VERSION") }))
}

#[derive(Deserialize)]
struct QueryBody {
    sql: String,
    #[serde(default)]
    params: Vec<JsonValue>,
}

async fn query(
    State(state): State<Arc<AppState>>,
    axum::Extension(caller): axum::Extension<Caller>,
    Json(body): Json<QueryBody>,
) -> ApiResult<Json<JsonValue>> {
    let started = Instant::now();
    let literals: Vec<String> = body.params.iter().map(json_literal).collect();
    let sql = bind(&body.sql, &literals)?;
    if caller.read_only && !is_read_only_sql(&sql) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "this key is read-only: only SELECT and SHOW are allowed".into(),
        ));
    }
    let outputs = run(&state.db, &sql).await?;
    Ok(Json(json!({
        "results": outputs.iter().map(output_json).collect::<Vec<_>>(),
        "time_ms": started.elapsed().as_millis() as u64,
    })))
}

async fn list_tables(State(state): State<Arc<AppState>>) -> Json<JsonValue> {
    let tables: Vec<JsonValue> = state
        .db
        .schemas()
        .await
        .iter()
        .map(|s| {
            let cols: Vec<JsonValue> = s
                .column_defs
                .iter()
                .flatten()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "type": c.data_type.to_string(),
                        "nullable": c.nullable,
                        "primary_key": c.unique == Some(ColumnUniqueOption { is_primary: true }),
                        "unique": c.unique.is_some(),
                    })
                })
                .collect();
            json!({ "name": s.table_name, "schemaless": s.column_defs.is_none(), "columns": cols })
        })
        .collect();
    Json(json!({ "tables": tables }))
}

async fn list_rows(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<Json<JsonValue>> {
    let schema = find_table(&state.db, &table).await?;
    let mut select = "*".to_string();
    let mut wheres = Vec::new();
    let mut order = Vec::new();
    let mut limit: u64 = 100;
    let mut offset: u64 = 0;
    for (key, val) in &params {
        match key.as_str() {
            "limit" => limit = val.parse().map_err(|_| bad("limit must be a number"))?,
            "offset" => offset = val.parse().map_err(|_| bad("offset must be a number"))?,
            "columns" => {
                let cols = val
                    .split(',')
                    .map(|c| column(&schema, c.trim()).map(|c| quote_ident(&c.name)))
                    .collect::<ApiResult<Vec<_>>>()?;
                select = cols.join(", ");
            }
            "order" => {
                for part in val.split(',') {
                    let (name, dir) = match part.trim().strip_prefix('-') {
                        Some(n) => (n, "DESC"),
                        None => (part.trim(), "ASC"),
                    };
                    order.push(format!(
                        "{} {dir}",
                        quote_ident(&column(&schema, name)?.name)
                    ));
                }
            }
            _ => {
                // `col=value` or `col.op=value`
                let (name, op) = key.rsplit_once('.').unwrap_or((key.as_str(), "eq"));
                let col = column(&schema, name)?;
                let lhs = quote_ident(&col.name);
                let cond = match op {
                    "eq" if val.eq_ignore_ascii_case("null") => format!("{lhs} IS NULL"),
                    "ne" if val.eq_ignore_ascii_case("null") => format!("{lhs} IS NOT NULL"),
                    "eq" => format!("{lhs} = {}", url_literal(col, val)?),
                    "ne" => format!("{lhs} <> {}", url_literal(col, val)?),
                    "gt" => format!("{lhs} > {}", url_literal(col, val)?),
                    "gte" => format!("{lhs} >= {}", url_literal(col, val)?),
                    "lt" => format!("{lhs} < {}", url_literal(col, val)?),
                    "lte" => format!("{lhs} <= {}", url_literal(col, val)?),
                    "like" => format!("{lhs} LIKE {}", codec::quote(val)),
                    other => {
                        return Err(bad(format!(
                            "unknown filter `.{other}`: use eq, ne, gt, gte, lt, lte or like"
                        )));
                    }
                };
                wheres.push(cond);
            }
        }
    }
    let mut sql = format!("SELECT {select} FROM {}", quote_ident(&schema.table_name));
    if !wheres.is_empty() {
        sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
    }
    if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }
    sql.push_str(&format!(" LIMIT {} OFFSET {offset}", limit.min(10_000)));
    let out = run(&state.db, &sql).await?;
    Ok(Json(out.last().map(output_json).unwrap_or(JsonValue::Null)))
}

async fn get_row(
    State(state): State<Arc<AppState>>,
    Path((table, id)): Path<(String, String)>,
) -> ApiResult<Json<JsonValue>> {
    let schema = find_table(&state.db, &table).await?;
    let pk = primary_key(&schema)?;
    let sql = format!(
        "SELECT * FROM {} WHERE {} = {}",
        quote_ident(&schema.table_name),
        quote_ident(&pk.name),
        url_literal(pk, &id)?
    );
    let out = run(&state.db, &sql).await?;
    match out.last().map(output_json) {
        Some(v) if v["row_count"] != 0 => Ok(Json(v["rows"][0].clone())),
        _ => Err(not_found(format!(
            "no row in `{}` with {} = {id}",
            schema.table_name, pk.name
        ))),
    }
}

async fn insert_rows(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    Json(body): Json<JsonValue>,
) -> ApiResult<(StatusCode, Json<JsonValue>)> {
    let schema = find_table(&state.db, &table).await?;
    let rows: Vec<Map<String, JsonValue>> = match body {
        JsonValue::Object(m) => vec![m],
        JsonValue::Array(items) => items
            .into_iter()
            .map(|i| match i {
                JsonValue::Object(m) => Ok(m),
                _ => Err(bad("send an object, or a list of objects")),
            })
            .collect::<ApiResult<_>>()?,
        _ => return Err(bad("send an object, or a list of objects")),
    };
    if rows.is_empty() {
        return Err(bad("no rows to insert"));
    }
    // Rows with the same fields go in one INSERT.
    let mut groups: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    for row in &rows {
        let mut cols = Vec::new();
        let mut vals = Vec::new();
        for (k, v) in row {
            let col = column(&schema, k)?;
            cols.push(quote_ident(&col.name));
            vals.push(typed_literal(col, v)?);
        }
        groups
            .entry(cols)
            .or_default()
            .push(format!("({})", vals.join(", ")));
    }
    let sql: Vec<String> = groups
        .into_iter()
        .map(|(cols, values)| {
            format!(
                "INSERT INTO {} ({}) VALUES {}",
                quote_ident(&schema.table_name),
                cols.join(", "),
                values.join(", ")
            )
        })
        .collect();
    let joined = if sql.len() > 1 {
        format!("BEGIN; {}; COMMIT", sql.join("; "))
    } else {
        sql.join("")
    };
    run(&state.db, &joined).await?;
    Ok((StatusCode::CREATED, Json(json!({ "inserted": rows.len() }))))
}

async fn update_row(
    State(state): State<Arc<AppState>>,
    Path((table, id)): Path<(String, String)>,
    Json(body): Json<Map<String, JsonValue>>,
) -> ApiResult<Json<JsonValue>> {
    let schema = find_table(&state.db, &table).await?;
    let pk = primary_key(&schema)?;
    if body.is_empty() {
        return Err(bad("send an object with the columns to change"));
    }
    let sets = body
        .iter()
        .map(|(k, v)| {
            let col = column(&schema, k)?;
            Ok(format!(
                "{} = {}",
                quote_ident(&col.name),
                typed_literal(col, v)?
            ))
        })
        .collect::<ApiResult<Vec<_>>>()?;
    let sql = format!(
        "UPDATE {} SET {} WHERE {} = {}",
        quote_ident(&schema.table_name),
        sets.join(", "),
        quote_ident(&pk.name),
        url_literal(pk, &id)?
    );
    match run(&state.db, &sql).await?.last() {
        Some(Output::Done { rows: Some(0), .. }) => Err(not_found(format!(
            "no row in `{}` with {} = {id}",
            schema.table_name, pk.name
        ))),
        _ => Ok(Json(json!({ "updated": 1 }))),
    }
}

async fn delete_row(
    State(state): State<Arc<AppState>>,
    Path((table, id)): Path<(String, String)>,
) -> ApiResult<Json<JsonValue>> {
    let schema = find_table(&state.db, &table).await?;
    let pk = primary_key(&schema)?;
    let sql = format!(
        "DELETE FROM {} WHERE {} = {}",
        quote_ident(&schema.table_name),
        quote_ident(&pk.name),
        url_literal(pk, &id)?
    );
    match run(&state.db, &sql).await?.last() {
        Some(Output::Done { rows: Some(0), .. }) => Err(not_found(format!(
            "no row in `{}` with {} = {id}",
            schema.table_name, pk.name
        ))),
        _ => Ok(Json(json!({ "deleted": 1 }))),
    }
}

async fn call(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Option<Json<JsonValue>>,
) -> ApiResult<Json<JsonValue>> {
    let started = Instant::now();
    let procedure = state
        .db
        .procedure(&name)
        .await
        .ok_or_else(|| not_found(format!("no procedure named `{name}`")))?;
    let args: Vec<String> = match body.map(|Json(b)| b) {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(JsonValue::Array(items)) => items.iter().map(json_literal).collect(),
        Some(JsonValue::Object(map)) => {
            if let Some(extra) = map
                .keys()
                .find(|k| !procedure.params.iter().any(|p| p.eq_ignore_ascii_case(k)))
            {
                return Err(bad(format!(
                    "procedure `{}` has no parameter `{extra}` (it takes: {})",
                    procedure.name,
                    procedure.params.join(", ")
                )));
            }
            procedure
                .params
                .iter()
                .map(|p| {
                    map.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(p))
                        .map(|(_, v)| json_literal(v))
                        .ok_or_else(|| bad(format!("missing parameter `{p}`")))
                })
                .collect::<ApiResult<_>>()?
        }
        Some(other) => vec![json_literal(&other)],
    };
    let sql = if args.is_empty() {
        format!("CALL {}", quote_ident(&procedure.name))
    } else {
        format!("CALL {}({})", quote_ident(&procedure.name), args.join(", "))
    };
    let outputs = run(&state.db, &sql).await?;
    Ok(Json(json!({
        "results": outputs.iter().map(output_json).collect::<Vec<_>>(),
        "time_ms": started.elapsed().as_millis() as u64,
    })))
}

async fn not_found_fallback() -> ApiError {
    not_found("no such endpoint. See https://github.com/StacikM/disql#http-api")
}

/// The API's routes, for serving or testing.
pub fn router(db: Disql, cfg: &HttpConfig) -> Router {
    let state = Arc::new(AppState {
        db,
        keys: cfg.keys.clone(),
    });
    let protected = Router::new()
        .route("/query", post(query))
        .route("/tables", get(list_tables))
        .route("/tables/{table}", get(list_rows).post(insert_rows))
        .route(
            "/tables/{table}/{id}",
            get(get_row).patch(update_row).delete(delete_row),
        )
        .route("/call/{name}", post(call))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth));
    let mut app = Router::new()
        .route("/health", get(health))
        .merge(protected)
        .fallback(not_found_fallback)
        .with_state(state);
    if !cfg.cors_origins.is_empty() {
        let origin = if cfg.cors_origins.iter().any(|o| o == "*") {
            AllowOrigin::any()
        } else {
            AllowOrigin::list(
                cfg.cors_origins
                    .iter()
                    .filter_map(|o| HeaderValue::from_str(o.trim_end_matches('/')).ok()),
            )
        };
        app = app.layer(
            CorsLayer::new()
                .allow_origin(origin)
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PATCH,
                    Method::DELETE,
                    Method::OPTIONS,
                ])
                .allow_headers([
                    header::AUTHORIZATION,
                    header::CONTENT_TYPE,
                    "x-api-key".parse().unwrap(),
                ]),
        );
    }
    app
}

/// Runs the HTTP API until the program stops.
pub async fn serve(db: Disql, cfg: &HttpConfig) -> crate::Result<()> {
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .map_err(|e| DisqlError::Config(format!("HTTP API can't listen on {}: {e}", cfg.listen)))?;
    if cfg.keys.is_empty() {
        warn!(
            "the HTTP API has no keys yet, so every request will be refused. Add one with `disql settings`"
        );
    }
    info!(
        "HTTP API listening on http://{} ({} key(s))",
        cfg.listen,
        cfg.keys.len()
    );
    axum::serve(listener, router(db, cfg))
        .await
        .map_err(|e| DisqlError::Config(format!("HTTP API stopped: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_both_placeholder_styles() {
        let lits = vec!["1".to_string(), "'a''b'".to_string()];
        assert_eq!(
            bind("SELECT ?, '?', ?", &lits).unwrap(),
            "SELECT 1, '?', 'a''b'"
        );
        assert_eq!(bind("SELECT $2, $1", &lits).unwrap(), "SELECT 'a''b', 1");
        assert!(bind("SELECT ?, ?, ?", &lits).is_err());
    }

    #[test]
    fn keys_are_hashed() {
        let (key, hash) = new_key();
        assert!(key.starts_with("dsql_") && key.len() == 37);
        assert_eq!(hash_key(&key), hash);
        assert_ne!(hash_key("other"), hash);
    }
}
