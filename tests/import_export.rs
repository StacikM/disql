use disql::{
    Disql, Options, Output, export,
    import::{self, ImportOptions},
    mock::MockRemote,
};
use gluesql_core::data::Value;
use std::sync::Arc;

async fn fresh() -> Disql {
    let opts = Options {
        force: true,
        ..Default::default()
    };
    Disql::open(Arc::new(MockRemote::new()), opts)
        .await
        .unwrap()
        .0
}

async fn rows(db: &Disql, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).await.unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

async fn sample() -> Disql {
    let db = fresh().await;
    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, age INT NULL);
         CREATE TABLE posts (id INT PRIMARY KEY, user_id INT NULL, title TEXT NULL, FOREIGN KEY (user_id) REFERENCES users (id));
         CREATE TABLE every (
            a BOOLEAN, b INT8, c INT16, d INT32, e INT, f INT128, g UINT8, h UINT16,
            i UINT32, j UINT64, k UINT128, l FLOAT32, m FLOAT, n TEXT, o BYTEA, p INET,
            q DATE, r TIMESTAMP, s TIME, t INTERVAL, u UUID, v MAP, w LIST,
            x DECIMAL, y POINT, z TEXT NULL
         );
         CREATE TABLE docs;
         INSERT INTO users VALUES (1, 'alice', 30), (2, 'o''brien; -- tricky', NULL);
         INSERT INTO posts VALUES (1, 1, 'hello'), (2, 2, 'yo');
         INSERT INTO every VALUES (
            TRUE, 1, 2, 3, 4, 170141183460469231731687303715884105727, 5, 6, 7,
            18446744073709551615, 340282366920938463463374607431768211455, 1.5, 2.25,
            'line1\nline2 ''q''', X'DEADBEEF', '192.168.0.1', '2024-02-29',
            '2024-02-29 13:45:01.123', '13:45:01', INTERVAL '3' DAY,
            '936DA01F9ABD4d9d80C702AF85C822A8', '{\"a\": {\"b\": [1, 2]}}', '[1, \"x\", null]',
            12.3456789012345678901234, POINT(1.5, -2), NULL
         );
         INSERT INTO docs VALUES ('{\"name\": \"a\", \"tags\": [1, 2]}');
         CREATE FUNCTION add_one(x INT) RETURN x + 1;
         CREATE PROCEDURE add_user(id, name) AS $$ INSERT INTO users VALUES (:id, :name, NULL) $$;
         CREATE TRIGGER hello AFTER INSERT ON users NOTIFY general 'hi {new.name}';
         CREATE TRIGGER audit AFTER DELETE ON users DO INSERT INTO posts VALUES (:old.id + 100, NULL, 'gone');",
    )
    .await
    .unwrap();
    db
}

async fn assert_same(a: &Disql, b: &Disql) {
    let (da, db_) = (a.export_data().await, b.export_data().await);
    assert_eq!(da.tables.len(), db_.tables.len());
    for ((sa, ra), (sb, rb)) in da.tables.iter().zip(&db_.tables) {
        assert_eq!(sa.table_name, sb.table_name);
        assert_eq!(
            sa.column_defs, sb.column_defs,
            "columns of {}",
            sa.table_name
        );
        let (mut ra, mut rb) = (ra.clone(), rb.clone());
        let key = |r: &Vec<Value>| format!("{r:?}");
        ra.sort_by_key(key);
        rb.sort_by_key(key);
        assert_eq!(ra, rb, "rows of {}", sa.table_name);
    }
    assert_eq!(da.functions, db_.functions);
    assert_eq!(da.procedures, db_.procedures);
    assert_eq!(da.triggers, db_.triggers);
}

#[tokio::test]
async fn sql_export_round_trip() {
    let a = sample().await;
    let sql = export::to_sql(&a.export_data().await, "main");
    assert!(sql.contains("CREATE TRIGGER"));
    // Tables that are referenced come before the tables referencing them.
    assert!(sql.find("-- Table users").unwrap() < sql.find("-- Table posts").unwrap());

    let b = fresh().await;
    let mut session = b.session();
    import::import_sql(&mut session, &sql).await.unwrap();
    drop(session);
    assert_same(&a, &b).await;
    // The trigger and procedure work after importing.
    b.execute("CALL add_user(3, 'carol')").await.unwrap();
    assert_eq!(
        rows(&b, "SELECT name FROM users WHERE id = 3").await,
        vec![vec![Value::Str("carol".into())]]
    );
    assert_eq!(
        rows(&b, "SELECT add_one(1)").await,
        vec![vec![Value::I64(2)]]
    );
}

#[tokio::test]
async fn json_export_round_trip() {
    let a = sample().await;
    let json = export::to_json(&a.export_data().await, "main");
    let b = fresh().await;
    let mut session = b.session();
    import::import_json(&mut session, json, "x", &ImportOptions::default())
        .await
        .unwrap();
    drop(session);
    assert_same(&a, &b).await;
}

#[tokio::test]
async fn imports_plain_json() {
    let db = fresh().await;
    let mut s = db.session();
    // A list of objects, like a waitlist.
    let json = serde_json::json!([
        {"id": 1, "name": "bob", "joined": "2024-01-01", "vip": true},
        {"id": 2, "name": "alice", "score": 9.5, "vip": false, "tags": ["a"]},
    ]);
    let report = import::import_json(&mut s, json, "waitlist", &ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(report.summary(), "waitlist: 2 rows (new table)");
    let cols = s.column_types().await;
    let waitlist = &cols["waitlist"];
    let ty = |c: &str| waitlist.iter().find(|(n, _)| n == c).unwrap().1.to_string();
    assert_eq!(
        (ty("id"), ty("name"), ty("vip"), ty("score"), ty("tags")),
        (
            "INT".into(),
            "TEXT".into(),
            "BOOLEAN".into(),
            "FLOAT".into(),
            "LIST".into()
        )
    );
    drop(s);
    assert_eq!(
        rows(&db, "SELECT name FROM waitlist WHERE id = 2").await,
        vec![vec![Value::Str("alice".into())]]
    );

    // Importing again without --append is refused, with --append the rows are added.
    let mut s = db.session();
    let again = serde_json::json!([{"id": 3, "name": "carol"}]);
    assert!(
        import::import_json(&mut s, again.clone(), "waitlist", &ImportOptions::default())
            .await
            .is_err()
    );
    let opts = ImportOptions {
        append: true,
        ..Default::default()
    };
    import::import_json(&mut s, again, "waitlist", &opts)
        .await
        .unwrap();
    drop(s);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM waitlist").await,
        vec![vec![Value::I64(3)]]
    );

    // An object of lists → a table per key; keyed objects → a `key` column; plain values → `value`.
    let mut s = db.session();
    let json = serde_json::json!({"cats": [{"n": 1}], "dogs": [{"n": 2}, {"n": 3}]});
    import::import_json(&mut s, json, "pets", &ImportOptions::default())
        .await
        .unwrap();
    let json = serde_json::json!({"u1": {"name": "x", "age": 5}, "u2": {"name": "y"}});
    import::import_json(&mut s, json, "people", &ImportOptions::default())
        .await
        .unwrap();
    let json = serde_json::json!(["bob", "alice", 7]);
    import::import_json(&mut s, json, "names", &ImportOptions::default())
        .await
        .unwrap();
    drop(s);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM dogs").await,
        vec![vec![Value::I64(2)]]
    );
    assert_eq!(
        rows(&db, "SELECT name FROM people WHERE key = 'u2'").await,
        vec![vec![Value::Str("y".into())]]
    );
    assert_eq!(
        rows(&db, "SELECT value FROM names ORDER BY value")
            .await
            .len(),
        3
    );
}

#[tokio::test]
async fn failed_import_changes_nothing() {
    let db = fresh().await;
    let mut s = db.session();
    let bad =
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); INSERT INTO t VALUES (1);";
    assert!(import::import_sql(&mut s, bad).await.is_err());
    assert!(!s.in_transaction());
    drop(s);
    assert!(
        db.table_names().await.is_empty(),
        "the whole import was rolled back"
    );
}

#[tokio::test]
async fn imports_sqlite() {
    let dir = std::env::temp_dir().join(format!("disql-sqlite-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let _ = std::fs::remove_file(&path);
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE players (id INTEGER PRIMARY KEY, name TEXT NOT NULL, coins REAL, banned BOOLEAN, skin BLOB, note);
             INSERT INTO players VALUES (1, 'steve', 10.5, 0, x'0102', 'hi');
             INSERT INTO players VALUES (2, 'alex', 3, 1, NULL, 42);
             CREATE TABLE weird (n INTEGER);
             INSERT INTO weird VALUES (1), ('not a number');",
        )
        .unwrap();
    }
    let db = fresh().await;
    let mut s = db.session();
    let report = import::import_file(&mut s, &path, &ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        report.summary(),
        "players: 2 rows (new table), weird: 2 rows (new table)"
    );
    drop(s);
    assert_eq!(
        rows(
            &db,
            "SELECT name, coins, banned, note FROM players ORDER BY id"
        )
        .await,
        vec![
            vec![
                Value::Str("steve".into()),
                Value::F64(10.5),
                Value::Bool(false),
                Value::Str("hi".into())
            ],
            vec![
                Value::Str("alex".into()),
                Value::F64(3.0),
                Value::Bool(true),
                Value::Str("42".into())
            ],
        ]
    );
    // A column with a value that doesn't fit its type becomes TEXT.
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM weird WHERE n = 'not a number'").await,
        vec![vec![Value::I64(1)]]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn table_option_picks_the_single_list() {
    let db = fresh().await;
    let mut s = db.session();
    let opts = ImportOptions {
        table: Some("people".into()),
        ..Default::default()
    };
    let json = serde_json::json!({"waitlist": [{"id": 1}, {"id": 2}]});
    let r = import::import_json(&mut s, json, "file", &opts)
        .await
        .unwrap();
    assert_eq!(r.summary(), "people: 2 rows (new table)");
    let two = serde_json::json!({"a": [{"x": 1}], "b": [{"x": 2}]});
    assert!(
        import::import_json(&mut s, two, "file", &opts)
            .await
            .is_err()
    );
}
