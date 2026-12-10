//! The SQLite cache: chats, members and messages, with a full-text index.
//!
//! `rusqlite` blocks, so the connection lives on its own thread and async
//! code reaches it through [`Store::call`]. The functions below take a
//! `&Connection` and run on that thread; they are plain functions so tests
//! can call them directly.
//!
//! Rules that keep the search index right:
//! - Messages are written with `INSERT … ON CONFLICT DO UPDATE`, never
//!   `INSERT OR REPLACE`, which gives the row a new `pk` and skips the
//!   delete trigger.
//! - `messages.pk` is an explicit `INTEGER PRIMARY KEY`, so `VACUUM` can't
//!   renumber the rows the index points at.

use std::path::Path;
use std::sync::mpsc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::graph::models::{Chat, ChatMessage, ChatType, ConversationMember, IdentitySet, Sender};
use crate::timestamp::{parse_ms, parse_opt_ms};
use crate::{Error, Result};
use crate::{html, system_event};

/// Marks the start and end of a match in [`SearchHit::snippet`]
/// (Unicode private-use characters, which never occur in messages).
pub const HIGHLIGHT_START: char = '\u{E000}';
pub const HIGHLIGHT_END: char = '\u{E001}';

const SCHEMA_V1: &str = r#"
CREATE TABLE chats (
  id TEXT PRIMARY KEY,
  chat_type TEXT NOT NULL,          -- oneOnOne | group | meeting | unknown
  topic TEXT,
  last_message_at INTEGER,          -- epoch ms, from lastMessagePreview
  last_read_at INTEGER,             -- epoch ms, from viewpoint.lastMessageReadDateTime
  msg_cursor INTEGER                -- epoch ms, highest lastModifiedDateTime stored
);
CREATE TABLE users (id TEXT PRIMARY KEY, display_name TEXT, email TEXT);
CREATE TABLE members (chat_id TEXT, user_id TEXT, PRIMARY KEY (chat_id, user_id));
CREATE TABLE messages (
  pk INTEGER PRIMARY KEY,           -- stable rowid for the FTS index
  chat_id TEXT NOT NULL,
  id TEXT NOT NULL,
  message_type TEXT NOT NULL,       -- message | systemEventMessage | ...
  from_kind TEXT,                   -- user | application | NULL for system events
  from_id TEXT,
  from_name TEXT,
  created_at INTEGER NOT NULL,      -- epoch ms
  modified_at INTEGER NOT NULL,     -- epoch ms
  deleted_at INTEGER,               -- epoch ms
  reply_to_id TEXT,
  body_html TEXT,
  body_text TEXT,
  attachments TEXT,                 -- JSON array of AttachmentRow
  event_detail TEXT,                -- JSON, system events only
  UNIQUE (chat_id, id)
);
CREATE INDEX messages_by_time ON messages (chat_id, created_at);
CREATE VIRTUAL TABLE messages_fts USING fts5(
  body_text, content='messages', content_rowid='pk'
);
CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, body_text) VALUES (new.pk, new.body_text);
END;
CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, body_text)
    VALUES ('delete', old.pk, old.body_text);
END;
CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, body_text)
    VALUES ('delete', old.pk, old.body_text);
  INSERT INTO messages_fts(rowid, body_text) VALUES (new.pk, new.body_text);
END;
CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);  -- my user id, tenant id, ...
"#;

/// When a message's text was last edited (`modified_at` also moves for
/// reactions).
const SCHEMA_V2: &str = "ALTER TABLE messages ADD COLUMN edited_at INTEGER;";

/// Who each `<at>` in a message mentions: a JSON array of [`MentionRow`].
const SCHEMA_V3: &str = "ALTER TABLE messages ADD COLUMN mentions TEXT;";

/// Each message's importance (`high` or `urgent`; NULL when normal) and
/// reactions (a JSON array of [`ReactionRow`]). Chats already cached fetch
/// their newest messages once more to fill these in (and the quotes in
/// replies), as only changes are fetched after the first time.
const SCHEMA_V4: &str = "
ALTER TABLE messages ADD COLUMN importance TEXT;
ALTER TABLE messages ADD COLUMN reactions TEXT;
ALTER TABLE chats ADD COLUMN refetch_newest INTEGER NOT NULL DEFAULT 0;
UPDATE chats SET refetch_newest = 1 WHERE msg_cursor IS NOT NULL;
";

/// Schema migrations; `PRAGMA user_version` is the number applied.
const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4];

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Handle to the cache thread. Cheap to clone; the thread stops when the
/// last handle is dropped.
#[derive(Clone)]
pub struct Store {
    tx: mpsc::Sender<Job>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::start(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::start(Connection::open_in_memory()?)
    }

    fn start(mut conn: Connection) -> Result<Self> {
        prepare(&mut conn)?;
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("comrade-store".into())
            .spawn(move || {
                for job in rx {
                    job(&mut conn);
                }
            })?;
        Ok(Self { tx })
    }

    /// Run `f` on the cache thread.
    pub async fn call<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Box::new(move |conn| {
                let _ = tx.send(f(conn));
            }))
            .map_err(|_| Error::StoreClosed)?;
        rx.await.map_err(|_| Error::StoreClosed)?
    }
}

/// Settings and migrations for a fresh connection.
pub fn prepare(conn: &mut Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // WAL keeps readers and the writer out of each other's way; in-memory
    // databases ignore it.
    let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    migrate(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let applied: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let applied = usize::try_from(applied).unwrap_or(usize::MAX);
    if applied > MIGRATIONS.len() {
        return Err(Error::Config(format!(
            "the cache was written by a newer comrade (schema {applied}); delete it to start over"
        )));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
        tracing::info!(version = i + 1, "applied cache schema migration");
    }
    Ok(())
}

// ---------------------------------------------------------------- rows

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRow {
    pub id: String,
    pub chat_type: ChatType,
    pub topic: Option<String>,
    pub last_message_at: Option<i64>,
    pub last_read_at: Option<i64>,
}

impl ChatRow {
    pub fn from_graph(chat: &Chat) -> Result<Self> {
        Ok(Self {
            id: chat.id.clone(),
            chat_type: chat.chat_type,
            topic: chat.topic.clone().filter(|t| !t.is_empty()),
            last_message_at: parse_opt_ms(
                chat.last_message_preview
                    .as_ref()
                    .and_then(|p| p.created_date_time.as_deref()),
            )?,
            last_read_at: parse_opt_ms(
                chat.viewpoint
                    .as_ref()
                    .and_then(|v| v.last_message_read_date_time.as_deref()),
            )?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRow {
    pub user_id: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
}

impl MemberRow {
    /// `None` for members that aren't Entra users (guests from other
    /// systems, bots).
    pub fn from_graph(member: &ConversationMember) -> Option<Self> {
        Some(Self {
            user_id: member.user_id.clone()?,
            display_name: member.display_name.clone(),
            email: member.email.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRow {
    pub kind: AttachmentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// What a quote quotes. Missing in replies cached before comrade kept
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
}

/// The message a reply quotes, as Teams keeps it with the reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Its text in short, on one line.
    #[serde(default)]
    pub preview: String,
}

impl Quote {
    /// From a `messageReference` attachment's content: JSON in a string.
    fn from_graph(content: &serde_json::Value) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reference {
            message_id: Option<String>,
            message_preview: Option<String>,
            message_sender: Option<IdentitySet>,
        }
        let reference: Reference = match content {
            serde_json::Value::String(json) => serde_json::from_str(json).ok()?,
            other => serde_json::from_value(other.clone()).ok()?,
        };
        let sender = Sender::from_identity_set(reference.message_sender.as_ref());
        Some(Self {
            message_id: reference.message_id,
            sender_id: sender.id().map(str::to_owned),
            sender: sender.name().map(str::to_owned),
            preview: one_line(reference.message_preview.as_deref().unwrap_or_default()),
        })
    }
}

/// Text on one line: each run of spaces and line breaks as one space.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    /// A file shared from OneDrive or SharePoint.
    File,
    /// An Adaptive Card or other card from a bot.
    Card,
    /// The quoted message in a reply.
    Quote,
    Other,
}

impl AttachmentRow {
    fn from_graph(a: &crate::graph::models::Attachment) -> Self {
        let content_type = a.content_type.as_deref().unwrap_or("");
        let kind = if content_type == "reference" {
            AttachmentKind::File
        } else if content_type.starts_with("application/vnd.microsoft.card") {
            AttachmentKind::Card
        } else if content_type == "messageReference" {
            AttachmentKind::Quote
        } else {
            AttachmentKind::Other
        };
        let quote = match (kind, &a.content) {
            (AttachmentKind::Quote, Some(content)) => Quote::from_graph(content),
            _ => None,
        };
        Self {
            kind,
            name: a.name.clone(),
            url: a.content_url.clone(),
            quote,
        }
    }

    /// `[file: report.pdf]`, `[card]`; `None` for quotes, which the body
    /// already shows.
    pub fn placeholder(&self) -> Option<String> {
        match (self.kind, &self.name) {
            (AttachmentKind::File, Some(name)) => Some(format!("[file: {name}]")),
            (AttachmentKind::File, None) => Some("[file]".into()),
            (AttachmentKind::Card, _) => Some("[card]".into()),
            (AttachmentKind::Quote, _) => None,
            (AttachmentKind::Other, _) => Some("[attachment]".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRow {
    pub chat_id: String,
    pub id: String,
    pub message_type: String,
    pub sender: Sender,
    pub created_at: i64,
    pub modified_at: i64,
    /// Epoch ms of the last edit to the text; `None` if never edited.
    pub edited_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub reply_to_id: Option<String>,
    /// Always HTML; plain-text bodies are escaped on the way in.
    pub body_html: String,
    /// Plain text for search, with attachment placeholders.
    pub body_text: String,
    pub attachments: Vec<AttachmentRow>,
    pub event_detail: Option<String>,
    /// Who the body's `<at>` tags mention.
    pub mentions: Vec<MentionRow>,
    pub importance: Importance,
    /// In the order they were made.
    pub reactions: Vec<ReactionRow>,
}

/// How the sender marked a message: Teams shows "IMPORTANT!" or "URGENT!"
/// over it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Importance {
    #[default]
    Normal,
    /// Teams' "Important".
    High,
    Urgent,
}

impl Importance {
    fn from_graph(importance: Option<&str>) -> Self {
        match importance.map(str::to_ascii_lowercase).as_deref() {
            Some("high") => Self::High,
            Some("urgent") => Self::Urgent,
            _ => Self::Normal,
        }
    }

    fn to_sql(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::High => Some("high"),
            Self::Urgent => Some("urgent"),
        }
    }

    fn from_sql(text: Option<&str>) -> Self {
        Self::from_graph(text)
    }
}

/// One person's reaction to a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionRow {
    /// The emoji, or a custom reaction's name.
    pub emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

/// The reactions old clients sent by name, and the emoji they're kept as.
const NAMED_REACTIONS: [(&str, &str); 6] = [
    ("like", "👍"),
    ("heart", "❤️"),
    ("laugh", "😆"),
    ("surprised", "😮"),
    ("sad", "😢"),
    ("angry", "😡"),
];

/// The name an old client gave this reaction, if it had one.
pub fn reaction_name(emoji: &str) -> Option<&'static str> {
    NAMED_REACTIONS
        .iter()
        .find(|(_, e)| *e == emoji)
        .map(|(name, _)| *name)
}

impl ReactionRow {
    fn from_graph(r: &crate::graph::models::Reaction) -> Self {
        let named = NAMED_REACTIONS
            .iter()
            .find(|(name, _)| *name == r.reaction_type);
        let emoji = match (named, r.reaction_type.as_str()) {
            (Some((_, emoji)), _) => (*emoji).to_owned(),
            (None, "custom") => r
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "custom".to_owned()),
            (None, emoji) => emoji.to_owned(),
        };
        Self {
            emoji,
            user_id: Sender::from_identity_set(r.user.as_ref())
                .id()
                .map(str::to_owned),
        }
    }
}

/// One `<at id="…">` in a message body and who it mentions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionRow {
    /// The `id` of the `<at>` tag.
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// The whole chat (`@everyone`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub everyone: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

impl MentionRow {
    /// `None` for mentions of apps, which never mean you.
    fn from_graph(m: &crate::graph::models::Mention) -> Option<Self> {
        let who = m.mentioned.as_ref()?;
        let user_id = who.user.as_ref().and_then(|u| u.id.clone());
        let everyone = who.conversation.is_some();
        (user_id.is_some() || everyone).then_some(Self {
            id: m.id,
            user_id,
            everyone,
        })
    }
}

impl MessageRow {
    /// The `<at>` tags that mention `user_id`, by themselves or as
    /// `@everyone`.
    pub fn mentions_of(&self, user_id: &str) -> Vec<i64> {
        self.mentions
            .iter()
            .filter(|m| m.everyone || m.user_id.as_deref() == Some(user_id))
            .map(|m| m.id)
            .collect()
    }

    pub fn from_graph(chat_id: &str, m: &ChatMessage) -> Result<Self> {
        let created_at = parse_ms(&m.created_date_time)?;
        let modified_at = parse_opt_ms(m.last_modified_date_time.as_deref())?.unwrap_or(created_at);
        let deleted_at = parse_opt_ms(m.deleted_date_time.as_deref())?;
        let edited_at = parse_opt_ms(m.last_edited_date_time.as_deref())?;
        let mentions = if deleted_at.is_some() {
            Vec::new()
        } else {
            m.mentions
                .iter()
                .filter_map(MentionRow::from_graph)
                .collect()
        };
        let reactions = if deleted_at.is_some() {
            Vec::new()
        } else {
            m.reactions.iter().map(ReactionRow::from_graph).collect()
        };
        let (body_html, body_text, attachments) = if deleted_at.is_some() {
            (String::new(), String::new(), Vec::new())
        } else {
            let attachments: Vec<AttachmentRow> = m
                .attachments
                .iter()
                .map(AttachmentRow::from_graph)
                .collect();
            let (html, mut text) = match &m.body {
                Some(body) if body.is_html() => {
                    let html = body.content.clone().unwrap_or_default();
                    let text = html::to_text(&html);
                    (html, text)
                }
                Some(body) => {
                    let text = body.content.clone().unwrap_or_default();
                    (html::text_to_html(&text), text)
                }
                None => (String::new(), String::new()),
            };
            for placeholder in attachments.iter().filter_map(AttachmentRow::placeholder) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&placeholder);
            }
            (html, text, attachments)
        };
        Ok(Self {
            chat_id: chat_id.to_owned(),
            id: m.id.clone(),
            message_type: m.message_type.clone(),
            sender: m.sender(),
            created_at,
            modified_at,
            edited_at,
            deleted_at,
            reply_to_id: m.reply_to_id.clone(),
            body_html,
            body_text,
            attachments,
            event_detail: m
                .event_detail
                .as_ref()
                .filter(|v| !v.is_null())
                .map(|v| v.to_string()),
            mentions,
            importance: Importance::from_graph(m.importance.as_deref()),
            reactions,
        })
    }

    fn from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let kind: Option<String> = r.get("from_kind")?;
        let (id, name) = (r.get("from_id")?, r.get("from_name")?);
        let sender = match kind.as_deref() {
            Some("user") => Sender::User { id, name },
            Some("application") => Sender::Application { id, name },
            _ => Sender::System,
        };
        let attachments: Option<String> = r.get("attachments")?;
        let mentions: Option<String> = r.get("mentions")?;
        let importance: Option<String> = r.get("importance")?;
        let reactions: Option<String> = r.get("reactions")?;
        Ok(Self {
            chat_id: r.get("chat_id")?,
            id: r.get("id")?,
            message_type: r.get("message_type")?,
            sender,
            created_at: r.get("created_at")?,
            modified_at: r.get("modified_at")?,
            edited_at: r.get("edited_at")?,
            deleted_at: r.get("deleted_at")?,
            reply_to_id: r.get("reply_to_id")?,
            body_html: r.get::<_, Option<String>>("body_html")?.unwrap_or_default(),
            body_text: r.get::<_, Option<String>>("body_text")?.unwrap_or_default(),
            attachments: attachments
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            event_detail: r.get("event_detail")?,
            mentions: mentions
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            importance: Importance::from_sql(importance.as_deref()),
            reactions: reactions
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
        })
    }
}

// ---------------------------------------------------------------- queries

pub fn kv_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

pub fn kv_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO kv (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Insert or update a chat. Keeps the stored message cursor, and keeps
/// stored timestamps when the new row has none.
pub fn upsert_chat(conn: &Connection, chat: &ChatRow) -> Result<()> {
    conn.execute(
        "INSERT INTO chats (id, chat_type, topic, last_message_at, last_read_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (id) DO UPDATE SET
           chat_type = excluded.chat_type,
           topic = excluded.topic,
           last_message_at = COALESCE(excluded.last_message_at, chats.last_message_at),
           last_read_at = COALESCE(excluded.last_read_at, chats.last_read_at)",
        params![
            chat.id,
            chat.chat_type.as_str(),
            chat.topic,
            chat.last_message_at,
            chat.last_read_at
        ],
    )?;
    Ok(())
}

/// All chats, most recent message first; chats without messages last.
pub fn chats(conn: &Connection) -> Result<Vec<ChatRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, chat_type, topic, last_message_at, last_read_at FROM chats
         ORDER BY last_message_at IS NULL, last_message_at DESC, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ChatRow {
            id: r.get(0)?,
            chat_type: ChatType::from_db(&r.get::<_, String>(1)?),
            topic: r.get(2)?,
            last_message_at: r.get(3)?,
            last_read_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One cached chat.
pub fn chat(conn: &Connection, chat_id: &str) -> Result<Option<ChatRow>> {
    Ok(conn
        .query_row(
            "SELECT id, chat_type, topic, last_message_at, last_read_at FROM chats WHERE id = ?1",
            [chat_id],
            |r| {
                Ok(ChatRow {
                    id: r.get(0)?,
                    chat_type: ChatType::from_db(&r.get::<_, String>(1)?),
                    topic: r.get(2)?,
                    last_message_at: r.get(3)?,
                    last_read_at: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// What to call a chat: its topic, or the other members' names.
pub fn chat_title(conn: &Connection, chat_id: &str, my_user_id: Option<&str>) -> Result<String> {
    let topic: Option<String> = conn
        .query_row("SELECT topic FROM chats WHERE id = ?1", [chat_id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    if let Some(topic) = topic.filter(|t| !t.trim().is_empty()) {
        return Ok(topic);
    }
    let mut names: Vec<String> = members(conn, chat_id)?
        .into_iter()
        .filter(|m| Some(m.user_id.as_str()) != my_user_id)
        .filter_map(|m| m.display_name)
        .collect();
    if names.is_empty() {
        // Members not fetched (yet): the people who wrote in the chat.
        let mut stmt = conn.prepare_cached(
            "SELECT from_name FROM messages
             WHERE chat_id = ?1 AND from_kind = 'user' AND from_name IS NOT NULL
               AND COALESCE(from_id, '') != ?2
             GROUP BY from_name ORDER BY MAX(created_at) DESC LIMIT 10",
        )?;
        names = stmt
            .query_map(params![chat_id, my_user_id.unwrap_or("")], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(match names.len() {
        0 if chat_id == "48:notes" => "Notes to self".into(),
        0 => "Chat".into(),
        1..=3 => names.join(", "),
        n => format!("{}, {} and {} others", names[0], names[1], n - 2),
    })
}

pub fn chat_exists(conn: &Connection, chat_id: &str) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM chats WHERE id = ?1", [chat_id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// The highest `lastModifiedDateTime` stored for a chat.
/// The chat's newest messages should be fetched again, once: cached before
/// comrade kept all it does now.
pub fn refetch_newest(conn: &Connection, chat_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT refetch_newest FROM chats WHERE id = ?1",
            [chat_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|flag| flag != 0))
}

/// The chat's newest messages were fetched again.
pub fn refetched_newest(conn: &Connection, chat_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE chats SET refetch_newest = 0 WHERE id = ?1",
        [chat_id],
    )?;
    Ok(())
}

pub fn chat_cursor(conn: &Connection, chat_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT msg_cursor FROM chats WHERE id = ?1",
            [chat_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Replace a chat's member list, and update the users' names.
pub fn set_members(conn: &mut Connection, chat_id: &str, members: &[MemberRow]) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM members WHERE chat_id = ?1", [chat_id])?;
    for m in members {
        tx.execute(
            "INSERT INTO users (id, display_name, email) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET
               display_name = COALESCE(excluded.display_name, users.display_name),
               email = COALESCE(excluded.email, users.email)",
            params![m.user_id, m.display_name, m.email],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO members (chat_id, user_id) VALUES (?1, ?2)",
            params![chat_id, m.user_id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn members(conn: &Connection, chat_id: &str) -> Result<Vec<MemberRow>> {
    let mut stmt = conn.prepare(
        "SELECT u.id, u.display_name, u.email FROM members m JOIN users u ON u.id = m.user_id
         WHERE m.chat_id = ?1 ORDER BY u.display_name",
    )?;
    let rows = stmt.query_map([chat_id], |r| {
        Ok(MemberRow {
            user_id: r.get(0)?,
            display_name: r.get(1)?,
            email: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Store messages in one transaction, and move each chat's cursor up to
/// the newest `modified_at` seen. A row never goes back to an older
/// version of the message.
pub fn upsert_messages(conn: &mut Connection, messages: &[MessageRow]) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO messages (chat_id, id, message_type, from_kind, from_id, from_name,
                                   created_at, modified_at, deleted_at, reply_to_id,
                                   body_html, body_text, attachments, event_detail, edited_at,
                                   mentions, importance, reactions)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18)
             ON CONFLICT (chat_id, id) DO UPDATE SET
               message_type = excluded.message_type,
               from_kind = excluded.from_kind,
               from_id = excluded.from_id,
               from_name = excluded.from_name,
               created_at = excluded.created_at,
               modified_at = excluded.modified_at,
               deleted_at = excluded.deleted_at,
               reply_to_id = excluded.reply_to_id,
               body_html = excluded.body_html,
               body_text = excluded.body_text,
               attachments = excluded.attachments,
               event_detail = excluded.event_detail,
               edited_at = excluded.edited_at,
               mentions = excluded.mentions,
               importance = excluded.importance,
               reactions = excluded.reactions
             WHERE excluded.modified_at >= messages.modified_at",
        )?;
        let mut cursor = tx.prepare_cached(
            "UPDATE chats SET
               msg_cursor = MAX(COALESCE(msg_cursor, ?2), ?2),
               last_message_at = MAX(COALESCE(last_message_at, ?3), ?3)
             WHERE id = ?1",
        )?;
        for m in messages {
            let attachments = (!m.attachments.is_empty())
                .then(|| serde_json::to_string(&m.attachments).expect("attachments serialize"));
            let mentions = (!m.mentions.is_empty())
                .then(|| serde_json::to_string(&m.mentions).expect("mentions serialize"));
            let reactions = (!m.reactions.is_empty())
                .then(|| serde_json::to_string(&m.reactions).expect("reactions serialize"));
            upsert.execute(params![
                m.chat_id,
                m.id,
                m.message_type,
                m.sender.kind(),
                m.sender.id(),
                m.sender.name(),
                m.created_at,
                m.modified_at,
                m.deleted_at,
                m.reply_to_id,
                m.body_html,
                m.body_text,
                attachments,
                m.event_detail,
                m.edited_at,
                mentions,
                m.importance.to_sql(),
                reactions,
            ])?;
            cursor.execute(params![m.chat_id, m.modified_at, m.created_at])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Up to `limit` messages created before `before` (or the newest ones),
/// oldest first, ready to draw.
pub fn messages_before(
    conn: &Connection,
    chat_id: &str,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<MessageRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT * FROM (
           SELECT * FROM messages WHERE chat_id = ?1 AND created_at < ?2
           ORDER BY created_at DESC, id DESC LIMIT ?3
         ) ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map(
        params![chat_id, before.unwrap_or(i64::MAX), limit],
        MessageRow::from_sql,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One message, if it's cached.
/// Add your reaction to a cached message, or take it away. Whether that
/// changed anything (it may be there already, or gone).
pub fn set_my_reaction(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
    user_id: &str,
    emoji: &str,
    on: bool,
) -> Result<bool> {
    let Some(row) = message(conn, chat_id, message_id)? else {
        return Ok(false);
    };
    let mut reactions = row.reactions;
    let mine = |r: &ReactionRow| r.emoji == emoji && r.user_id.as_deref() == Some(user_id);
    if reactions.iter().any(mine) == on {
        return Ok(false);
    }
    if on {
        reactions.push(ReactionRow {
            emoji: emoji.to_owned(),
            user_id: Some(user_id.to_owned()),
        });
    } else {
        reactions.retain(|r| !mine(r));
    }
    let json = (!reactions.is_empty())
        .then(|| serde_json::to_string(&reactions).expect("reactions serialize"));
    conn.execute(
        "UPDATE messages SET reactions = ?3 WHERE chat_id = ?1 AND id = ?2",
        params![chat_id, message_id, json],
    )?;
    Ok(true)
}

pub fn message(conn: &Connection, chat_id: &str, id: &str) -> Result<Option<MessageRow>> {
    let mut stmt = conn.prepare_cached("SELECT * FROM messages WHERE chat_id = ?1 AND id = ?2")?;
    Ok(stmt
        .query_row(params![chat_id, id], MessageRow::from_sql)
        .optional()?)
}

/// Every message created at or after `from`, oldest first.
pub fn messages_from(conn: &Connection, chat_id: &str, from: i64) -> Result<Vec<MessageRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT * FROM messages WHERE chat_id = ?1 AND created_at >= ?2 ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map(params![chat_id, from], MessageRow::from_sql)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// When a cached message was created.
pub fn message_created_at(
    conn: &Connection,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT created_at FROM messages WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, message_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// When the oldest cached message in a chat was created.
pub fn oldest_message_at(conn: &Connection, chat_id: &str) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT MIN(created_at) FROM messages WHERE chat_id = ?1",
        [chat_id],
        |r| r.get(0),
    )?)
}

/// When the newest cached message in a chat was created.
pub fn newest_message_at(conn: &Connection, chat_id: &str) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT MAX(created_at) FROM messages WHERE chat_id = ?1",
        [chat_id],
        |r| r.get(0),
    )?)
}

/// Move your read marker forward (never back).
pub fn set_last_read(conn: &Connection, chat_id: &str, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE chats SET last_read_at = MAX(COALESCE(last_read_at, ?2), ?2) WHERE id = ?1",
        params![chat_id, at],
    )?;
    Ok(())
}

/// Move the read marker back to `at`, to mark a chat unread.
pub fn set_last_read_back(conn: &Connection, chat_id: &str, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE chats SET last_read_at = MIN(COALESCE(last_read_at, ?2), ?2) WHERE id = ?1",
        params![chat_id, at],
    )?;
    Ok(())
}

/// Where the read marker goes to mark a chat unread: just before its
/// newest message from someone else, which then counts as unread (or
/// before its newest message, if nobody else has written).
pub fn unread_marker(conn: &Connection, chat_id: &str, my_user_id: &str) -> Result<Option<i64>> {
    let from_others: Option<i64> = conn.query_row(
        "SELECT MAX(created_at) FROM messages
         WHERE chat_id = ?1 AND message_type = 'message' AND deleted_at IS NULL
           AND from_kind IS NOT NULL AND COALESCE(from_id, '') != ?2",
        params![chat_id, my_user_id],
        |r| r.get(0),
    )?;
    let newest = match from_others {
        Some(at) => Some(at),
        None => conn
            .query_row(
                "SELECT last_message_at FROM chats WHERE id = ?1",
                [chat_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten(),
    };
    Ok(newest.map(|at: i64| at - 1))
}

/// Show a message as deleted at once, as Teams' own version of it will be:
/// no text, attachments, mentions or reactions. `modified_at` stays, so
/// that version replaces this one when it comes.
pub fn mark_deleted(conn: &Connection, chat_id: &str, message_id: &str, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET deleted_at = ?3, body_html = '', body_text = '',
           attachments = NULL, mentions = NULL, reactions = NULL
         WHERE chat_id = ?1 AND id = ?2 AND deleted_at IS NULL",
        params![chat_id, message_id, at],
    )?;
    Ok(())
}

/// People the cache knows from chats' members, except `my_user_id`, by
/// name: each word of `query` starts a word of their name, or the one word
/// starts their address. At most `limit`, by name.
pub fn find_users(
    conn: &Connection,
    query: &str,
    my_user_id: &str,
    limit: usize,
) -> Result<Vec<MemberRow>> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id, display_name, email FROM users
         WHERE id != ?1 AND display_name IS NOT NULL AND TRIM(display_name) != ''
         ORDER BY display_name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([my_user_id], |r| {
        Ok(MemberRow {
            user_id: r.get(0)?,
            display_name: r.get(1)?,
            email: r.get(2)?,
        })
    })?;
    let mut found = Vec::new();
    for row in rows {
        let row = row?;
        let name = row.display_name.as_deref().unwrap_or("").to_lowercase();
        let name_words: Vec<&str> = name
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | '-' | '.'))
            .collect();
        let by_name = words
            .iter()
            .all(|w| name_words.iter().any(|n| n.starts_with(w.as_str())));
        let by_address = words.len() == 1
            && row
                .email
                .as_deref()
                .is_some_and(|e| e.to_lowercase().starts_with(&words[0]));
        if by_name || by_address {
            found.push(row);
            if found.len() == limit {
                break;
            }
        }
    }
    Ok(found)
}

/// A cached user's display name.
pub fn user_name(conn: &Connection, user_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT display_name FROM users WHERE id = ?1",
            [user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// A system event in words, with names from the cache.
pub fn describe_event(conn: &Connection, row: &MessageRow, my_user_id: Option<&str>) -> String {
    row.event_detail
        .as_deref()
        .and_then(|detail| {
            system_event::describe(detail, my_user_id, |id| user_name(conn, id).ok().flatten())
        })
        .unwrap_or_else(|| {
            if row.body_text.is_empty() {
                "System event".to_owned()
            } else {
                row.body_text.clone()
            }
        })
}

/// A chat as the chat list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSummary {
    pub id: String,
    pub chat_type: ChatType,
    pub title: String,
    pub last_message_at: Option<i64>,
    /// Messages from others since you last read the chat.
    pub unread: u32,
    /// There may be more unread messages than `unread`: the cache doesn't
    /// reach back to your read marker, or the newest message isn't
    /// fetched yet.
    pub unread_more: bool,
    /// An unread message mentions you (or everyone).
    pub mentioned: bool,
    /// "Robin: see you then", from the newest cached message.
    pub preview: Option<String>,
}

impl ChatSummary {
    pub fn is_unread(&self) -> bool {
        self.unread > 0 || self.unread_more
    }
}

/// Every chat for the chat list, most recent first.
pub fn chat_summaries(conn: &Connection, my_user_id: Option<&str>) -> Result<Vec<ChatSummary>> {
    let me = my_user_id.unwrap_or("");
    let mut unread_stmt = conn.prepare_cached(
        "SELECT COUNT(*) FROM messages
         WHERE chat_id = ?1 AND created_at > ?2 AND deleted_at IS NULL
           AND message_type = 'message' AND from_kind IS NOT NULL
           AND COALESCE(from_id, '') != ?3",
    )?;
    let mut mentioned_stmt = conn.prepare_cached(
        "SELECT EXISTS (
           SELECT 1 FROM messages m, json_each(m.mentions) j
           WHERE m.chat_id = ?1 AND m.created_at > ?2 AND m.deleted_at IS NULL
             AND COALESCE(m.from_id, '') != ?3
             AND (j.value ->> 'user_id' = ?3 OR j.value ->> 'everyone'))",
    )?;
    let mut range_stmt = conn.prepare_cached(
        "SELECT MIN(created_at), MAX(created_at) FROM messages WHERE chat_id = ?1",
    )?;
    let mut newest_stmt = conn.prepare_cached(
        "SELECT * FROM messages WHERE chat_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
    )?;
    let mut out = Vec::new();
    for chat in chats(conn)? {
        let (oldest, newest): (Option<i64>, Option<i64>) =
            range_stmt.query_row([&chat.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // The chat list can lag behind the messages cached since.
        let last = chat.last_message_at.max(newest);
        let (unread, unread_more, mentioned) = match (chat.last_read_at, last) {
            (Some(read), Some(last)) if last > read => {
                let count: u32 = unread_stmt.query_row(params![chat.id, read, me], |r| r.get(0))?;
                let not_fetched = newest.is_none_or(|n| n < last);
                let beyond_cache = oldest.is_some_and(|o| o > read) && count >= 50;
                let mentioned: bool =
                    mentioned_stmt.query_row(params![chat.id, read, me], |r| r.get(0))?;
                (count, not_fetched || beyond_cache, mentioned)
            }
            _ => (0, false, false),
        };
        let preview = newest_stmt
            .query_row([&chat.id], MessageRow::from_sql)
            .optional()?
            .map(|m| preview(conn, &chat, &m, my_user_id));
        out.push(ChatSummary {
            title: chat_title(conn, &chat.id, my_user_id)?,
            id: chat.id,
            chat_type: chat.chat_type,
            last_message_at: chat.last_message_at,
            unread,
            unread_more,
            mentioned,
            preview,
        });
    }
    Ok(out)
}

fn preview(conn: &Connection, chat: &ChatRow, m: &MessageRow, my_user_id: Option<&str>) -> String {
    if m.deleted_at.is_some() {
        return "Message deleted".to_owned();
    }
    if m.sender == Sender::System {
        return describe_event(conn, m, my_user_id);
    }
    let first_line = m
        .body_text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mine = my_user_id.is_some() && m.sender.id() == my_user_id;
    let who = if mine {
        Some("You")
    } else if chat.chat_type == ChatType::OneOnOne {
        None
    } else {
        m.sender.name().and_then(|n| n.split_whitespace().next())
    };
    match who {
        Some(who) => format!("{who}: {first_line}"),
        None => first_line.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub chat_id: String,
    pub message_id: String,
    pub created_at: i64,
    pub from_id: Option<String>,
    pub from_name: Option<String>,
    /// Text around the match, with matches between [`HIGHLIGHT_START`] and
    /// [`HIGHLIGHT_END`].
    pub snippet: String,
}

/// Full-text search over cached messages, newest first. Every word must
/// match, each as a prefix.
pub fn search(conn: &Connection, query: &str, limit: u32) -> Result<Vec<SearchHit>> {
    let Some(fts) = fts_query(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare_cached(
        "SELECT m.chat_id, m.id, m.created_at, m.from_id, m.from_name,
                snippet(messages_fts, 0, ?3, ?4, '…', 12)
         FROM messages_fts JOIN messages m ON m.pk = messages_fts.rowid
         WHERE messages_fts MATCH ?1 AND m.deleted_at IS NULL
         ORDER BY m.created_at DESC, m.id DESC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        params![
            fts,
            limit,
            HIGHLIGHT_START.to_string(),
            HIGHLIGHT_END.to_string()
        ],
        |r| {
            Ok(SearchHit {
                chat_id: r.get(0)?,
                message_id: r.get(1)?,
                created_at: r.get(2)?,
                from_id: r.get(3)?,
                from_name: r.get(4)?,
                snippet: r.get(5)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Turn what the user typed into an FTS5 query: each word quoted (so
/// `AND`, `NEAR`, `*` and quotes are plain text) and matched as a prefix.
pub fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::Page;

    fn conn() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        prepare(&mut c).unwrap();
        c
    }

    fn fixture_messages() -> Vec<ChatMessage> {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/messages.json"
        ))
        .unwrap();
        serde_json::from_str::<Page<ChatMessage>>(&text)
            .unwrap()
            .value
    }

    fn chat(id: &str) -> ChatRow {
        ChatRow {
            id: id.into(),
            chat_type: ChatType::Group,
            topic: None,
            last_message_at: None,
            last_read_at: None,
        }
    }

    fn msg(chat_id: &str, id: &str, created: i64, modified: i64, text: &str) -> MessageRow {
        MessageRow {
            chat_id: chat_id.into(),
            id: id.into(),
            message_type: "message".into(),
            sender: Sender::User {
                id: Some("u1".into()),
                name: Some("Robin".into()),
            },
            created_at: created,
            modified_at: modified,
            edited_at: None,
            deleted_at: None,
            reply_to_id: None,
            body_html: format!("<p>{text}</p>"),
            body_text: text.into(),
            attachments: Vec::new(),
            event_detail: None,
            mentions: Vec::new(),
            importance: Default::default(),
            reactions: Vec::new(),
        }
    }

    fn hits(c: &Connection, q: &str) -> Vec<String> {
        search(c, q, 50)
            .unwrap()
            .into_iter()
            .map(|h| h.message_id)
            .collect()
    }

    fn pk(c: &Connection, id: &str) -> i64 {
        c.query_row("SELECT pk FROM messages WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    fn integrity_check(c: &Connection) {
        c.execute(
            "INSERT INTO messages_fts(messages_fts) VALUES ('integrity-check')",
            [],
        )
        .expect("search index matches the messages table");
    }

    #[test]
    fn migrations_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        drop(Store::open(&path).unwrap());
        let mut c = Connection::open(&path).unwrap();
        prepare(&mut c).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
    }

    #[test]
    fn upgrading_fetches_cached_chats_once_more() {
        let mut c = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..3] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 3).unwrap();
        c.execute_batch(
            "INSERT INTO chats (id, chat_type, msg_cursor) VALUES ('fetched', 'group', 5);
             INSERT INTO chats (id, chat_type) VALUES ('never', 'group');",
        )
        .unwrap();
        prepare(&mut c).unwrap();
        assert!(refetch_newest(&c, "fetched").unwrap());
        assert!(!refetch_newest(&c, "never").unwrap());
        refetched_newest(&c, "fetched").unwrap();
        assert!(!refetch_newest(&c, "fetched").unwrap());
    }

    #[test]
    fn refuses_a_newer_schema() {
        let mut c = conn();
        c.pragma_update(None, "user_version", 99).unwrap();
        assert!(prepare(&mut c).is_err());
    }

    #[test]
    fn graph_messages_to_rows() {
        let rows: Vec<MessageRow> = fixture_messages()
            .iter()
            .map(|m| MessageRow::from_graph("19:c@thread.v2", m).unwrap())
            .collect();

        let first = &rows[0];
        assert_eq!(first.created_at, 1_614_618_259_349);
        assert_eq!(first.modified_at, 1_614_618_302_000);
        assert_eq!(first.edited_at, Some(1_614_618_302_000));
        assert_eq!(rows[1].edited_at, None);
        assert!(
            first
                .body_text
                .contains("Megan Bowen the build is green again"),
            "{:?}",
            first.body_text
        );
        assert!(first.body_text.contains("cargo test --workspace"));
        assert!(!first.body_text.contains('<'));

        assert_eq!(rows[1].sender, Sender::System);
        assert!(
            rows[1]
                .event_detail
                .as_deref()
                .unwrap()
                .contains("membersAddedEventMessageDetail")
        );

        assert_eq!(rows[2].sender.kind(), Some("application"));
        assert_eq!(rows[2].attachments[0].kind, AttachmentKind::Card);
        assert_eq!(rows[2].body_text, "[card]");

        assert_eq!(rows[3].deleted_at, Some(1_614_570_300_500));
        assert_eq!(rows[3].body_text, "");

        // Plain-text body: escaped into HTML, file name searchable.
        assert_eq!(
            rows[4].body_html,
            "Quarterly numbers attached. a &lt; b &amp; c"
        );
        assert_eq!(
            rows[4].body_text,
            "Quarterly numbers attached. a < b & c\n[file: report.pdf]"
        );

        // Importance, and reactions: old clients' names as emoji, custom
        // ones by their name.
        assert_eq!(first.importance, Importance::Normal);
        assert_eq!(rows[4].importance, Importance::High);
        let reactions: Vec<(&str, Option<&str>)> = first
            .reactions
            .iter()
            .map(|r| (r.emoji.as_str(), r.user_id.as_deref()))
            .collect();
        let (megan, robin) = (
            Some("48d31887-5fad-4d73-a9f5-3c356e68a038"),
            Some("8b081ef6-4792-4def-b2c9-c363a1bf41d5"),
        );
        assert_eq!(
            reactions,
            [("👍", megan), ("😂", robin), ("Party parrot", megan)]
        );

        // Both kept in the cache.
        let mut c = conn();
        upsert_messages(&mut c, &rows).unwrap();
        let read = messages_before(&c, "19:c@thread.v2", None, 10).unwrap();
        let by_id = |id: &str| read.iter().find(|r| r.id == id).unwrap();
        assert_eq!(by_id(&first.id).reactions, first.reactions);
        assert_eq!(by_id(&rows[4].id).importance, Importance::High);
    }

    #[test]
    fn graph_chats_to_rows() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/chats.json"
        ))
        .unwrap();
        let page: Page<Chat> = serde_json::from_str(&text).unwrap();
        let rows: Vec<ChatRow> = page
            .value
            .iter()
            .map(|c| ChatRow::from_graph(c).unwrap())
            .collect();
        assert_eq!(rows[0].last_message_at, Some(1_614_622_812_000));
        assert_eq!(rows[0].last_read_at, Some(1_614_622_792_105));
        assert_eq!(rows[1].topic.as_deref(), Some("Release planning"));
        assert_eq!(rows[2].last_message_at, None);

        let c = conn();
        for r in &rows {
            upsert_chat(&c, r).unwrap();
        }
        let listed: Vec<String> = chats(&c).unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(listed[0], rows[0].id, "newest first");
        assert_eq!(listed[1], rows[1].id);
    }

    #[test]
    fn upsert_chat_keeps_cursor_and_known_times() {
        let mut c = conn();
        let mut row = chat("19:a@thread.v2");
        row.last_message_at = Some(100);
        upsert_chat(&c, &row).unwrap();
        upsert_messages(&mut c, &[msg("19:a@thread.v2", "1", 1, 50, "x")]).unwrap();
        row.last_message_at = None;
        row.topic = Some("Renamed".into());
        upsert_chat(&c, &row).unwrap();
        let stored = &chats(&c).unwrap()[0];
        assert_eq!(stored.last_message_at, Some(100));
        assert_eq!(stored.topic.as_deref(), Some("Renamed"));
        assert_eq!(chat_cursor(&c, "19:a@thread.v2").unwrap(), Some(50));
    }

    #[test]
    fn cursor_only_moves_forward() {
        let mut c = conn();
        upsert_chat(&c, &chat("c")).unwrap();
        assert_eq!(chat_cursor(&c, "c").unwrap(), None);
        upsert_messages(
            &mut c,
            &[msg("c", "1", 1, 500, "a"), msg("c", "2", 2, 300, "b")],
        )
        .unwrap();
        assert_eq!(chat_cursor(&c, "c").unwrap(), Some(500));
        // Scroll-back brings in old messages; the cursor stays.
        upsert_messages(&mut c, &[msg("c", "0", 0, 10, "old")]).unwrap();
        assert_eq!(chat_cursor(&c, "c").unwrap(), Some(500));
    }

    #[test]
    fn older_copy_never_overwrites_newer() {
        let mut c = conn();
        upsert_messages(&mut c, &[msg("c", "1", 1, 200, "edited")]).unwrap();
        upsert_messages(&mut c, &[msg("c", "1", 1, 100, "original")]).unwrap();
        assert_eq!(
            messages_before(&c, "c", None, 10).unwrap()[0].body_text,
            "edited"
        );
    }

    #[test]
    fn search_index_follows_edits_deletes_and_vacuum() {
        let mut c = conn();
        upsert_messages(
            &mut c,
            &[
                msg("c", "1", 1, 1, "alpha beta"),
                msg("c", "2", 2, 2, "gamma"),
                msg("d", "3", 3, 3, "alpha"),
            ],
        )
        .unwrap();
        let mut alpha = hits(&c, "alpha");
        alpha.sort();
        assert_eq!(alpha, ["1", "3"]);
        let pk_before = pk(&c, "1");

        // Edit: same row, new text.
        upsert_messages(&mut c, &[msg("c", "1", 1, 10, "delta")]).unwrap();
        assert_eq!(pk(&c, "1"), pk_before, "upsert keeps the pk");
        assert_eq!(hits(&c, "alpha"), ["3"]);
        assert_eq!(hits(&c, "delta"), ["1"]);

        // Soft delete, as Graph reports it.
        let mut deleted = msg("c", "2", 2, 20, "");
        deleted.deleted_at = Some(20);
        upsert_messages(&mut c, &[deleted]).unwrap();
        assert!(hits(&c, "gamma").is_empty());

        // Hard delete fires the delete trigger.
        c.execute("DELETE FROM messages WHERE id = '1'", [])
            .unwrap();
        assert!(hits(&c, "delta").is_empty());

        // VACUUM keeps explicit pks, so the index still points at the right rows.
        upsert_messages(&mut c, &[msg("c", "4", 4, 4, "epsilon")]).unwrap();
        let pk4 = pk(&c, "4");
        c.execute_batch("VACUUM").unwrap();
        assert_eq!(pk(&c, "4"), pk4);
        assert_eq!(hits(&c, "epsilon"), ["4"]);
        assert_eq!(hits(&c, "alpha"), ["3"]);
        integrity_check(&c);
    }

    #[test]
    fn search_is_prefix_and_literal() {
        let mut c = conn();
        upsert_messages(
            &mut c,
            &[
                msg("c", "1", 1, 1, "deployment finished"),
                msg("c", "2", 2, 2, "say \"NEAR\" AND mean it"),
                msg("c", "3", 3, 3, "Räksmörgås på fredag"),
            ],
        )
        .unwrap();
        assert_eq!(hits(&c, "deploy"), ["1"]);
        assert_eq!(hits(&c, "deploy finish"), ["1"]);
        assert!(hits(&c, "deploy nothing").is_empty());
        assert_eq!(hits(&c, "\"near\" AND"), ["2"]);
        assert_eq!(hits(&c, "räksmörgås"), ["3"]);
        assert!(hits(&c, "   ").is_empty());
        let hit = &search(&c, "finish", 1).unwrap()[0];
        assert_eq!(
            hit.snippet,
            format!("deployment {HIGHLIGHT_START}finished{HIGHLIGHT_END}")
        );
    }

    #[test]
    fn search_is_newest_first() {
        let mut c = conn();
        upsert_messages(
            &mut c,
            &[
                msg("c", "1", 1, 1, "release release release"),
                msg("c", "2", 3, 3, "the release"),
                msg("c", "3", 2, 2, "release"),
            ],
        )
        .unwrap();
        assert_eq!(hits(&c, "release"), ["2", "3", "1"]);
        assert_eq!(message_created_at(&c, "c", "3").unwrap(), Some(2));
        assert_eq!(message_created_at(&c, "c", "9").unwrap(), None);
    }

    #[test]
    fn messages_page_is_oldest_first() {
        let mut c = conn();
        let rows: Vec<MessageRow> = (1..=5)
            .map(|i| msg("c", &i.to_string(), i, i, "x"))
            .collect();
        upsert_messages(&mut c, &rows).unwrap();
        let ids = |v: Vec<MessageRow>| v.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(messages_before(&c, "c", None, 2).unwrap()), ["4", "5"]);
        assert_eq!(
            ids(messages_before(&c, "c", Some(4), 2).unwrap()),
            ["2", "3"]
        );
        assert!(messages_before(&c, "other", None, 2).unwrap().is_empty());
    }

    #[test]
    fn rows_round_trip() {
        let mut c = conn();
        let rows: Vec<MessageRow> = fixture_messages()
            .iter()
            .map(|m| MessageRow::from_graph("19:c@thread.v2", m).unwrap())
            .collect();
        upsert_messages(&mut c, &rows).unwrap();
        let mut back = messages_before(&c, "19:c@thread.v2", None, 50).unwrap();
        back.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        assert_eq!(back, rows);
        integrity_check(&c);
    }

    #[test]
    fn members_and_users() {
        let mut c = conn();
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/members.json"
        ))
        .unwrap();
        let page: Page<ConversationMember> = serde_json::from_str(&text).unwrap();
        let rows: Vec<MemberRow> = page
            .value
            .iter()
            .filter_map(MemberRow::from_graph)
            .collect();
        set_members(&mut c, "c", &rows).unwrap();
        set_members(&mut c, "c", &rows[..1]).unwrap();
        let names: Vec<_> = members(&c, "c")
            .unwrap()
            .into_iter()
            .map(|m| m.display_name.unwrap())
            .collect();
        assert_eq!(names, ["Megan Bowen"]);
    }

    #[test]
    fn titles() {
        let mut c = conn();
        let mut row = chat("g");
        row.topic = Some("Release planning".into());
        upsert_chat(&c, &row).unwrap();
        assert_eq!(chat_title(&c, "g", None).unwrap(), "Release planning");

        upsert_chat(&c, &chat("one")).unwrap();
        let member = |id: &str, name: &str| MemberRow {
            user_id: id.into(),
            display_name: Some(name.into()),
            email: None,
        };
        set_members(
            &mut c,
            "one",
            &[member("me", "Megan"), member("u2", "Robin")],
        )
        .unwrap();
        assert_eq!(chat_title(&c, "one", Some("me")).unwrap(), "Robin");

        upsert_chat(&c, &chat("big")).unwrap();
        let many: Vec<_> = ["A", "B", "C", "D", "E"]
            .iter()
            .map(|n| member(n, n))
            .collect();
        set_members(&mut c, "big", &many).unwrap();
        assert_eq!(chat_title(&c, "big", None).unwrap(), "A, B and 3 others");
    }

    #[test]
    fn new_messages_move_last_message_at() {
        let mut c = conn();
        let mut row = chat("c");
        row.last_message_at = Some(100);
        upsert_chat(&c, &row).unwrap();
        upsert_messages(&mut c, &[msg("c", "1", 50, 50, "older")]).unwrap();
        assert_eq!(chats(&c).unwrap()[0].last_message_at, Some(100));
        upsert_messages(&mut c, &[msg("c", "2", 200, 200, "newer")]).unwrap();
        assert_eq!(chats(&c).unwrap()[0].last_message_at, Some(200));
    }

    #[test]
    fn kv() {
        let c = conn();
        assert_eq!(kv_get(&c, "me").unwrap(), None);
        kv_set(&c, "me", "u1").unwrap();
        kv_set(&c, "me", "u2").unwrap();
        assert_eq!(kv_get(&c, "me").unwrap().as_deref(), Some("u2"));
    }

    #[test]
    fn summaries_count_unread_from_others() {
        let mut c = conn();
        let me = "me";
        let mut row = chat("c");
        row.last_read_at = Some(150);
        upsert_chat(&c, &row).unwrap();
        let mut mine = msg("c", "3", 300, 300, "from me");
        mine.sender = Sender::User {
            id: Some(me.into()),
            name: Some("Me".into()),
        };
        let mut system = msg("c", "4", 400, 400, "");
        system.sender = Sender::System;
        system.message_type = "systemEventMessage".into();
        let mut deleted = msg("c", "5", 500, 500, "");
        deleted.deleted_at = Some(500);
        upsert_messages(
            &mut c,
            &[
                msg("c", "1", 100, 100, "already read"),
                msg("c", "2", 200, 200, "unread one\nsecond line"),
                mine,
                system,
                deleted,
                msg("c", "6", 600, 600, "unread two"),
            ],
        )
        .unwrap();
        let s = &chat_summaries(&c, Some(me)).unwrap()[0];
        assert_eq!((s.unread, s.unread_more), (2, false));
        assert_eq!(s.preview.as_deref(), Some("Robin: unread two"));
        assert_eq!(s.title, "Robin");

        set_last_read(&c, "c", 600).unwrap();
        let s = &chat_summaries(&c, Some(me)).unwrap()[0];
        assert_eq!((s.unread, s.unread_more), (0, false));
        // The read marker never moves back…
        set_last_read(&c, "c", 100).unwrap();
        assert_eq!(chats(&c).unwrap()[0].last_read_at, Some(600));

        // …unless you mark the chat unread: then the newest message from
        // someone else is unread again.
        let at = unread_marker(&c, "c", me).unwrap();
        assert_eq!(at, Some(599));
        set_last_read_back(&c, "c", 599).unwrap();
        let s = &chat_summaries(&c, Some(me)).unwrap()[0];
        assert_eq!((s.unread, s.unread_more), (1, false));
        set_last_read_back(&c, "c", 700).unwrap();
        assert_eq!(chats(&c).unwrap()[0].last_read_at, Some(599));

        // Nobody else wrote: just before the newest message.
        upsert_chat(&c, &chat("quiet")).unwrap();
        assert_eq!(unread_marker(&c, "quiet", me).unwrap(), None);
        let mut row = chat("quiet");
        row.last_message_at = Some(50);
        upsert_chat(&c, &row).unwrap();
        assert_eq!(unread_marker(&c, "quiet", me).unwrap(), Some(49));
    }

    #[test]
    fn mentions_are_kept_and_flag_unread_chats() {
        let mut c = conn();
        let mut row = chat("c");
        row.last_read_at = Some(150);
        upsert_chat(&c, &row).unwrap();
        let mention = |id, user: Option<&str>, everyone| MentionRow {
            id,
            user_id: user.map(Into::into),
            everyone,
        };
        let mut read = msg("c", "1", 100, 100, "@Me, already read");
        read.mentions = vec![mention(0, Some("me"), false)];
        let mut other = msg("c", "2", 200, 200, "@Kim and @Me");
        other.mentions = vec![
            mention(0, Some("kim"), false),
            mention(1, Some("me"), false),
        ];
        upsert_messages(&mut c, &[read, msg("c", "3", 300, 300, "plain")]).unwrap();

        let s = &chat_summaries(&c, Some("me")).unwrap()[0];
        assert!(!s.mentioned, "the mention was read");

        upsert_messages(&mut c, std::slice::from_ref(&other)).unwrap();
        let s = &chat_summaries(&c, Some("me")).unwrap()[0];
        assert!(s.mentioned);
        assert!(chat_summaries(&c, Some("kim")).unwrap()[0].mentioned);

        let back = messages_from(&c, "c", 0).unwrap();
        let back = back.iter().find(|m| m.id == "2").unwrap();
        assert_eq!(back.mentions, other.mentions);
        assert_eq!(back.mentions_of("me"), [1]);
        assert_eq!(back.mentions_of("kim"), [0]);

        // @everyone mentions you too.
        let mut everyone = msg("c", "4", 400, 400, "@Everyone");
        everyone.mentions = vec![mention(0, None, true)];
        assert_eq!(everyone.mentions_of("me"), [0]);
        set_last_read(&c, "c", 300).unwrap();
        assert!(!chat_summaries(&c, Some("me")).unwrap()[0].mentioned);
        upsert_messages(&mut c, &[everyone]).unwrap();
        assert!(chat_summaries(&c, Some("me")).unwrap()[0].mentioned);
    }

    #[test]
    fn summaries_flag_messages_not_fetched_yet() {
        let mut c = conn();
        let mut row = chat("c");
        row.last_read_at = Some(150);
        upsert_chat(&c, &row).unwrap();
        upsert_messages(&mut c, &[msg("c", "1", 100, 100, "old")]).unwrap();
        // The chat list says there's a newer message than the cache has.
        row.last_message_at = Some(900);
        upsert_chat(&c, &row).unwrap();
        let s = &chat_summaries(&c, None).unwrap()[0];
        assert_eq!((s.unread, s.unread_more), (0, true));
        // No read marker: nothing counts as unread.
        upsert_chat(&c, &chat("d")).unwrap();
        let d = chat_summaries(&c, None).unwrap();
        let d = d.iter().find(|s| s.id == "d").unwrap();
        assert_eq!(
            (d.unread, d.unread_more, d.preview.as_deref()),
            (0, false, None)
        );
    }

    #[test]
    fn previews() {
        let mut c = conn();
        let mut one = chat("one");
        one.chat_type = ChatType::OneOnOne;
        upsert_chat(&c, &one).unwrap();
        upsert_chat(&c, &chat("group")).unwrap();
        set_members(
            &mut c,
            "group",
            &[MemberRow {
                user_id: "u9".into(),
                display_name: Some("Megan Bowen".into()),
                email: None,
            }],
        )
        .unwrap();
        upsert_messages(&mut c, &[msg("one", "1", 100, 100, "hi there")]).unwrap();
        let mut event = msg("group", "2", 200, 200, "");
        event.sender = Sender::System;
        event.event_detail = Some(
            r##"{"@odata.type":"#microsoft.graph.membersAddedEventMessageDetail",
                 "members":[{"id":"u9","displayName":null}],
                 "initiator":{"user":{"id":"me"}}}"##
                .into(),
        );
        upsert_messages(&mut c, &[event]).unwrap();
        let all = chat_summaries(&c, Some("me")).unwrap();
        let preview = |id: &str| {
            all.iter()
                .find(|s| s.id == id)
                .unwrap()
                .preview
                .clone()
                .unwrap()
        };
        assert_eq!(preview("one"), "hi there", "no name in a 1:1 chat");
        assert_eq!(preview("group"), "You added Megan Bowen");
    }

    #[test]
    fn message_windows() {
        let mut c = conn();
        upsert_chat(&c, &chat("c")).unwrap();
        let rows: Vec<_> = (1..=5)
            .map(|i| msg("c", &i.to_string(), i * 100, i * 100, "x"))
            .collect();
        upsert_messages(&mut c, &rows).unwrap();
        let ids = |rows: Vec<MessageRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(messages_from(&c, "c", 300).unwrap()), ["3", "4", "5"]);
        assert_eq!(oldest_message_at(&c, "c").unwrap(), Some(100));
        assert_eq!(newest_message_at(&c, "c").unwrap(), Some(500));
        assert_eq!(oldest_message_at(&c, "none").unwrap(), None);
    }

    #[tokio::test]
    async fn store_thread() {
        let store = Store::open_in_memory().unwrap();
        store.call(|c| kv_set(c, "k", "v")).await.unwrap();
        let v = store.call(|c| kv_get(c, "k")).await.unwrap();
        assert_eq!(v.as_deref(), Some("v"));
        let clone = store.clone();
        drop(store);
        assert_eq!(
            clone.call(|c| kv_get(c, "k")).await.unwrap().as_deref(),
            Some("v")
        );
    }
}
