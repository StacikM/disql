//! A pretend Discord server kept in memory.
//!
//! It's used for tests and for trying DisQL without a bot (`disql repl --offline`).
//! Nothing is saved, so data is gone when the program exits.

use crate::{
    error::{DisqlError, Result},
    remote::*,
};
use async_trait::async_trait;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Debug, Default, Clone)]
pub struct MockThread {
    pub title: String,
    pub full: bool,
    /// message ID → (body, written by DisQL)
    pub messages: BTreeMap<Id, (String, bool)>,
}

#[derive(Debug, Default, Clone)]
pub struct MockChannel {
    pub name: String,
    pub topic: String,
    pub threads: BTreeMap<Id, MockThread>,
}

#[derive(Debug, Default)]
pub struct MockServer {
    pub meta: BTreeMap<Id, MockThread>,
    pub tables: BTreeMap<Id, MockChannel>,
    /// Messages sent by `NOTIFY` triggers: (channel, text).
    pub notifications: Vec<(String, String)>,
    /// Files posted with `send_file`: (name, contents).
    pub files: Vec<(String, Vec<u8>)>,
    /// Every request made, for checking how many Discord calls something takes.
    pub calls: usize,
    /// If set, the request with this number fails, to test what happens when Discord breaks halfway.
    pub fail_at_call: Option<usize>,
}

/// A pretend Discord. Clones share the same server, which lets a test "restart" DisQL
/// on the same data.
#[derive(Clone, Default)]
pub struct MockRemote {
    pub server: Arc<Mutex<MockServer>>,
    next_id: Arc<AtomicU64>,
    bots: usize,
}

impl MockRemote {
    pub fn new() -> Self {
        Self::with_bots(1)
    }

    pub fn with_bots(bots: usize) -> Self {
        Self {
            server: Default::default(),
            // Start IDs high so they look like real Discord snowflakes.
            next_id: Arc::new(AtomicU64::new(1_000_000_000_000_000_000)),
            bots: bots.max(1),
        }
    }

    fn id(&self) -> Id {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Pretends a person posted a message in a thread. Returns the message ID.
    pub fn human_send(&self, thread: Id, body: &str) -> Id {
        let id = self.id();
        let mut s = self.server.lock().unwrap();
        thread_mut(&mut s, thread)
            .expect("no such thread")
            .messages
            .insert(id, (body.to_owned(), false));
        id
    }

    fn call(&self) -> Result<std::sync::MutexGuard<'_, MockServer>> {
        let mut s = self.server.lock().unwrap();
        s.calls += 1;
        if s.fail_at_call == Some(s.calls) {
            return Err(DisqlError::Discord("mock failure".into()));
        }
        Ok(s)
    }
}

fn thread_mut(s: &mut MockServer, thread: Id) -> Option<&mut MockThread> {
    if s.meta.contains_key(&thread) {
        return s.meta.get_mut(&thread);
    }
    s.tables
        .values_mut()
        .find_map(|c| c.threads.get_mut(&thread))
}

fn records(t: &MockThread) -> Vec<Record> {
    t.messages
        .iter()
        .map(|(id, (body, own))| Record {
            id: *id,
            body: body.clone(),
            own: *own,
        })
        .collect()
}

#[async_trait]
impl Remote for MockRemote {
    async fn load(&self) -> Result<Snapshot> {
        let mut s = self.server.lock().unwrap();
        for kind in MetaKind::ALL {
            if !s.meta.values().any(|t| t.title == kind.title()) {
                let id = self.id();
                s.meta.insert(
                    id,
                    MockThread {
                        title: kind.title().into(),
                        ..Default::default()
                    },
                );
            }
        }
        let meta = MetaKind::ALL
            .iter()
            .map(|kind| {
                let (id, t) = s
                    .meta
                    .iter()
                    .find(|(_, t)| t.title == kind.title())
                    .unwrap();
                (*kind, *id, records(t))
            })
            .collect();
        let tables = s
            .tables
            .iter()
            .map(|(id, c)| TableSnapshot {
                channel: *id,
                name: c.name.clone(),
                pages: c
                    .threads
                    .iter()
                    .map(|(tid, t)| PageSnapshot {
                        thread: *tid,
                        full: t.full,
                        rows: records(t),
                    })
                    .collect(),
            })
            .collect();
        Ok(Snapshot { meta, tables })
    }

    async fn create_table(&self, name: &str, topic: &str) -> Result<Id> {
        let id = self.id();
        self.call()?.tables.insert(
            id,
            MockChannel {
                name: name.into(),
                topic: topic.into(),
                threads: Default::default(),
            },
        );
        Ok(id)
    }

    async fn update_table(&self, channel: Id, name: &str, topic: &str) -> Result<()> {
        let mut s = self.call()?;
        let c = s
            .tables
            .get_mut(&channel)
            .ok_or_else(|| DisqlError::Discord("unknown channel".into()))?;
        c.name = name.into();
        c.topic = topic.into();
        Ok(())
    }

    async fn drop_table(&self, channel: Id) -> Result<()> {
        self.call()?.tables.remove(&channel);
        Ok(())
    }

    async fn create_page(&self, table: Id, title: &str) -> Result<Id> {
        let id = self.id();
        let mut s = self.call()?;
        let c = s
            .tables
            .get_mut(&table)
            .ok_or_else(|| DisqlError::Discord("unknown channel".into()))?;
        c.threads.insert(
            id,
            MockThread {
                title: title.into(),
                ..Default::default()
            },
        );
        Ok(id)
    }

    async fn set_page_full(&self, _table: Id, page: Id, full: bool) -> Result<()> {
        let mut s = self.call()?;
        if let Some(t) = thread_mut(&mut s, page) {
            t.full = full;
        }
        Ok(())
    }

    async fn send(&self, bot: usize, thread: Id, body: &str) -> Result<Id> {
        assert!(bot < self.bots, "bot index out of range");
        let id = self.id();
        let mut s = self.call()?;
        thread_mut(&mut s, thread)
            .ok_or_else(|| DisqlError::Discord("unknown thread".into()))?
            .messages
            .insert(id, (body.into(), true));
        Ok(id)
    }

    async fn edit(&self, _bot: usize, thread: Id, message: Id, body: &str) -> Result<()> {
        let mut s = self.call()?;
        let m = thread_mut(&mut s, thread)
            .and_then(|t| t.messages.get_mut(&message))
            .ok_or_else(|| DisqlError::Discord("unknown message".into()))?;
        if !m.1 {
            return Err(DisqlError::Discord(
                "cannot edit a message authored by another user".into(),
            ));
        }
        m.0 = body.into();
        Ok(())
    }

    async fn delete(&self, _bot: usize, thread: Id, message: Id) -> Result<()> {
        let mut s = self.call()?;
        if let Some(t) = thread_mut(&mut s, thread) {
            t.messages.remove(&message);
        }
        Ok(())
    }

    async fn send_file(
        &self,
        thread: Id,
        text: &str,
        file_name: &str,
        data: Vec<u8>,
    ) -> Result<Id> {
        let id = self.id();
        let mut s = self.call()?;
        s.files.push((file_name.to_owned(), data));
        thread_mut(&mut s, thread)
            .ok_or_else(|| DisqlError::Discord("unknown thread".into()))?
            .messages
            .insert(id, (text.to_owned(), true));
        Ok(id)
    }

    async fn notify(&self, channel: &str, text: &str) -> Result<()> {
        self.call()?
            .notifications
            .push((channel.into(), text.into()));
        Ok(())
    }

    fn bot_count(&self) -> usize {
        self.bots
    }
}
