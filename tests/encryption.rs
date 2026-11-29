use disql::{
    Disql, External, ExternalOutcome, Options, Output,
    backup::{self, BackupConfig},
    crypto::{self, Cipher},
    import::{self, ImportOptions},
    mock::MockRemote,
};
use gluesql_core::data::Value;
use std::sync::Arc;

fn opts(cipher: Cipher) -> Options {
    Options {
        force: true,
        cipher: Some(Arc::new(cipher)),
        ..Default::default()
    }
}

async fn open(remote: &MockRemote, cipher: Cipher) -> (Disql, disql::OpenReport) {
    Disql::open(Arc::new(remote.clone()), opts(cipher))
        .await
        .unwrap()
}

/// Every row message in every table forum.
fn row_messages(remote: &MockRemote) -> Vec<String> {
    let s = remote.server.lock().unwrap();
    s.tables
        .values()
        .flat_map(|c| c.threads.values())
        .flat_map(|t| t.messages.values().map(|(b, _)| b.clone()))
        .collect()
}

async fn names(db: &Disql) -> Vec<Vec<Value>> {
    match db
        .execute("SELECT name FROM users ORDER BY id")
        .await
        .unwrap()
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows,
        o => panic!("{o:?}"),
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

#[tokio::test]
async fn rows_are_encrypted_on_discord() {
    let remote = MockRemote::new();
    let key = crypto::new_key();
    let (db, _) = open(&remote, Cipher::new(true, Some(&key), &[]).unwrap()).await;
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT); INSERT INTO users VALUES (1, 'secret alice'), (2, 'bob')")
        .await
        .unwrap();
    let msgs = row_messages(&remote);
    assert_eq!(msgs.len(), 2);
    assert!(
        msgs.iter()
            .all(|m| crypto::is_encrypted(m) && !m.contains("alice"))
    );
    // The schema stays readable, as chosen.
    db.close().await.unwrap();

    // Reopening with the key reads everything.
    let (db, report) = open(&remote, Cipher::new(true, Some(&key), &[]).unwrap()).await;
    assert_eq!(report.rewritten_rows, 0);
    assert_eq!(
        names(&db).await,
        vec![vec![s("secret alice")], vec![s("bob")]]
    );
    db.close().await.unwrap();

    // Without the key, the rows can't be read (and nothing is changed on Discord).
    let (db, report) = open(&remote, Cipher::plain()).await;
    assert_eq!(report.warnings.len(), 2);
    assert!(
        report.warnings[0].text.contains("isn't in disql.toml"),
        "{}",
        report.warnings[0].text
    );
    assert!(names(&db).await.is_empty());
    db.close().await.unwrap();
    assert_eq!(row_messages(&remote).len(), 2);
}

#[tokio::test]
async fn encrypt_rekey_and_decrypt_an_existing_database() {
    let remote = MockRemote::new();
    let (db, _) = open(&remote, Cipher::plain()).await;
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT); INSERT INTO users VALUES (1, 'a'), (2, 'b'), (3, 'c')")
        .await
        .unwrap();
    db.close().await.unwrap();
    assert!(row_messages(&remote).iter().all(|m| m.starts_with('{')));

    // Turn encryption on: every row is rewritten on open.
    let k1 = crypto::new_key();
    let (db, report) = open(&remote, Cipher::new(true, Some(&k1), &[]).unwrap()).await;
    assert_eq!(report.rewritten_rows, 3);
    db.close().await.unwrap();
    assert!(
        row_messages(&remote)
            .iter()
            .all(|m| crypto::is_encrypted(m))
    );

    // Rekey: the old key reads, every row is rewritten with the new one.
    let k2 = crypto::new_key();
    let (db, report) = open(
        &remote,
        Cipher::new(true, Some(&k2), std::slice::from_ref(&k1)).unwrap(),
    )
    .await;
    assert_eq!(report.rewritten_rows, 3);
    db.close().await.unwrap();
    // ...so the new key alone is enough afterwards.
    let (db, report) = open(&remote, Cipher::new(true, Some(&k2), &[]).unwrap()).await;
    assert!(report.warnings.is_empty());
    assert_eq!(names(&db).await.len(), 3);
    db.close().await.unwrap();

    // Decrypt: back to plain JSON.
    let (db, report) = open(&remote, Cipher::new(false, Some(&k2), &[]).unwrap()).await;
    assert_eq!(report.rewritten_rows, 3);
    db.close().await.unwrap();
    let mut msgs = row_messages(&remote);
    msgs.sort();
    assert_eq!(msgs[0], r#"{"id":1,"name":"a"}"#);
}

#[tokio::test]
async fn hand_posted_rows_get_encrypted() {
    let remote = MockRemote::new();
    let key = crypto::new_key();
    let (db, _) = open(&remote, Cipher::new(true, Some(&key), &[]).unwrap()).await;
    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT); INSERT INTO users VALUES (1, 'a')",
    )
    .await
    .unwrap();
    let thread = {
        let s = remote.server.lock().unwrap();
        *s.tables
            .values()
            .next()
            .unwrap()
            .threads
            .keys()
            .next()
            .unwrap()
    };
    let body = r#"{"id": 2, "name": "typed by hand"}"#;
    let msg = remote.human_send(thread, body);
    let outcome = db
        .external(External::MessageCreated {
            thread,
            message: msg,
            body: body.into(),
        })
        .await
        .unwrap();
    assert_eq!(outcome, ExternalOutcome::Applied);
    assert_eq!(
        names(&db).await,
        vec![vec![s("a")], vec![s("typed by hand")]]
    );
    // The plain message was replaced by an encrypted one.
    let msgs = row_messages(&remote);
    assert_eq!(msgs.len(), 2);
    assert!(msgs.iter().all(|m| crypto::is_encrypted(m)), "{msgs:?}");
}

#[tokio::test]
async fn journal_and_discord_backups_are_encrypted() {
    let remote = MockRemote::new();
    let key = crypto::new_key();
    let cipher = || Cipher::new(true, Some(&key), &[]).unwrap();
    let (db, _) = open(&remote, cipher()).await;
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT)")
        .await
        .unwrap();

    // Crash halfway through writing 6 rows: the journal on Discord must not show the data.
    let calls = remote.server.lock().unwrap().calls;
    remote.server.lock().unwrap().fail_at_call = Some(calls + 3);
    let values: Vec<String> = (0..6).map(|i| format!("({i}, 'private {i}')")).collect();
    assert!(
        db.execute(&format!("INSERT INTO users VALUES {}", values.join(",")))
            .await
            .is_err()
    );
    {
        let s = remote.server.lock().unwrap();
        let journal = s.meta.values().find(|t| t.title == "journal").unwrap();
        let text: String = journal.messages.values().map(|(b, _)| b.clone()).collect();
        assert!(
            !text.is_empty() && !text.contains("private"),
            "journal leaks data: {text}"
        );
    }
    drop(db);
    remote.server.lock().unwrap().fail_at_call = None;
    let (db, report) = open(&remote, cipher()).await;
    assert_eq!(report.recovered_transactions, 1);
    assert_eq!(names(&db).await.len(), 6);

    // The backup posted on Discord is encrypted, and imports back with the key.
    let cfg = BackupConfig {
        folder: String::new(),
        ..Default::default()
    };
    backup::backup_now(&db, &cfg, "main").await.unwrap();
    let (name, data) = remote.server.lock().unwrap().files.last().cloned().unwrap();
    assert!(name.ends_with(".sql.gz.enc"), "{name}");
    assert!(!String::from_utf8_lossy(&data).contains("private"));

    let dir = std::env::temp_dir().join(format!("disql-enc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(&name);
    std::fs::write(&path, &data).unwrap();
    let (fresh, _) = open(&MockRemote::new(), cipher()).await;
    let mut session = fresh.session();
    import::import_file(&mut session, &path, &ImportOptions::default())
        .await
        .unwrap();
    drop(session);
    assert_eq!(names(&fresh).await.len(), 6);
    // Without the key it can't be imported.
    let (no_key, _) = open(&MockRemote::new(), Cipher::plain()).await;
    let mut session = no_key.session();
    assert!(
        import::import_file(&mut session, &path, &ImportOptions::default())
            .await
            .is_err()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
