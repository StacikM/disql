use disql::{Disql, External, ExternalOutcome, Options, Output, SyncConfig, mock::MockRemote};
use gluesql_core::data::Value;
use std::sync::Arc;

fn opts() -> Options {
    Options {
        force: true,
        ..Default::default()
    }
}

async fn open(remote: &MockRemote) -> Disql {
    Disql::open(Arc::new(remote.clone()), opts())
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

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

/// All the row messages on the fake server, for a table.
fn messages(remote: &MockRemote, forum: &str) -> Vec<String> {
    let server = remote.server.lock().unwrap();
    server
        .tables
        .values()
        .filter(|c| c.name == forum)
        .flat_map(|c| c.threads.values())
        .flat_map(|t| t.messages.values().map(|(b, _)| b.clone()))
        .collect()
}

#[tokio::test]
async fn data_survives_a_restart() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
         CREATE TABLE posts (id INT PRIMARY KEY, user_id INT, title TEXT);
         INSERT INTO users VALUES (1, 'alice', 30), (2, 'bob', 25), (3, 'carol', 41);
         INSERT INTO posts VALUES (1, 1, 'hi'), (2, 1, 'again'), (3, 2, 'yo');",
    )
    .await
    .unwrap();

    let mut msgs = messages(&remote, "users");
    msgs.sort();
    assert_eq!(msgs[0], r#"{"id":1,"name":"alice","age":30}"#);

    db.close().await.unwrap();
    drop(db);

    let db = open(&remote).await;
    let r = rows(
        &db,
        "SELECT u.name, COUNT(p.id) AS n FROM users u
         LEFT JOIN posts p ON p.user_id = u.id
         GROUP BY u.name ORDER BY u.name",
    )
    .await;
    assert_eq!(
        r,
        vec![
            vec![s("alice"), Value::I64(2)],
            vec![s("bob"), Value::I64(1)],
            vec![s("carol"), Value::I64(0)],
        ]
    );
    let r = rows(
        &db,
        "SELECT name FROM users WHERE age > (SELECT AVG(age) FROM users)",
    )
    .await;
    assert_eq!(r, vec![vec![s("carol")]]);
}

#[tokio::test]
async fn updates_and_deletes_change_messages() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
         INSERT INTO t VALUES (1, 'a'), (2, 'b');
         UPDATE t SET v = 'z' WHERE id = 1;
         DELETE FROM t WHERE id = 2;",
    )
    .await
    .unwrap();
    assert_eq!(messages(&remote, "t"), vec![r#"{"id":1,"v":"z"}"#]);

    // Tables without a primary key work too.
    db.execute(
        "CREATE TABLE log (msg TEXT);
         INSERT INTO log VALUES ('x'), ('y'), ('x');
         DELETE FROM log WHERE msg = 'x';",
    )
    .await
    .unwrap();
    assert_eq!(messages(&remote, "log"), vec![r#"{"msg":"y"}"#]);
    db.close().await.unwrap();
    let db = open(&remote).await;
    assert_eq!(rows(&db, "SELECT * FROM log").await, vec![vec![s("y")]]);
}

#[tokio::test]
async fn transactions_commit_and_roll_back() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .await
        .unwrap();

    let mut session = db.session();
    session
        .execute("BEGIN; INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)")
        .await
        .unwrap();
    assert!(session.in_transaction());
    assert!(
        messages(&remote, "t").is_empty(),
        "nothing is written before COMMIT"
    );
    session.execute("ROLLBACK").await.unwrap();
    assert!(rows(&db, "SELECT * FROM t").await.is_empty());

    session
        .execute("BEGIN; INSERT INTO t VALUES (3); COMMIT")
        .await
        .unwrap();
    assert_eq!(messages(&remote, "t"), vec![r#"{"id":3}"#]);

    // A session dropped mid-transaction rolls back.
    {
        let mut s2 = db.session();
        s2.execute("BEGIN; DELETE FROM t").await.unwrap();
    }
    assert_eq!(
        rows(&db, "SELECT * FROM t").await,
        vec![vec![Value::I64(3)]]
    );
}

#[tokio::test]
async fn other_sessions_wait_for_a_transaction() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .await
        .unwrap();
    let mut a = db.session();
    a.execute("BEGIN; INSERT INTO t VALUES (1)").await.unwrap();

    let db2 = db.clone();
    let reader = tokio::spawn(async move { rows(&db2, "SELECT * FROM t").await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !reader.is_finished(),
        "the reader waits for the transaction"
    );
    a.execute("COMMIT").await.unwrap();
    assert_eq!(reader.await.unwrap(), vec![vec![Value::I64(1)]]);
}

#[tokio::test]
async fn rows_are_spread_over_pages() {
    let remote = MockRemote::with_bots(3);
    let options = Options {
        force: true,
        sync: SyncConfig {
            page_size: 5,
            write_pages: 3,
        },
        ..Default::default()
    };
    let db = Disql::open(Arc::new(remote.clone()), options.clone())
        .await
        .unwrap()
        .0;
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .await
        .unwrap();
    for i in 0..4 {
        let values: Vec<String> = (0..10).map(|j| format!("({})", i * 10 + j)).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(",")))
            .await
            .unwrap();
    }
    {
        let server = remote.server.lock().unwrap();
        let forum = server.tables.values().find(|c| c.name == "t").unwrap();
        let total: usize = forum.threads.values().map(|t| t.messages.len()).sum();
        assert_eq!(total, 40);
        assert!(forum.threads.len() >= 8, "40 rows / 5 per page");
        assert!(forum.threads.values().all(|t| t.messages.len() <= 5));
        assert!(forum.threads.values().any(|t| t.full));
    }
    db.close().await.unwrap();
    let db = Disql::open(Arc::new(remote.clone()), options)
        .await
        .unwrap()
        .0;
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM t").await,
        vec![vec![Value::I64(40)]]
    );
}

#[tokio::test]
async fn people_can_add_edit_and_delete_rows_on_discord() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL); INSERT INTO t VALUES (1, 'bot')",
    )
    .await
    .unwrap();
    let thread = {
        let server = remote.server.lock().unwrap();
        *server
            .tables
            .values()
            .next()
            .unwrap()
            .threads
            .keys()
            .next()
            .unwrap()
    };

    // Someone posts a row.
    let msg = remote.human_send(thread, r#"{"id": 2, "name": "human"}"#);
    let ev = External::MessageCreated {
        thread,
        message: msg,
        body: r#"{"id": 2, "name": "human"}"#.into(),
    };
    assert_eq!(db.external(ev).await.unwrap(), ExternalOutcome::Applied);
    assert_eq!(
        rows(&db, "SELECT name FROM t WHERE id = 2").await,
        vec![vec![s("human")]]
    );

    // A bad row is rejected.
    let bad = remote.human_send(thread, r#"{"id": 3}"#);
    let ev = External::MessageCreated {
        thread,
        message: bad,
        body: r#"{"id": 3}"#.into(),
    };
    assert!(matches!(
        db.external(ev).await.unwrap(),
        ExternalOutcome::Rejected(_)
    ));
    // ... until they fix it by editing.
    let ev = External::MessageEdited {
        thread,
        message: bad,
        body: r#"{"id": 3, "name": "fixed"}"#.into(),
    };
    assert_eq!(db.external(ev).await.unwrap(), ExternalOutcome::Applied);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM t").await,
        vec![vec![Value::I64(3)]]
    );

    // Duplicate primary keys are rejected.
    let dup = remote.human_send(thread, r#"{"id": 1, "name": "dup"}"#);
    let ev = External::MessageCreated {
        thread,
        message: dup,
        body: r#"{"id": 1, "name": "dup"}"#.into(),
    };
    assert!(matches!(
        db.external(ev).await.unwrap(),
        ExternalOutcome::Rejected(_)
    ));

    // SQL can update a row a person wrote (DisQL re-posts it, since it can't edit their message).
    db.execute("UPDATE t SET name = 'updated' WHERE id = 2")
        .await
        .unwrap();
    assert!(messages(&remote, "t").contains(&r#"{"id":2,"name":"updated"}"#.to_string()));
    assert!(!messages(&remote, "t").iter().any(|m| m.contains("human")));

    // Someone deletes the bot's row.
    let bot_msg = {
        let server = remote.server.lock().unwrap();
        let t = server
            .tables
            .values()
            .next()
            .unwrap()
            .threads
            .values()
            .next()
            .unwrap();
        *t.messages
            .iter()
            .find(|(_, (b, _))| b.contains("\"bot\""))
            .unwrap()
            .0
    };
    let ev = External::MessageDeleted {
        thread,
        message: bot_msg,
    };
    assert_eq!(db.external(ev).await.unwrap(), ExternalOutcome::Applied);
    assert!(rows(&db, "SELECT * FROM t WHERE id = 1").await.is_empty());

    // The "Edit row" window.
    let msg = bad;
    let (table, json) = db.row_json(msg).await.unwrap();
    assert_eq!(table, "t");
    assert!(json.contains("fixed"));
    db.edit_row(msg, r#"{"id": 3, "name": "edited in a modal"}"#)
        .await
        .unwrap();
    assert_eq!(
        rows(&db, "SELECT name FROM t WHERE id = 3").await,
        vec![vec![s("edited in a modal")]]
    );
}

#[tokio::test]
async fn triggers_and_procedures() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE audit (what TEXT);
         CREATE TRIGGER hello AFTER INSERT ON users NOTIFY #general 'welcome {new.name} (#{id})';
         CREATE TRIGGER audit_it AFTER INSERT OR DELETE ON users
             DO INSERT INTO audit VALUES (:event || ' ' || :new.name || :old.name);
         CREATE PROCEDURE add_user(id, name) AS $$
             INSERT INTO users VALUES (:id, :name);
             SELECT name FROM users WHERE id = :id;
         $$;",
    )
    .await
    .unwrap();

    let out = db.execute("CALL add_user(7, 'it''s me')").await.unwrap();
    assert_eq!(
        out.last().unwrap(),
        &Output::Rows {
            labels: vec!["name".into()],
            rows: vec![vec![s("it's me")]]
        }
    );
    assert_eq!(
        remote.server.lock().unwrap().notifications,
        vec![("general".to_string(), "welcome it's me (#7)".to_string())]
    );
    // `:old.name` is NULL on insert, so the concatenation is NULL.
    assert_eq!(
        rows(&db, "SELECT * FROM audit").await,
        vec![vec![Value::Null]]
    );

    // Wrong number of arguments.
    assert!(db.execute("CALL add_user(1)").await.is_err());

    // Triggers and procedures are saved on Discord too.
    db.close().await.unwrap();
    let db = open(&remote).await;
    assert_eq!(rows(&db, "SHOW TRIGGERS").await.len(), 2);
    assert_eq!(rows(&db, "SHOW PROCEDURES").await.len(), 1);
    db.execute("DROP TRIGGER hello; DROP PROCEDURE add_user")
        .await
        .unwrap();
    assert_eq!(rows(&db, "SHOW TRIGGERS").await.len(), 1);

    // A trigger that sets itself off stops instead of looping forever.
    db.execute(
        "CREATE TRIGGER loop_it AFTER INSERT ON audit DO INSERT INTO audit VALUES ('again')",
    )
    .await
    .unwrap();
    let out = db
        .execute("INSERT INTO audit VALUES ('start')")
        .await
        .unwrap();
    assert!(format!("{out:?}").contains("more than 8 times"));
}

#[tokio::test]
async fn finishes_transactions_after_a_crash() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
        .await
        .unwrap();

    // Make Discord fail partway through writing 10 rows.
    let calls = remote.server.lock().unwrap().calls;
    remote.server.lock().unwrap().fail_at_call = Some(calls + 4);
    let values: Vec<String> = (0..10).map(|i| format!("({i}, 'v{i}')")).collect();
    let err = db
        .execute(&format!("INSERT INTO t VALUES {}", values.join(",")))
        .await;
    assert!(err.is_err());
    assert!(messages(&remote, "t").len() < 10);
    // "Crash": throw the instance away without closing.
    drop(db);

    remote.server.lock().unwrap().fail_at_call = None;
    let (db, report) = Disql::open(Arc::new(remote.clone()), opts()).await.unwrap();
    assert_eq!(report.recovered_transactions, 1);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM t").await,
        vec![vec![Value::I64(10)]]
    );
    assert_eq!(messages(&remote, "t").len(), 10);
    let journal_empty = remote
        .server
        .lock()
        .unwrap()
        .meta
        .values()
        .find(|t| t.title == "journal")
        .unwrap()
        .messages
        .is_empty();
    assert!(journal_empty);
}

#[tokio::test]
async fn alter_table() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
         INSERT INTO t VALUES (1, 'a');
         ALTER TABLE t RENAME COLUMN v TO value;
         ALTER TABLE t ADD COLUMN n INT DEFAULT 5;
         ALTER TABLE t RENAME TO things;",
    )
    .await
    .unwrap();
    assert_eq!(
        messages(&remote, "things"),
        vec![r#"{"id":1,"value":"a","n":5}"#]
    );
    db.close().await.unwrap();
    let db = open(&remote).await;
    assert_eq!(
        rows(&db, "SELECT * FROM things").await,
        vec![vec![Value::I64(1), s("a"), Value::I64(5)]]
    );
    db.execute("DROP TABLE things").await.unwrap();
    assert!(remote.server.lock().unwrap().tables.is_empty());
}

#[tokio::test]
async fn only_one_instance_at_a_time() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    let no_force = Options::default();
    let second = Disql::open(Arc::new(remote.clone()), no_force.clone()).await;
    assert!(second.is_err());
    db.close().await.unwrap();
    assert!(
        Disql::open(Arc::new(remote.clone()), no_force)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn schemaless_tables_and_functions() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        r#"CREATE TABLE docs;
           INSERT INTO docs VALUES ('{"name": "a", "tags": [1, 2]}');
           CREATE FUNCTION double(x INT) RETURN x * 2;"#,
    )
    .await
    .unwrap();
    db.close().await.unwrap();
    let db = open(&remote).await;
    assert_eq!(rows(&db, "SELECT name FROM docs").await, vec![vec![s("a")]]);
    assert_eq!(
        rows(&db, "SELECT double(21)").await,
        vec![vec![Value::I64(42)]]
    );
}

#[tokio::test]
async fn small_tables_stay_on_one_page() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)")
        .await
        .unwrap();
    db.execute("INSERT INTO t VALUES (1)").await.unwrap();
    db.execute("INSERT INTO t VALUES (2)").await.unwrap();
    db.execute("INSERT INTO t VALUES (3), (4), (5)")
        .await
        .unwrap();
    let pages = |remote: &MockRemote| {
        let server = remote.server.lock().unwrap();
        server.tables.values().next().unwrap().threads.len()
    };
    assert_eq!(
        pages(&remote),
        1,
        "a few rows don't need more than one page"
    );

    // A big insert is spread out (up to write_pages = 4 pages) so it's written in parallel.
    let values: Vec<String> = (100..130).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", values.join(",")))
        .await
        .unwrap();
    assert_eq!(pages(&remote), 4);
}

#[tokio::test]
async fn errors_are_readable() {
    let remote = MockRemote::new();
    let db = open(&remote).await;
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT UNIQUE); INSERT INTO t VALUES (4, 'x')",
    )
    .await
    .unwrap();
    let e = db
        .execute("INSERT INTO t VALUES (4, 'y')")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        e,
        "another row already has 4 in column `id`, which must be unique"
    );
    let e = db
        .execute("INSERT INTO t VALUES (5, 'x')")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        e,
        "another row already has 'x' in column `name`, which must be unique"
    );
    let e = db
        .execute("REPLACE TRIGGER hi AFTER INSERT ON t DO SELECT 1")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.starts_with("syntax error: Unsupported statement REPLACE"),
        "{e}"
    );
}
