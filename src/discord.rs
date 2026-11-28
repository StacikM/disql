//! The real Discord connection, using [serenity](https://github.com/serenity-rs/serenity).
//!
//! - [`DiscordRemote`] makes the REST calls (channels, posts, messages).
//! - [`run_bot`] connects to the gateway, so DisQL sees people's edits and answers slash commands.

use crate::{
    Disql, External, ExternalOutcome,
    config::Config,
    error::{DisqlError, Result},
    output::{Output, render},
    remote::*,
};
use async_trait::async_trait;
use serenity::all::{
    AutoArchiveDuration, ChannelId, ChannelType, Command as AppCommand, CommandInteraction,
    CommandOptionType, CommandType, Context, CreateActionRow, CreateAttachment, CreateChannel,
    CreateCommand, CreateCommandOption, CreateForumPost, CreateForumTag, CreateInputText,
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, CreateModal,
    EditChannel, EditInteractionResponse, EditMessage, EditThread, EventHandler, ForumTagId,
    GatewayIntents, GetMessages, GuildChannel, GuildId, Http, InputTextStyle, Interaction, Message,
    MessageId, MessageUpdateEvent, ModalInteraction, PartialGuildChannel, PermissionOverwrite,
    PermissionOverwriteType, Permissions, ReactionType, Ready, RoleId, ThreadsData, UserId,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use tracing::{error, info, warn};

/// Discord's message length limit. Longer rows go in an attachment.
const MAX_CONTENT: usize = 2000;
/// Discord's limit on channels in a category.
const CATEGORY_LIMIT: usize = 50;
const META_FORUM: &str = "_disql";
const ATTACHMENT_NAME: &str = "row.json";
const PAGE_TAG: &str = "page";
const FULL_TAG: &str = "full";
const PAGE_STARTER: &str = "📄 **DisQL page.** Every message below is one row of this table, written as JSON. \
Post a message to add a row, delete one to delete it, or use *Apps → Edit row* on a message to change it.";

fn err(e: impl std::fmt::Display) -> DisqlError {
    DisqlError::discord(e)
}

/// The Discord error code from a failed request, if there is one.
fn error_code(e: &serenity::Error) -> Option<isize> {
    match e {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(r)) => {
            Some(r.error.code)
        }
        _ => None,
    }
}

/// "Thread is archived": the thread has to be reopened before editing messages in it.
const THREAD_ARCHIVED: isize = 50083;
/// "Unknown message": it's already gone, which is fine when deleting.
const UNKNOWN_MESSAGE: isize = 10008;

#[derive(Default)]
struct Layout {
    /// The database's categories: "DisQL: main", then "DisQL: main 2" and so on when one fills up.
    categories: Vec<(ChannelId, usize)>,
    meta_forum: Option<ChannelId>,
    /// (page tag, full tag) for each table forum.
    tags: HashMap<ChannelId, (ForumTagId, ForumTagId)>,
    /// Channel name → ID, for NOTIFY triggers.
    text_channels: HashMap<String, ChannelId>,
}

/// Talks to Discord's REST API. One [`Http`] client per bot token.
pub struct DiscordRemote {
    http: Arc<Http>,
    token: String,
    bot_id: UserId,
    guild: GuildId,
    category_name: String,
    access: crate::config::AccessConfig,
    layout: Mutex<Layout>,
    web: reqwest::Client,
}

impl DiscordRemote {
    /// Logs in and checks the bot can see the server.
    pub async fn connect(config: &Config) -> Result<Self> {
        config.check_discord()?;
        let guild = GuildId::new(config.guild_id);
        let http = Arc::new(Http::new(&config.token));
        let me = http
            .get_current_user()
            .await
            .map_err(|e| DisqlError::Config(format!("the bot token doesn't work: {e}")))?;
        http.get_guild(guild).await.map_err(|e| {
            DisqlError::Config(format!(
                "bot {} can't see server {guild}: {e}. Invite it to the server first",
                me.name
            ))
        })?;
        info!("logged in as {}", me.name);
        Ok(Self {
            http,
            token: config.token.clone(),
            bot_id: me.id,
            guild,
            category_name: format!("DisQL: {}", config.database),
            access: config.access.clone(),
            layout: Mutex::default(),
            web: reqwest::Client::new(),
        })
    }

    pub fn guild(&self) -> GuildId {
        self.guild
    }

    pub fn is_own(&self, user: UserId) -> bool {
        user == self.bot_id
    }

    /// The HTTP client. (`_bot` is part of the [`Remote`] interface; DisQL uses one bot.)
    fn http(&self, _bot: usize) -> &Http {
        &self.http
    }

    fn main(&self) -> &Http {
        &self.http
    }

    /// Every public archived thread in a forum. Serenity sends `before` as a number, but Discord
    /// wants a timestamp, so this one request is made directly.
    async fn archived_threads(&self, forum: ChannelId) -> Result<Vec<GuildChannel>> {
        let mut out = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let mut url = format!(
                "https://discord.com/api/v10/channels/{forum}/threads/archived/public?limit=100"
            );
            if let Some(b) = &before {
                url.push_str("&before=");
                url.push_str(&b.replace('+', "%2B"));
            }
            let data: ThreadsData = loop {
                let resp = self
                    .web
                    .get(&url)
                    .header("Authorization", format!("Bot {}", self.token))
                    .send()
                    .await
                    .map_err(err)?;
                if resp.status().as_u16() == 429 {
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<f64>().ok())
                        .unwrap_or(1.0);
                    tokio::time::sleep(std::time::Duration::from_secs_f64(wait)).await;
                    continue;
                }
                if !resp.status().is_success() {
                    return Err(err(format!(
                        "listing archived threads: HTTP {}",
                        resp.status()
                    )));
                }
                let bytes = resp.bytes().await.map_err(err)?;
                break serde_json::from_slice(&bytes).map_err(err)?;
            };
            let last = data
                .threads
                .last()
                .and_then(|t| t.thread_metadata.as_ref())
                .and_then(|m| m.archive_timestamp)
                .map(|t| t.to_string());
            out.extend(data.threads);
            match (data.has_more, last) {
                (true, Some(last)) => before = Some(last),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Every message in a thread, oldest first, with attachments read in. Skips the post's
    /// first message (its ID is the thread's ID).
    async fn read_thread(&self, thread: ChannelId) -> Result<Vec<Record>> {
        let mut messages = Vec::new();
        let mut before: Option<MessageId> = None;
        loop {
            let mut req = GetMessages::new().limit(100);
            if let Some(b) = before {
                req = req.before(b);
            }
            let page = thread.messages(self.main(), req).await.map_err(err)?;
            let done = page.len() < 100;
            before = page.last().map(|m| m.id);
            messages.extend(page);
            if done {
                break;
            }
        }
        messages.reverse();
        let mut out = Vec::with_capacity(messages.len());
        for m in messages {
            if m.id.get() == thread.get() || m.kind != serenity::all::MessageType::Regular {
                continue;
            }
            let own = self.is_own(m.author.id);
            if !own && m.author.bot {
                continue; // Other bots' messages aren't rows.
            }
            match message_body(&m).await {
                Ok(body) => out.push(Record {
                    id: m.id.get(),
                    body,
                    own,
                }),
                Err(e) => warn!("couldn't read message {}: {e}", m.id),
            }
        }
        Ok(out)
    }

    /// The forum's page/full tags, creating them if they're missing.
    async fn tags(&self, forum: ChannelId) -> Result<(ForumTagId, ForumTagId)> {
        if let Some(t) = self.layout.lock().unwrap().tags.get(&forum) {
            return Ok(*t);
        }
        let channel = forum
            .to_channel(self.main())
            .await
            .map_err(err)?
            .guild()
            .ok_or_else(|| err("not a server channel"))?;
        let find = |c: &GuildChannel, name: &str| {
            c.available_tags
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.id)
        };
        let tags = match (find(&channel, PAGE_TAG), find(&channel, FULL_TAG)) {
            (Some(p), Some(f)) => (p, f),
            _ => {
                let edited = forum
                    .edit(
                        self.main(),
                        EditChannel::new().available_tags([
                            CreateForumTag::new(PAGE_TAG).emoji(ReactionType::Unicode("📄".into())),
                            CreateForumTag::new(FULL_TAG).emoji(ReactionType::Unicode("🔒".into())),
                        ]),
                    )
                    .await
                    .map_err(err)?;
                (
                    find(&edited, PAGE_TAG).ok_or_else(|| err("tag missing"))?,
                    find(&edited, FULL_TAG).ok_or_else(|| err("tag missing"))?,
                )
            }
        };
        self.layout.lock().unwrap().tags.insert(forum, tags);
        Ok(tags)
    }

    /// A category with room for one more channel, creating "DisQL: name 2" etc. if they're all full.
    async fn category_with_room(&self) -> Result<ChannelId> {
        let found = {
            let layout = self.layout.lock().unwrap();
            layout
                .categories
                .iter()
                .find(|(_, n)| *n < CATEGORY_LIMIT)
                .map(|(id, _)| *id)
        };
        if let Some(id) = found {
            return Ok(id);
        }
        let number = self.layout.lock().unwrap().categories.len() + 1;
        let name = if number == 1 {
            self.category_name.clone()
        } else {
            format!("{} {number}", self.category_name)
        };
        let category = self
            .guild
            .create_channel(
                self.main(),
                CreateChannel::new(name)
                    .kind(ChannelType::Category)
                    .permissions(self.overwrites()),
            )
            .await
            .map_err(err)?;
        self.layout
            .lock()
            .unwrap()
            .categories
            .push((category.id, 0));
        Ok(category.id)
    }

    fn count_channel(&self, category: ChannelId, delta: isize) {
        let mut layout = self.layout.lock().unwrap();
        if let Some(c) = layout.categories.iter_mut().find(|(id, _)| *id == category) {
            c.1 = c.1.saturating_add_signed(delta);
        }
    }

    /// The permissions DisQL puts on its channels: hidden from @everyone, visible to the bots
    /// and to the roles/users in `[access]`. Empty when `private = false` (channels are left alone).
    fn overwrites(&self) -> Vec<PermissionOverwrite> {
        if !self.access.private {
            return Vec::new();
        }
        let bot = Permissions::VIEW_CHANNEL
            | Permissions::SEND_MESSAGES
            | Permissions::SEND_MESSAGES_IN_THREADS
            | Permissions::CREATE_PUBLIC_THREADS
            | Permissions::MANAGE_THREADS
            | Permissions::MANAGE_MESSAGES
            | Permissions::MANAGE_CHANNELS
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::ATTACH_FILES
            | Permissions::ADD_REACTIONS;
        let person = Permissions::VIEW_CHANNEL
            | Permissions::SEND_MESSAGES
            | Permissions::SEND_MESSAGES_IN_THREADS
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::ATTACH_FILES
            | Permissions::ADD_REACTIONS;
        let mut out = vec![PermissionOverwrite {
            allow: Permissions::empty(),
            deny: Permissions::VIEW_CHANNEL,
            // The @everyone role has the same ID as the server.
            kind: PermissionOverwriteType::Role(RoleId::new(self.guild.get())),
        }];
        out.push(PermissionOverwrite {
            allow: bot,
            deny: Permissions::empty(),
            kind: PermissionOverwriteType::Member(self.bot_id),
        });
        for role in &self.access.roles {
            out.push(PermissionOverwrite {
                allow: person,
                deny: Permissions::empty(),
                kind: PermissionOverwriteType::Role(RoleId::new(*role)),
            });
        }
        for user in &self.access.users {
            out.push(PermissionOverwrite {
                allow: person,
                deny: Permissions::empty(),
                kind: PermissionOverwriteType::Member(UserId::new(*user)),
            });
        }
        out
    }

    /// Puts DisQL's permissions on a channel (replacing any others on it).
    async fn lock_channel(&self, channel: ChannelId) -> Result<()> {
        channel
            .edit(
                self.main(),
                EditChannel::new().permissions(self.overwrites()),
            )
            .await
            .map_err(|e| {
                if error_code(&e) == Some(50013) {
                    DisqlError::Config(
                        "the bot isn't allowed to change channel permissions. Give it the \
                         \"Manage Roles\" permission (or re-invite it with the link from \
                         `disql setup`), or set `private = false` under [access]"
                            .into(),
                    )
                } else {
                    err(e)
                }
            })?;
        Ok(())
    }

    async fn create_forum(&self, name: &str, topic: &str) -> Result<GuildChannel> {
        let category = self.category_with_room().await?;
        let forum = self
            .guild
            .create_channel(
                self.main(),
                CreateChannel::new(name)
                    .kind(ChannelType::Forum)
                    .category(category)
                    .topic(topic)
                    .default_auto_archive_duration(AutoArchiveDuration::OneWeek)
                    .permissions(self.overwrites()),
            )
            .await
            .map_err(err)?;
        self.count_channel(category, 1);
        Ok(forum)
    }

    /// Runs a request; if the thread was archived, reopens it and tries again.
    async fn in_thread<T, F, Fut>(&self, bot: usize, thread: ChannelId, f: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = serenity::Result<T>>,
    {
        match f().await {
            Err(e) if error_code(&e) == Some(THREAD_ARCHIVED) => {
                thread
                    .edit_thread(self.http(bot), EditThread::new().archived(false))
                    .await
                    .map_err(err)?;
                f().await.map_err(err)
            }
            other => other.map_err(err),
        }
    }
}

/// A message's text, or its attachment's contents if the row was too long for a message.
async fn message_body(m: &Message) -> Result<String> {
    if m.content.trim().is_empty()
        && let Some(a) = m
            .attachments
            .iter()
            .find(|a| a.filename.ends_with(".json") || a.filename.ends_with(".txt"))
    {
        let bytes = a.download().await.map_err(err)?;
        return String::from_utf8(bytes).map_err(err);
    }
    Ok(m.content.clone())
}

#[async_trait]
impl Remote for DiscordRemote {
    async fn load(&self) -> Result<Snapshot> {
        let channels = self.guild.channels(self.main()).await.map_err(err)?;

        // Find the categories: "DisQL: main", "DisQL: main 2", ...
        let mut categories: Vec<(ChannelId, String)> = channels
            .values()
            .filter(|c| c.kind == ChannelType::Category)
            .filter(|c| {
                c.name == self.category_name
                    || c.name
                        .strip_prefix(&format!("{} ", self.category_name))
                        .is_some_and(|n| n.parse::<u32>().is_ok())
            })
            .map(|c| (c.id, c.name.clone()))
            .collect();
        categories.sort_by_key(|(_, name)| {
            name.rsplit(' ')
                .next()
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(1)
        });
        {
            let mut layout = self.layout.lock().unwrap();
            layout.categories = categories
                .iter()
                .map(|(id, _)| {
                    (
                        *id,
                        channels
                            .values()
                            .filter(|c| c.parent_id == Some(*id))
                            .count(),
                    )
                })
                .collect();
            layout.text_channels = channels
                .values()
                .filter(|c| matches!(c.kind, ChannelType::Text | ChannelType::News))
                .map(|c| (c.name.clone(), c.id))
                .collect();
        }
        if categories.is_empty() {
            info!("creating category \"{}\"", self.category_name);
            self.category_with_room().await?;
        }
        let category_ids: HashSet<ChannelId> = self
            .layout
            .lock()
            .unwrap()
            .categories
            .iter()
            .map(|(id, _)| *id)
            .collect();

        let forums: Vec<&GuildChannel> = channels
            .values()
            .filter(|c| c.kind == ChannelType::Forum)
            .filter(|c| c.parent_id.is_some_and(|p| category_ids.contains(&p)))
            .collect();

        let meta_forum = match forums.iter().find(|c| c.name == META_FORUM) {
            Some(c) => c.id,
            None => {
                info!("creating the {META_FORUM} forum");
                self.create_forum(
                    META_FORUM,
                    "DisQL's own records: table schemas, triggers, procedures. Don't edit these by hand.",
                )
                .await?
                .id
            }
        };
        self.layout.lock().unwrap().meta_forum = Some(meta_forum);

        // Lock the database's channels (also fixes ones made before `private` was turned on).
        if self.access.private {
            let mut ids: Vec<ChannelId> = category_ids.iter().copied().collect();
            ids.extend(forums.iter().map(|c| c.id));
            ids.push(meta_forum);
            ids.sort();
            ids.dedup();
            for id in ids {
                self.lock_channel(id).await?;
            }
            info!(
                "database channels are private: visible to the bots, {} role(s) and {} user(s)",
                self.access.roles.len(),
                self.access.users.len()
            );
        }

        // All the posts in our forums: open ones, plus archived ones per forum.
        let forum_ids: HashSet<ChannelId> =
            forums.iter().map(|c| c.id).chain([meta_forum]).collect();
        let mut threads: Vec<GuildChannel> = self
            .guild
            .get_active_threads(self.main())
            .await
            .map_err(err)?
            .threads
            .into_iter()
            .filter(|t| t.parent_id.is_some_and(|p| forum_ids.contains(&p)))
            .collect();
        for forum in &forum_ids {
            threads.extend(self.archived_threads(*forum).await?);
        }
        let mut seen = HashSet::new();
        threads.retain(|t| seen.insert(t.id));

        // `_disql` posts.
        let mut meta = Vec::new();
        for kind in MetaKind::ALL {
            let existing = threads
                .iter()
                .filter(|t| t.parent_id == Some(meta_forum) && t.name == kind.title())
                .min_by_key(|t| t.id);
            let thread = match existing {
                Some(t) => t.id,
                None => meta_forum
                    .create_forum_post(
                        self.main(),
                        CreateForumPost::new(
                            kind.title(),
                            CreateMessage::new().content(format!(
                                "🗂️ DisQL keeps its **{}** here. Please don't edit or delete these messages.",
                                kind.title()
                            )),
                        )
                        .auto_archive_duration(AutoArchiveDuration::OneWeek),
                    )
                    .await
                    .map_err(err)?
                    .id,
            };
            let records = self.read_thread(thread).await?;
            meta.push((kind, thread.get(), records));
        }

        // Tables. Reading the pages of different tables in parallel.
        let table_forums: Vec<&GuildChannel> = forums
            .iter()
            .copied()
            .filter(|c| c.id != meta_forum)
            .collect();
        let reads = table_forums.iter().map(|forum| {
            let pages: Vec<&GuildChannel> = threads
                .iter()
                .filter(|t| t.parent_id == Some(forum.id))
                .collect();
            async move {
                let full_tag = forum
                    .available_tags
                    .iter()
                    .find(|t| t.name == FULL_TAG)
                    .map(|t| t.id);
                let mut snapshots = Vec::new();
                for page in pages {
                    snapshots.push(PageSnapshot {
                        thread: page.id.get(),
                        full: full_tag.is_some_and(|f| page.applied_tags.contains(&f)),
                        rows: self.read_thread(page.id).await?,
                    });
                }
                snapshots.sort_by_key(|p| p.thread);
                Ok::<_, DisqlError>(TableSnapshot {
                    channel: forum.id.get(),
                    name: forum.name.clone(),
                    pages: snapshots,
                })
            }
        });
        let tables = futures::future::try_join_all(reads).await?;
        Ok(Snapshot { meta, tables })
    }

    async fn create_table(&self, name: &str, topic: &str) -> Result<Id> {
        let forum = self.create_forum(name, topic).await?;
        self.tags(forum.id).await?;
        Ok(forum.id.get())
    }

    async fn update_table(&self, channel: Id, name: &str, topic: &str) -> Result<()> {
        ChannelId::new(channel)
            .edit(self.main(), EditChannel::new().name(name).topic(topic))
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn drop_table(&self, channel: Id) -> Result<()> {
        let id = ChannelId::new(channel);
        match id.delete(self.main()).await {
            Ok(c) => {
                if let Some(parent) = c.guild().and_then(|g| g.parent_id) {
                    self.count_channel(parent, -1);
                }
            }
            Err(e) if error_code(&e) == Some(10003) => {} // already deleted
            Err(e) => return Err(err(e)),
        }
        self.layout.lock().unwrap().tags.remove(&id);
        Ok(())
    }

    async fn create_page(&self, table: Id, title: &str) -> Result<Id> {
        let forum = ChannelId::new(table);
        let (page_tag, _) = self.tags(forum).await?;
        let thread = forum
            .create_forum_post(
                self.main(),
                CreateForumPost::new(title, CreateMessage::new().content(PAGE_STARTER))
                    .auto_archive_duration(AutoArchiveDuration::OneWeek)
                    .set_applied_tags([page_tag]),
            )
            .await
            .map_err(err)?;
        Ok(thread.id.get())
    }

    async fn set_page_full(&self, table: Id, page: Id, full: bool) -> Result<()> {
        let (page_tag, full_tag) = self.tags(ChannelId::new(table)).await?;
        let tags = if full {
            vec![page_tag, full_tag]
        } else {
            vec![page_tag]
        };
        ChannelId::new(page)
            .edit_thread(self.main(), EditThread::new().applied_tags(tags))
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn send(&self, bot: usize, thread: Id, body: &str) -> Result<Id> {
        let thread = ChannelId::new(thread);
        let message = if body.chars().count() <= MAX_CONTENT {
            CreateMessage::new().content(body)
        } else {
            CreateMessage::new().add_file(CreateAttachment::bytes(
                body.as_bytes().to_vec(),
                ATTACHMENT_NAME,
            ))
        };
        // Sending a message reopens an archived thread by itself.
        let m = thread
            .send_message(self.http(bot), message)
            .await
            .map_err(err)?;
        Ok(m.id.get())
    }

    async fn edit(&self, bot: usize, thread: Id, message: Id, body: &str) -> Result<()> {
        let thread_id = ChannelId::new(thread);
        let message = MessageId::new(message);
        let http = self.http(bot);
        self.in_thread(bot, thread_id, || {
            let edit = if body.chars().count() <= MAX_CONTENT {
                EditMessage::new().content(body).remove_all_attachments()
            } else {
                EditMessage::new()
                    .content("")
                    .remove_all_attachments()
                    .new_attachment(CreateAttachment::bytes(
                        body.as_bytes().to_vec(),
                        ATTACHMENT_NAME,
                    ))
            };
            async move {
                thread_id
                    .edit_message(http, message, edit)
                    .await
                    .map(|_| ())
            }
        })
        .await
    }

    async fn delete(&self, bot: usize, thread: Id, message: Id) -> Result<()> {
        let thread_id = ChannelId::new(thread);
        let message = MessageId::new(message);
        let http = self.http(bot);
        let result = self
            .in_thread(bot, thread_id, || async move {
                thread_id.delete_message(http, message).await
            })
            .await;
        match result {
            Err(DisqlError::Discord(e))
                if e.contains("Unknown Message") || e.contains(&UNKNOWN_MESSAGE.to_string()) =>
            {
                Ok(())
            }
            other => other,
        }
    }

    async fn send_file(
        &self,
        thread: Id,
        text: &str,
        file_name: &str,
        data: Vec<u8>,
    ) -> Result<Id> {
        let m = ChannelId::new(thread)
            .send_message(
                self.main(),
                CreateMessage::new()
                    .content(text.chars().take(MAX_CONTENT).collect::<String>())
                    .add_file(CreateAttachment::bytes(data, file_name)),
            )
            .await
            .map_err(err)?;
        Ok(m.id.get())
    }

    async fn notify(&self, channel: &str, text: &str) -> Result<()> {
        let id = match channel.parse::<u64>() {
            Ok(id) => ChannelId::new(id),
            Err(_) => {
                let found = self
                    .layout
                    .lock()
                    .unwrap()
                    .text_channels
                    .get(channel)
                    .copied();
                match found {
                    Some(id) => id,
                    None => {
                        // Maybe it was made after DisQL started: look again.
                        let channels = self.guild.channels(self.main()).await.map_err(err)?;
                        let id = channels
                            .values()
                            .find(|c| c.name == channel)
                            .map(|c| c.id)
                            .ok_or_else(|| err(format!("no channel named #{channel}")))?;
                        self.layout
                            .lock()
                            .unwrap()
                            .text_channels
                            .insert(channel.into(), id);
                        id
                    }
                }
            }
        };
        let text: String = text.chars().take(MAX_CONTENT).collect();
        id.send_message(self.main(), CreateMessage::new().content(text))
            .await
            .map_err(err)?;
        Ok(())
    }
}

// ---------------------------------------------------------------- gateway & commands

struct Handler {
    db: Disql,
    remote: Arc<DiscordRemote>,
    commands: crate::config::CommandsConfig,
}

const REJECTED: char = '❌';

impl Handler {
    async fn handle(&self, ctx: &Context, channel: ChannelId, message: MessageId, event: External) {
        match self.db.external(event).await {
            Ok(ExternalOutcome::Rejected(reason)) => {
                info!("message {message} isn't a valid row: {reason}");
                let _ = ctx
                    .http
                    .create_reaction(
                        channel,
                        message,
                        &ReactionType::Unicode(REJECTED.to_string()),
                    )
                    .await;
            }
            Ok(ExternalOutcome::Applied) => {
                // In case it was rejected before and got fixed.
                let _ = ctx
                    .http
                    .delete_reaction_me(
                        channel,
                        message,
                        &ReactionType::Unicode(REJECTED.to_string()),
                    )
                    .await;
            }
            Ok(ExternalOutcome::Ignored) => {}
            Err(e) => warn!("applying a change from Discord failed: {e}"),
        }
    }

    fn allowed(&self, user: UserId) -> bool {
        self.commands.allowed_users.is_empty() || self.commands.allowed_users.contains(&user.get())
    }

    async fn register_commands(&self, ctx: &Context) -> Result<()> {
        let perms = Permissions::MANAGE_GUILD;
        let public = || {
            CreateCommandOption::new(
                CommandOptionType::Boolean,
                "public",
                "Show the result to everyone (default: only you)",
            )
        };
        let commands = vec![
            CreateCommand::new("sql")
                .description("Run SQL on the DisQL database")
                .default_member_permissions(perms)
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "query",
                        "SQL to run (separate statements with ;)",
                    )
                    .required(true),
                )
                .add_option(public()),
            CreateCommand::new("call")
                .description("Run a stored procedure")
                .default_member_permissions(perms)
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Procedure name")
                        .required(true)
                        .set_autocomplete(true),
                )
                .add_option(CreateCommandOption::new(
                    CommandOptionType::String,
                    "args",
                    "Arguments, like: 'bob', 30",
                ))
                .add_option(public()),
            CreateCommand::new("tables")
                .description("List the tables in the DisQL database")
                .default_member_permissions(perms),
            CreateCommand::new("describe")
                .description("Show a table's columns")
                .default_member_permissions(perms)
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "table", "Table name")
                        .required(true)
                        .set_autocomplete(true),
                ),
            CreateCommand::new("Edit row")
                .kind(CommandType::Message)
                .default_member_permissions(perms),
        ];
        self.remote
            .guild()
            .set_commands(&ctx.http, commands)
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn on_command(&self, ctx: &Context, cmd: &CommandInteraction) {
        if !self.allowed(cmd.user.id) {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("You're not allowed to use DisQL commands.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if cmd.data.name == "Edit row" {
            self.open_edit_modal(ctx, cmd).await;
            return;
        }
        let opt_str = |name: &str| {
            cmd.data
                .options
                .iter()
                .find(|o| o.name == name)
                .and_then(|o| o.value.as_str())
                .map(str::to_owned)
        };
        let public = cmd
            .data
            .options
            .iter()
            .find(|o| o.name == "public")
            .and_then(|o| o.value.as_bool())
            .unwrap_or(false);
        let sql = match cmd.data.name.as_str() {
            "sql" => opt_str("query").unwrap_or_default(),
            "call" => {
                let name = opt_str("name").unwrap_or_default();
                match opt_str("args") {
                    Some(a) if !a.trim().is_empty() => format!("CALL {name}({a})"),
                    _ => format!("CALL {name}"),
                }
            }
            "tables" => "SHOW TABLES".into(),
            "describe" => format!("SHOW COLUMNS FROM {}", opt_str("table").unwrap_or_default()),
            _ => return,
        };
        // Discord wants an answer within 3 seconds; writes can take longer, so answer "thinking..." first.
        let defer = CreateInteractionResponse::Defer(
            CreateInteractionResponseMessage::new().ephemeral(!public),
        );
        if cmd.create_response(&ctx.http, defer).await.is_err() {
            return;
        }
        let reply = match self.db.execute(&sql).await {
            Ok(outputs) => format_outputs(&outputs),
            Err(e) => format!("❌ {e}"),
        };
        let edit = if reply.chars().count() + 8 <= MAX_CONTENT {
            EditInteractionResponse::new().content(format!("```\n{reply}\n```"))
        } else {
            EditInteractionResponse::new()
                .content("The result is long, so it's attached:")
                .new_attachment(CreateAttachment::bytes(reply.into_bytes(), "result.txt"))
        };
        if let Err(e) = cmd.edit_response(&ctx.http, edit).await {
            warn!("couldn't answer /{}: {e}", cmd.data.name);
        }
    }

    async fn open_edit_modal(&self, ctx: &Context, cmd: &CommandInteraction) {
        let Some(message) = cmd.data.target_id.map(|t| t.to_message_id()) else {
            return;
        };
        let response = match self.db.row_json(message.get()).await {
            Some((table, json)) if json.chars().count() <= 4000 => CreateInteractionResponse::Modal(
                CreateModal::new(format!("disql-edit:{message}"), truncate(&format!("Edit row in {table}"), 45))
                    .components(vec![CreateActionRow::InputText(
                        CreateInputText::new(InputTextStyle::Paragraph, "Row (JSON)", "row").value(json),
                    )]),
            ),
            Some(_) => CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("This row is too big for the edit window (over 4000 characters). Use /sql UPDATE instead.")
                    .ephemeral(true),
            ),
            None => CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new().content("That message isn't a DisQL row.").ephemeral(true),
            ),
        };
        let _ = cmd.create_response(&ctx.http, response).await;
    }

    async fn on_modal(&self, ctx: &Context, modal: &ModalInteraction) {
        let Some(message) = modal
            .data
            .custom_id
            .strip_prefix("disql-edit:")
            .and_then(|m| m.parse::<u64>().ok())
        else {
            return;
        };
        if !self.allowed(modal.user.id) {
            return;
        }
        let body = modal
            .data
            .components
            .iter()
            .flat_map(|row| &row.components)
            .find_map(|c| match c {
                serenity::all::ActionRowComponent::InputText(t) if t.custom_id == "row" => {
                    t.value.clone()
                }
                _ => None,
            })
            .unwrap_or_default();
        let text = match self.db.edit_row(message, &body).await {
            Ok(()) => "✅ Row updated.".to_string(),
            Err(e) => format!("❌ {e}"),
        };
        let _ = modal
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(text)
                        .ephemeral(true),
                ),
            )
            .await;
    }

    async fn on_autocomplete(&self, ctx: &Context, cmd: &CommandInteraction) {
        let typed = cmd
            .data
            .autocomplete()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_default();
        let names = match cmd.data.name.as_str() {
            "call" => self.db.procedure_names().await,
            "describe" => self.db.table_names().await,
            _ => return,
        };
        let mut response = serenity::all::CreateAutocompleteResponse::new();
        for name in names
            .into_iter()
            .filter(|n| n.to_lowercase().contains(&typed))
            .take(25)
        {
            response = response.add_string_choice(name.clone(), name);
        }
        let _ = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(response))
            .await;
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Results as text, for Discord replies.
pub fn format_outputs(outputs: &[Output]) -> String {
    if outputs.is_empty() {
        return "OK".into();
    }
    outputs.iter().map(render).collect::<Vec<_>>().join("\n\n")
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!("connected to Discord as {}", ready.user.name);
        if self.commands.enabled {
            match self.register_commands(&ctx).await {
                Ok(()) => info!("slash commands registered"),
                Err(e) => error!("couldn't register slash commands: {e}"),
            }
        } else {
            let _ = self
                .remote
                .guild()
                .set_commands(&ctx.http, Vec::new())
                .await;
        }
        let _ = AppCommand::set_global_commands(&ctx.http, Vec::new()).await;
    }

    async fn message(&self, ctx: Context, m: Message) {
        if m.guild_id != Some(self.remote.guild())
            || self.remote.is_own(m.author.id)
            || m.author.bot
        {
            return;
        }
        if m.kind != serenity::all::MessageType::Regular || m.id.get() == m.channel_id.get() {
            return; // Not a normal message, or a post's first message.
        }
        let body = match message_body(&m).await {
            Ok(b) => b,
            Err(e) => {
                warn!("couldn't read message {}: {e}", m.id);
                return;
            }
        };
        let event = External::MessageCreated {
            thread: m.channel_id.get(),
            message: m.id.get(),
            body,
        };
        self.handle(&ctx, m.channel_id, m.id, event).await;
    }

    async fn message_update(
        &self,
        ctx: Context,
        _old: Option<Message>,
        new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        if event.guild_id != Some(self.remote.guild()) {
            return;
        }
        let Some(author) = event.author.as_ref().or(new.as_ref().map(|m| &m.author)) else {
            return;
        };
        if self.remote.is_own(author.id) || author.bot || event.id.get() == event.channel_id.get() {
            return;
        }
        let body = match &new {
            Some(m) => message_body(m).await.ok(),
            None => event.content.clone(),
        };
        let Some(body) = body else { return };
        let ev = External::MessageEdited {
            thread: event.channel_id.get(),
            message: event.id.get(),
            body,
        };
        self.handle(&ctx, event.channel_id, event.id, ev).await;
    }

    async fn message_delete(
        &self,
        _ctx: Context,
        channel: ChannelId,
        message: MessageId,
        guild: Option<GuildId>,
    ) {
        if guild != Some(self.remote.guild()) {
            return;
        }
        let ev = External::MessageDeleted {
            thread: channel.get(),
            message: message.get(),
        };
        if let Err(e) = self.db.external(ev).await {
            warn!("applying a deleted message failed: {e}");
        }
    }

    async fn message_delete_bulk(
        &self,
        ctx: Context,
        channel: ChannelId,
        messages: Vec<MessageId>,
        guild: Option<GuildId>,
    ) {
        for m in messages {
            self.message_delete(ctx.clone(), channel, m, guild).await;
        }
    }

    async fn thread_delete(
        &self,
        _ctx: Context,
        thread: PartialGuildChannel,
        _full: Option<GuildChannel>,
    ) {
        if let Err(e) = self
            .db
            .external(External::ThreadDeleted {
                thread: thread.id.get(),
            })
            .await
        {
            warn!("applying a deleted post failed: {e}");
        }
    }

    async fn channel_delete(
        &self,
        _ctx: Context,
        channel: GuildChannel,
        _messages: Option<Vec<Message>>,
    ) {
        if channel.guild_id != self.remote.guild() {
            return;
        }
        match self
            .db
            .external(External::ChannelDeleted {
                channel: channel.id.get(),
            })
            .await
        {
            Ok(ExternalOutcome::Applied) => warn!(
                "forum #{} was deleted on Discord, so its table was dropped",
                channel.name
            ),
            Ok(_) => {}
            Err(e) => warn!("applying a deleted forum failed: {e}"),
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match &interaction {
            Interaction::Command(cmd) => self.on_command(&ctx, cmd).await,
            Interaction::Autocomplete(cmd) => self.on_autocomplete(&ctx, cmd).await,
            Interaction::Modal(modal) => self.on_modal(&ctx, modal).await,
            _ => {}
        }
    }
}

/// Connects the first bot to the gateway: watches for edits people make on Discord and
/// answers slash commands. Runs until the connection ends for good.
pub async fn run_bot(db: Disql, remote: Arc<DiscordRemote>, config: &Config) -> Result<()> {
    let intents =
        GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    let handler = Handler {
        db,
        remote: remote.clone(),
        commands: config.discord_commands.clone(),
    };
    let mut client = serenity::Client::builder(&config.token, intents)
        .event_handler(handler)
        .await
        .map_err(err)?;
    client.start().await.map_err(|e| {
        let text = e.to_string();
        if text.contains("Disallowed") || text.contains("4014") {
            DisqlError::Config(
                "Discord refused the connection: turn on MESSAGE CONTENT INTENT for the bot \
                 (Developer Portal → your app → Bot → Privileged Gateway Intents)"
                    .into(),
            )
        } else {
            err(e)
        }
    })
}
