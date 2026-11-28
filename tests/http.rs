use disql::{
    Disql, Options,
    http::{self, ApiKey, HttpConfig},
    mock::MockRemote,
};
use serde_json::{Value, json};
use std::sync::Arc;

struct Api {
    base: String,
    client: reqwest::Client,
}

impl Api {
    async fn req(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = self
            .client
            .request(method.parse().unwrap(), format!("{}{path}", self.base));
        if let Some(k) = key {
            r = r.header("Authorization", format!("Bearer {k}"));
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

/// Starts DisQL (pretend Discord) with the HTTP API on a free port.
async fn start() -> (Api, String, String) {
    let opts = Options {
        force: true,
        ..Default::default()
    };
    let (db, _) = Disql::open(Arc::new(MockRemote::new()), opts)
        .await
        .unwrap();
    let (rw, rw_hash) = http::new_key();
    let (ro, ro_hash) = http::new_key();
    let cfg = HttpConfig {
        keys: vec![
            ApiKey {
                name: "app".into(),
                sha256: rw_hash,
                read_only: false,
            },
            ApiKey {
                name: "viewer".into(),
                sha256: ro_hash,
                read_only: true,
            },
        ],
        cors_origins: vec!["https://mysite.example".into()],
        ..Default::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = http::router(db, &cfg);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    (
        Api {
            base: format!("http://{addr}"),
            client,
        },
        rw,
        ro,
    )
}

#[tokio::test]
async fn http_api() {
    let (api, key, viewer) = start().await;

    // Health needs no key; everything else does.
    assert_eq!(api.req("GET", "/health", None, None).await.0, 200);
    assert_eq!(api.req("GET", "/tables", None, None).await.0, 401);
    assert_eq!(
        api.req("GET", "/tables", Some("dsql_wrong"), None).await.0,
        401
    );

    // SQL with both placeholder styles.
    let (s, b) = api
        .req("POST", "/query", Some(&key), Some(json!({"sql": "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT NULL, vip BOOLEAN NULL); INSERT INTO users VALUES (?, ?, ?, ?), ($5, $6, NULL, NULL)", "params": [1, "alice", 30, true, 2, "it's bob"]})))
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        b["results"][1],
        json!({"command": "INSERT", "rows_affected": 2})
    );
    let (_, b) = api
        .req(
            "POST",
            "/query",
            Some(&key),
            Some(json!({"sql": "SELECT name FROM users WHERE id = ?", "params": [2]})),
        )
        .await;
    assert_eq!(b["results"][0]["rows"], json!([{"name": "it's bob"}]));

    // Bad SQL is a 400 with a readable message.
    let (s, b) = api
        .req(
            "POST",
            "/query",
            Some(&key),
            Some(json!({"sql": "SELEC nope"})),
        )
        .await;
    assert_eq!(s, 400);
    assert!(b["error"].as_str().unwrap().contains("syntax error"), "{b}");

    // REST: list with filters, order and limit.
    let (s, b) = api
        .req(
            "GET",
            "/tables/users?age.gte=18&order=-id&limit=5",
            Some(&key),
            None,
        )
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        b["rows"],
        json!([{"id": 1, "name": "alice", "age": 30, "vip": true}])
    );
    let (_, b) = api
        .req(
            "GET",
            "/tables/users?age=null&columns=name",
            Some(&key),
            None,
        )
        .await;
    assert_eq!(b["rows"], json!([{"name": "it's bob"}]));

    // REST: insert one or many, get, update, delete.
    let (s, b) = api
        .req(
            "POST",
            "/tables/users",
            Some(&key),
            Some(json!([{"id": 3, "name": "carol"}, {"id": 4, "name": "dave", "age": 9}])),
        )
        .await;
    assert_eq!((s, b), (201, json!({"inserted": 2})));
    let (s, b) = api.req("GET", "/tables/users/3", Some(&key), None).await;
    assert_eq!((s, b["name"].clone()), (200, json!("carol")));
    assert_eq!(
        api.req(
            "PATCH",
            "/tables/users/3",
            Some(&key),
            Some(json!({"age": 41}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api.req("GET", "/tables/users/3", Some(&key), None).await.1["age"],
        41
    );
    assert_eq!(
        api.req("DELETE", "/tables/users/3", Some(&key), None)
            .await
            .0,
        200
    );
    assert_eq!(
        api.req("GET", "/tables/users/3", Some(&key), None).await.0,
        404
    );
    assert_eq!(
        api.req("DELETE", "/tables/users/3", Some(&key), None)
            .await
            .0,
        404
    );
    // Wrong types and unknown columns are refused before anything is written.
    let (s, b) = api
        .req(
            "POST",
            "/tables/users",
            Some(&key),
            Some(json!({"id": "x", "name": "y"})),
        )
        .await;
    assert_eq!(s, 400, "{b}");
    assert_eq!(
        api.req(
            "POST",
            "/tables/users",
            Some(&key),
            Some(json!({"id": 9, "nope": 1}))
        )
        .await
        .0,
        400
    );
    assert_eq!(
        api.req("GET", "/tables/nope", Some(&key), None).await.0,
        404
    );
    // Table and column names from the URL can't inject SQL.
    assert_eq!(
        api.req(
            "GET",
            "/tables/users?name%22%20OR%201=1--=x",
            Some(&key),
            None
        )
        .await
        .0,
        400
    );

    // Tables list.
    let (_, b) = api.req("GET", "/tables", Some(&key), None).await;
    assert_eq!(
        b["tables"][0]["columns"][0],
        json!({"name": "id", "type": "INT", "nullable": false, "primary_key": true, "unique": true})
    );

    // Procedures, by position or by name.
    api.req("POST", "/query", Some(&key), Some(json!({"sql": "CREATE PROCEDURE add_user(id, name) AS $$ INSERT INTO users VALUES (:id, :name, NULL, NULL); SELECT name FROM users WHERE id = :id $$"}))).await;
    let (s, b) = api
        .req(
            "POST",
            "/call/add_user",
            Some(&key),
            Some(json!([10, "eve"])),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["results"][1]["rows"], json!([{"name": "eve"}]));
    let (s, _) = api
        .req(
            "POST",
            "/call/add_user",
            Some(&key),
            Some(json!({"name": "frank", "id": 11})),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        api.req(
            "POST",
            "/call/add_user",
            Some(&key),
            Some(json!({"id": 12}))
        )
        .await
        .0,
        400
    );

    // Read-only keys can read, not write.
    assert_eq!(
        api.req("GET", "/tables/users", Some(&viewer), None).await.0,
        200
    );
    assert_eq!(
        api.req(
            "POST",
            "/query",
            Some(&viewer),
            Some(json!({"sql": "SELECT COUNT(*) FROM users"}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        api.req(
            "POST",
            "/query",
            Some(&viewer),
            Some(json!({"sql": "DELETE FROM users"}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        api.req("DELETE", "/tables/users/1", Some(&viewer), None)
            .await
            .0,
        403
    );
    assert_eq!(
        api.req(
            "POST",
            "/call/add_user",
            Some(&viewer),
            Some(json!([20, "x"]))
        )
        .await
        .0,
        403
    );

    // CORS: the listed site is allowed, others aren't.
    let preflight = |origin: &'static str| {
        api.client
            .request(reqwest::Method::OPTIONS, format!("{}/tables", api.base))
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "GET")
            .send()
    };
    let ok = preflight("https://mysite.example").await.unwrap();
    assert_eq!(
        ok.headers().get("access-control-allow-origin").unwrap(),
        "https://mysite.example"
    );
    let other = preflight("https://evil.example").await.unwrap();
    assert!(other.headers().get("access-control-allow-origin").is_none());
}
