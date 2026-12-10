//! What to draw: the chat list's rows and the open chat's messages, worked
//! out from the core's data off the UI thread (see `backend`), so drawing
//! only lays them out.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use comrade_core::api::{
    ChatMessages, Draft, Message, Person, PresenceStatus, Reactions, Status, edit_draft,
};
use comrade_core::graph::models::{ChatType, Sender};
use comrade_core::html;
use comrade_core::open::web_url;
use comrade_core::store::{self, AttachmentKind, ChatSummary, Importance};
use time::{Date, OffsetDateTime, UtcOffset};

/// Messages from the same person this close together share one header.
const GROUP_GAP_MS: i64 = 5 * 60 * 1000;

/// This machine's UTC offset, for showing times. Set by [`set_local_offset`]
/// while the process still has one thread.
static LOCAL_OFFSET: OnceLock<UtcOffset> = OnceLock::new();

/// Read the local UTC offset. Call it first in `main`: it can only be read
/// safely while the process has one thread.
pub fn set_local_offset() {
    let _ = LOCAL_OFFSET.set(UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC));
}

/// A colour, as red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// The palette: dark, like the TUI, and quiet. Grey neutrals, one accent
/// for what wants attention, and status colours only for status.
pub mod colors {
    use super::Rgb;

    /// The chat pane.
    pub const BACKGROUND: Rgb = Rgb(0x18, 0x18, 0x1b);
    /// The chat list: a shade darker, so it needs no border.
    pub const SIDEBAR: Rgb = Rgb(0x13, 0x13, 0x15);
    /// Raised a little: the compose box, code, images still loading.
    pub const SURFACE: Rgb = Rgb(0x22, 0x22, 0x26);
    /// The selected chat; buttons.
    pub const SELECTED: Rgb = Rgb(0x26, 0x26, 0x2b);
    /// A chat under the pointer.
    pub const HOVER: Rgb = Rgb(0x1c, 0x1c, 0x20);
    /// The few lines left: the jump button's edge.
    pub const BORDER: Rgb = Rgb(0x2a, 0x2a, 0x30);
    pub const TEXT: Rgb = Rgb(0xe6, 0xe6, 0xe9);
    pub const DIM: Rgb = Rgb(0x86, 0x86, 0x8f);
    /// Links, mentions, unread counts.
    pub const ACCENT: Rgb = Rgb(0x8c, 0xa6, 0xf8);
    pub const GOOD: Rgb = Rgb(0x7f, 0xc4, 0x8c);
    pub const WARN: Rgb = Rgb(0xd9, 0xb0, 0x6c);
    pub const BAD: Rgb = Rgb(0xe8, 0x80, 0x8a);
}

/// One row of the chat list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatItem {
    pub id: String,
    pub title: String,
    /// "Robin: see you then"; one line.
    pub preview: String,
    /// "14:05" today, "Mon" this week, "7 Dec" this year, else "2025-12-07".
    pub time: String,
    /// "3", "3+" when there may be more, "•" for some; "@" in front when
    /// one mentions you. Empty when read.
    pub badge: String,
    pub unread: bool,
    pub kind: ChatType,
}

pub fn chat_items(chats: &[ChatSummary]) -> Vec<ChatItem> {
    let today = today();
    chats
        .iter()
        .map(|c| {
            let mut badge = match (c.unread, c.unread_more) {
                (0, false) => String::new(),
                (0, true) => "•".into(),
                (n, false) => n.to_string(),
                (n, true) => format!("{n}+"),
            };
            if c.mentioned && !badge.is_empty() {
                badge.insert(0, '@');
            }
            ChatItem {
                id: c.id.clone(),
                title: c.title.clone(),
                preview: c
                    .preview
                    .as_deref()
                    .and_then(|p| p.lines().next())
                    .unwrap_or_default()
                    .to_owned(),
                time: c
                    .last_message_at
                    .map(|t| list_time(t, today))
                    .unwrap_or_default(),
                badge,
                unread: c.is_unread(),
                kind: c.chat_type,
            }
        })
        .collect()
}

/// The open chat, ready to draw.
#[derive(Debug, Clone)]
pub struct Messages {
    pub chat_id: String,
    /// Oldest first.
    pub items: Vec<MessageItem>,
    /// The chat's first message is included.
    pub at_start: bool,
    /// Older messages are on their way.
    pub loading_older: bool,
    /// The chat's members but you: who you can mention.
    pub members: Vec<Person>,
}

/// A message's content, top to bottom.
pub type Blocks = Arc<Vec<Block>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// A paragraph as Teams wrote it, in styled pieces; drawing wraps it.
    /// Empty, it's a blank line.
    Text(Vec<Piece>),
    /// An image, on a line of its own.
    Image(html::InlineImage),
}

/// One message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageItem {
    pub id: String,
    /// "Today", "Yesterday", "Monday 7 December": the day starts here.
    pub day: Option<String>,
    /// The sender and time, on the first of a run of messages from one
    /// person.
    pub header: Option<Header>,
    /// A system event ("Robin added Megan"), drawn as one dim line with
    /// its time.
    pub event: Option<Event>,
    /// The text and images.
    pub blocks: Blocks,
    /// The message it replies to, quoted above its text.
    pub quote: Option<Quote>,
    /// How a reply to it quotes it; `None` for what you can't reply to
    /// (system events, deleted messages).
    pub reply: Option<Quote>,
    /// Marked important or urgent.
    pub importance: Importance,
    /// One entry per emoji.
    pub reactions: Vec<Reactions>,
    /// Yours to edit: its text and mentions, for the compose box.
    pub edit: Option<Arc<Draft>>,
    /// Yours, and not deleted.
    pub can_delete: bool,
    /// Yours, and deleted: you can bring it back.
    pub undelete: bool,
}

/// A quoted message: what a reply quotes, or what replying would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// The quoted message's ID; `None` if Teams didn't say.
    pub message_id: Option<String>,
    /// A name, or "You".
    pub sender: String,
    /// Its text in short, on one line.
    pub preview: String,
}

/// The most characters of a message's text a reply to it shows.
const QUOTE_PREVIEW: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// A name, or "You".
    pub name: String,
    /// "14:02"
    pub time: String,
    /// Sent by an app (a bot), not a person.
    pub app: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub text: String,
    pub time: String,
}

/// A piece of text with one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub style: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    /// Monospace, on [`colors::SURFACE`].
    pub code: bool,
    /// In [`colors::ACCENT`], underlined; clicking opens this address.
    pub link: Option<String>,
    /// `@Name`, bold in [`colors::ACCENT`].
    pub mention: bool,
    /// A mention of you: as a mention, on a wash of [`colors::ACCENT`].
    pub mention_you: bool,
    /// In [`colors::DIM`]: placeholders, "(edited)", a link's site.
    pub dim: bool,
}

/// Turns the core's messages into [`Messages`], keeping each message's
/// rendered text from one list to the next, as rendering the HTML is the
/// expensive part and the core sends the whole list on every change.
#[derive(Default)]
pub struct MessageCache {
    chat_id: String,
    /// Message ID → what was rendered of it.
    rendered: HashMap<String, Rendered>,
}

struct Rendered {
    modified_at: i64,
    blocks: Blocks,
    edit: Option<Arc<Draft>>,
}

impl MessageCache {
    pub fn messages(&mut self, m: &ChatMessages) -> Messages {
        if self.chat_id != m.chat_id {
            self.chat_id = m.chat_id.clone();
            self.rendered.clear();
        }
        let mut rendered = HashMap::with_capacity(m.messages.len());
        let items = message_items(&m.messages, |message| {
            let row = &message.row;
            let kept = self.rendered.remove(&row.id).filter(|r| {
                r.modified_at == row.modified_at && r.edit.is_some() == message.can_edit
            });
            let kept = kept.unwrap_or_else(|| Rendered {
                modified_at: row.modified_at,
                blocks: Arc::new(blocks(message)),
                edit: message.can_edit.then(|| Arc::new(edit_draft(row))),
            });
            let both = (kept.blocks.clone(), kept.edit.clone());
            rendered.insert(row.id.clone(), kept);
            both
        });
        self.rendered = rendered;
        Messages {
            chat_id: m.chat_id.clone(),
            items,
            at_start: m.at_start,
            loading_older: m.loading_older,
            members: m.members.clone(),
        }
    }
}

/// The messages to draw, oldest first; `text` gives each one's blocks, and
/// what editing it starts from.
fn message_items(
    messages: &[Message],
    mut text: impl FnMut(&Message) -> (Blocks, Option<Arc<Draft>>),
) -> Vec<MessageItem> {
    let today = today();
    let mut items = Vec::with_capacity(messages.len());
    let mut previous: Option<&Message> = None;
    for m in messages {
        let row = &m.row;
        let date = local(row.created_at).date();
        let new_day = previous.is_none_or(|p| local(p.row.created_at).date() != date);
        let day = new_day.then(|| day_label(date, today));
        if row.sender == Sender::System {
            items.push(MessageItem {
                id: row.id.clone(),
                day,
                header: None,
                event: Some(Event {
                    text: m.event_text.as_deref().unwrap_or("System event").to_owned(),
                    time: clock(row.created_at),
                }),
                blocks: Arc::default(),
                quote: None,
                reply: None,
                importance: Importance::Normal,
                reactions: Vec::new(),
                edit: None,
                can_delete: false,
                undelete: false,
            });
            previous = Some(m);
            continue;
        }
        let continues = !new_day
            && previous.is_some_and(|p| {
                p.row.sender != Sender::System
                    && same_sender(&p.row.sender, &row.sender)
                    && row.created_at - p.row.created_at < GROUP_GAP_MS
            });
        let name = if m.mine {
            "You".to_owned()
        } else {
            row.sender.name().unwrap_or("Unknown").to_owned()
        };
        let reply = row.deleted_at.is_none().then(|| {
            let text = store::one_line(&row.body_text);
            Quote {
                message_id: Some(row.id.clone()),
                sender: name.clone(),
                preview: if text.is_empty() {
                    "(no text)".to_owned()
                } else {
                    text.chars().take(QUOTE_PREVIEW).collect()
                },
            }
        });
        let quote = m
            .quote
            .as_ref()
            .filter(|_| row.deleted_at.is_none())
            .map(|q| Quote {
                message_id: q.message_id.clone(),
                sender: match (&q.sender, q.mine) {
                    (_, true) => "You".to_owned(),
                    (Some(name), false) => name.clone(),
                    (None, false) => "Unknown".to_owned(),
                },
                preview: q.preview.clone(),
            });
        let header = (!continues).then(|| Header {
            name,
            time: clock(row.created_at),
            app: matches!(row.sender, Sender::Application { .. }),
        });
        let (blocks, edit) = text(m);
        items.push(MessageItem {
            id: row.id.clone(),
            day,
            header,
            event: None,
            blocks,
            quote,
            reply,
            importance: if row.deleted_at.is_none() {
                row.importance
            } else {
                Importance::Normal
            },
            reactions: m.reactions.clone(),
            edit,
            can_delete: m.can_delete,
            undelete: m.mine && row.deleted_at.is_some(),
        });
        previous = Some(m);
    }
    items
}

/// A message's paragraphs and images, then its attachments, deleted and
/// edited markers.
fn blocks(m: &Message) -> Vec<Block> {
    let row = &m.row;
    let dim = |text: &str, italic| Piece {
        text: text.to_owned(),
        style: Style {
            dim: true,
            italic,
            ..Style::default()
        },
    };
    if row.deleted_at.is_some() {
        let text = if m.mine {
            "You deleted this message"
        } else {
            "Message deleted"
        };
        return vec![Block::Text(vec![dim(text, true)])];
    }
    let blank = |pieces: &[Piece]| pieces.iter().all(|piece| piece.text.trim().is_empty());
    let mut blocks = Vec::new();
    // The width only matters for preformatted blocks, which html2text
    // wraps itself; drawing wraps everything else to the window.
    for line in html::styled_lines(&row.body_html, 100_000, &m.mentions_you) {
        let mut pieces = Vec::new();
        let mut images = false;
        for run in line {
            if let Some(image) = run.style.image {
                // An image breaks the line: text before it, the image, the
                // text after it.
                let before = std::mem::take(&mut pieces);
                if !blank(&before) {
                    blocks.push(Block::Text(before));
                }
                blocks.push(Block::Image(image));
                images = true;
            } else {
                pieces.push(Piece {
                    style: style(&run.style),
                    text: run.text,
                });
            }
        }
        if !images || !blank(&pieces) {
            blocks.push(Block::Text(pieces));
        }
    }
    // Teams' trailing empty paragraphs would leave gaps under messages.
    while blocks
        .last()
        .is_some_and(|b| matches!(b, Block::Text(pieces) if blank(pieces)))
    {
        blocks.pop();
    }
    for attachment in &row.attachments {
        if let Some(placeholder) = attachment.placeholder() {
            let mut piece = dim(&placeholder, false);
            if attachment.kind == AttachmentKind::File {
                piece.style.link = attachment.url.as_deref().and_then(web_url);
            }
            blocks.push(Block::Text(vec![piece]));
        }
    }
    if blocks.is_empty() {
        blocks.push(Block::Text(vec![dim("(no text)", false)]));
    }
    if row.edited_at.is_some() {
        match blocks.last_mut() {
            Some(Block::Text(pieces)) => pieces.push(dim(" (edited)", false)),
            _ => blocks.push(Block::Text(vec![dim("(edited)", false)])),
        }
    }
    blocks
}

fn style(s: &html::RunStyle) -> Style {
    Style {
        bold: s.bold,
        italic: s.italic,
        strike: s.strike,
        code: s.code || s.pre,
        // Only what the core will open: http, https and mailto.
        link: s.link.as_deref().and_then(web_url),
        mention: s.mention,
        mention_you: s.mention_of_you,
        dim: s.site,
    }
}

fn same_sender(a: &Sender, b: &Sender) -> bool {
    a.kind() == b.kind() && a.id().is_some() && a.id() == b.id()
}

// ---------------------------------------------------------------- time

fn local(ms: i64) -> OffsetDateTime {
    let offset = LOCAL_OFFSET.get().copied().unwrap_or(UtcOffset::UTC);
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .to_offset(offset)
}

fn today() -> Date {
    local(comrade_core::timestamp::now_ms()).date()
}

/// "14:05"
pub fn clock(ms: i64) -> String {
    let t = local(ms);
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// "14:05" today, "Mon" this week, "7 Dec" this year, else "2025-12-07".
fn list_time(ms: i64, today: Date) -> String {
    let date = local(ms).date();
    let days = (today - date).whole_days();
    if days <= 0 {
        clock(ms)
    } else if days < 7 {
        short(&date.weekday().to_string())
    } else if date.year() == today.year() {
        format!("{} {}", date.day(), short(&date.month().to_string()))
    } else {
        format!(
            "{}-{:02}-{:02}",
            date.year(),
            u8::from(date.month()),
            date.day()
        )
    }
}

/// "Today", "Yesterday", "Monday 7 December", "Monday 7 December 2025".
fn day_label(date: Date, today: Date) -> String {
    match (today - date).whole_days() {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        _ if date.year() == today.year() => {
            format!("{} {} {}", date.weekday(), date.day(), date.month())
        }
        _ => format!(
            "{} {} {} {}",
            date.weekday(),
            date.day(),
            date.month(),
            date.year()
        ),
    }
}

fn short(name: &str) -> String {
    name.chars().take(3).collect()
}

// ---------------------------------------------------------------- mentions

/// The most people the mention list shows.
pub const MENTION_ROWS: usize = 8;

/// The `@name` being typed just before `cursor` (a byte offset into
/// `text`): where its `@` is, and the letters typed after it. The `@` must
/// start a word, so an email address isn't one.
pub fn mention_at(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let typed = &before[at + 1..];
    let in_name = |c: char| c.is_alphanumeric() || c == '-' || c == '\'';
    let starts_word = before[..at]
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || "([{\"".contains(c));
    (starts_word && typed.chars().all(in_name)).then_some((at, typed))
}

/// The members with a word of their name starting with `typed`, ignoring
/// case: [`MENTION_ROWS`] at most.
pub fn mention_matches(members: &[Person], typed: &str) -> Vec<Person> {
    let typed = typed.to_lowercase();
    members
        .iter()
        .filter(|person| {
            person
                .name
                .split_whitespace()
                .any(|word| word.to_lowercase().starts_with(&typed))
        })
        .take(MENTION_ROWS)
        .cloned()
        .collect()
}

/// What a mention of `person` is written as.
pub fn mention_text(person: &Person) -> String {
    format!("@{} ", person.name)
}

/// Of the people picked from the mention list while writing, those whose
/// `@Name` is still in `text`, each once.
pub fn mentioned(text: &str, picked: &[Person]) -> Vec<Person> {
    let mut people: Vec<Person> = Vec::new();
    for person in picked {
        if text.contains(&format!("@{}", person.name))
            && !people.iter().any(|p| p.user_id == person.user_id)
        {
            people.push(person.clone());
        }
    }
    people
}

// ---------------------------------------------------------------- presence

/// Your presence at the foot of the chat list: the dot's colour, the
/// words, and their colour.
pub fn presence_line(status: &PresenceStatus) -> (Rgb, String, Rgb) {
    let dot = match status {
        PresenceStatus::Set {
            chosen: Some(chosen),
            ..
        } => match chosen {
            Status::Available => colors::GOOD,
            Status::Away | Status::BeRightBack => colors::WARN,
            Status::Busy | Status::DoNotDisturb => colors::BAD,
            Status::Offline => colors::DIM,
        },
        PresenceStatus::Set { away: true, .. } => colors::WARN,
        PresenceStatus::Set { away: false, .. } => colors::GOOD,
        PresenceStatus::NeedsSignIn | PresenceStatus::Failed { .. } => colors::DIM,
    };
    match (status, status.label()) {
        (_, Some(label)) => (dot, label.to_owned(), colors::DIM),
        (PresenceStatus::Failed { reason }, None) => (
            dot,
            format!("Couldn't set your status: {reason}"),
            colors::WARN,
        ),
        _ => (dot, "Sign in to show your status".to_owned(), colors::DIM),
    }
}

#[cfg(test)]
mod tests {
    use comrade_core::store::{AttachmentRow, MessageRow};

    use super::*;

    const HOUR: i64 = 3_600_000;

    fn robin() -> Sender {
        Sender::User {
            id: Some("u1".into()),
            name: Some("Robin Kline".into()),
        }
    }

    fn message(id: &str, sender: Sender, at: i64, html: &str) -> Message {
        Message {
            row: MessageRow {
                chat_id: "c".into(),
                id: id.into(),
                message_type: "message".into(),
                sender,
                created_at: at,
                modified_at: at,
                edited_at: None,
                deleted_at: None,
                reply_to_id: None,
                body_html: html.into(),
                body_text: String::new(),
                attachments: Vec::new(),
                event_detail: None,
                mentions: Vec::new(),
                importance: Default::default(),
                reactions: Vec::new(),
            },
            event_text: None,
            mine: false,
            mentions_you: Vec::new(),
            quote: None,
            reactions: Vec::new(),
            can_edit: false,
            can_delete: false,
        }
    }

    fn person(user_id: &str, name: &str) -> Person {
        Person {
            user_id: user_id.into(),
            name: name.into(),
            email: None,
        }
    }

    fn items(messages: &[Message]) -> Vec<MessageItem> {
        MessageCache::default()
            .messages(&ChatMessages {
                chat_id: "c".into(),
                messages: messages.to_vec(),
                at_start: true,
                loading_older: false,
                members: Vec::new(),
            })
            .items
    }

    fn text(item: &MessageItem) -> Vec<String> {
        item.blocks
            .iter()
            .map(|block| match block {
                Block::Text(pieces) => pieces.iter().map(|piece| piece.text.as_str()).collect(),
                Block::Image(image) => format!("<{}>", image.url),
            })
            .collect()
    }

    fn pieces(item: &MessageItem) -> Vec<&Piece> {
        item.blocks
            .iter()
            .flat_map(|block| match block {
                Block::Text(pieces) => pieces.as_slice(),
                Block::Image(_) => &[],
            })
            .collect()
    }

    #[test]
    fn groups_runs_of_messages_and_marks_days() {
        let now = comrade_core::timestamp::now_ms();
        let yesterday = now - 24 * HOUR;
        let mut mine = message(
            "4",
            Sender::User {
                id: Some("me".into()),
                name: Some("Me".into()),
            },
            now,
            "<p>ok</p>",
        );
        mine.mine = true;
        let mut event = message("5", Sender::System, now + 1, "");
        event.event_text = Some("Robin added Megan".into());
        let items = items(&[
            message("1", robin(), yesterday, "<p>first</p>"),
            message("2", robin(), yesterday + 60_000, "<p>second</p>"),
            message("3", robin(), now, "<p>next day</p>"),
            mine,
            event,
        ]);
        let shape: Vec<(Option<&str>, Option<&str>)> = items
            .iter()
            .map(|m| (m.day.as_deref(), m.header.as_ref().map(|h| h.name.as_str())))
            .collect();
        assert_eq!(
            shape,
            [
                (Some("Yesterday"), Some("Robin Kline")),
                (None, None),
                (Some("Today"), Some("Robin Kline")),
                (None, Some("You")),
                (None, None),
            ]
        );
        assert_eq!(text(&items[1]), ["second"]);
        assert_eq!(items[4].event.as_ref().unwrap().text, "Robin added Megan");
    }

    #[test]
    fn quotes_and_what_a_reply_would_quote() {
        let mut original = message("1", robin(), 0, "<p>the plan</p><p>for today</p>");
        original.row.body_text = "the plan\nfor today".into();
        let mut reply = message(
            "2",
            robin(),
            1,
            r#"<attachment id="1"></attachment><p>yes</p>"#,
        );
        reply.row.body_text = "yes".into();
        reply.quote = Some(comrade_core::api::Quoted {
            message_id: Some("1".into()),
            sender: Some("Megan Bowen".into()),
            mine: true,
            preview: "the plan".into(),
        });
        let mut deleted = message("3", robin(), 2, "");
        deleted.row.deleted_at = Some(3);
        deleted.row.importance = Importance::Urgent;
        let mut event = message("4", Sender::System, 3, "");
        event.event_text = Some("Robin added Megan".into());
        let items = items(&[original, reply, deleted, event]);
        let quote = |message_id: &str, sender: &str, preview: &str| Quote {
            message_id: Some(message_id.into()),
            sender: sender.into(),
            preview: preview.into(),
        };
        assert_eq!(items[0].quote, None);
        assert_eq!(
            items[0].reply,
            Some(quote("1", "Robin Kline", "the plan for today"))
        );
        assert_eq!(items[1].quote, Some(quote("1", "You", "the plan")));
        assert_eq!(text(&items[1]), ["yes"]);
        assert_eq!((&items[2].reply, &items[3].reply), (&None, &None));
        // A deleted message isn't urgent any more.
        assert_eq!(items[2].importance, Importance::Normal);
    }

    #[test]
    fn styles_links_mentions_and_markers() {
        let now = comrade_core::timestamp::now_ms();
        let mut m = message(
            "1",
            robin(),
            now,
            r#"<p><b>Hi</b> <a href="https://github.com/o/r/pull/1">the PR</a> and <a href="javascript:alert(1)">this</a></p><p></p>"#,
        );
        m.row.edited_at = Some(now);
        m.row.attachments = vec![AttachmentRow {
            kind: AttachmentKind::File,
            name: Some("report.pdf".into()),
            url: Some("https://contoso.sharepoint.com/r/report.pdf".into()),
            quote: None,
        }];
        let item = &items(&[m])[0];
        let pieces = pieces(item);
        let find = |t: &str| pieces.iter().find(|p| p.text.contains(t)).unwrap();
        assert!(find("Hi").style.bold);
        assert_eq!(
            find("the PR").style.link.as_deref(),
            Some("https://github.com/o/r/pull/1")
        );
        assert_eq!(find("this").style.link, None, "no javascript: links");
        assert_eq!(
            find("report.pdf").style.link.as_deref(),
            Some("https://contoso.sharepoint.com/r/report.pdf")
        );
        let last = *pieces.last().unwrap();
        assert_eq!((last.text.as_str(), last.style.dim), (" (edited)", true));
        assert_eq!(item.blocks.len(), 2, "the empty paragraph is dropped");
    }

    #[test]
    fn images_get_lines_of_their_own() {
        let now = comrade_core::timestamp::now_ms();
        let html = concat!(
            r#"<p>Look</p><p><img src="https://g.example/a/$value" alt="image" width="250" height="190"></p>"#,
            r#"<p>before <img src="https://g.example/b/$value"> after</p><p><img src="https://g.example/c/$value"></p><p></p>"#,
        );
        let mut m = message("1", robin(), now, html);
        m.row.edited_at = Some(now);
        let item = &items(&[m])[0];
        assert_eq!(
            text(item),
            [
                "Look",
                "<https://g.example/a/$value>",
                "before ",
                "<https://g.example/b/$value>",
                " after",
                "<https://g.example/c/$value>",
                "(edited)",
            ]
        );
        let Block::Image(image) = &item.blocks[1] else {
            panic!("not an image");
        };
        assert_eq!(image.size, Some((250, 190)));
    }

    #[test]
    fn keeps_rendered_text_until_a_message_changes() {
        let now = comrade_core::timestamp::now_ms();
        let mut cache = MessageCache::default();
        let mut list = ChatMessages {
            chat_id: "c".into(),
            messages: vec![message("1", robin(), now, "<p>one</p>")],
            at_start: true,
            loading_older: false,
            members: vec![person("u1", "Robin Kline")],
        };
        let first = cache.messages(&list).items[0].blocks.clone();
        let again = cache.messages(&list).items[0].blocks.clone();
        assert!(Arc::ptr_eq(&first, &again), "rendered once");
        list.messages[0].row.body_html = "<p>edited</p>".into();
        list.messages[0].row.modified_at += 1;
        let edited = cache.messages(&list).items[0].blocks.clone();
        assert!(matches!(&edited[0], Block::Text(pieces) if pieces[0].text == "edited"));
        assert_eq!(cache.messages(&list).members, list.members);
    }

    #[test]
    fn your_messages_can_be_edited_and_deleted() {
        let now = comrade_core::timestamp::now_ms();
        let me = Sender::User {
            id: Some("me".into()),
            name: Some("Sam Taylor".into()),
        };
        let mut yours = message(
            "1",
            me.clone(),
            now,
            r#"<p><at id="0">Robin Kline</at> can you <b>look</b>?</p>"#,
        );
        yours.row.mentions = vec![comrade_core::store::MentionRow {
            id: 0,
            user_id: Some("u1".into()),
            everyone: false,
        }];
        (yours.mine, yours.can_edit, yours.can_delete) = (true, true, true);
        let mut deleted = message("2", me, now + 1, "");
        deleted.row.deleted_at = Some(now + 2);
        deleted.mine = true;
        let theirs = message("3", robin(), now + 3, "<p>sure</p>");
        let mut cache = MessageCache::default();
        let mut list = ChatMessages {
            chat_id: "c".into(),
            messages: vec![yours, deleted, theirs],
            at_start: true,
            loading_older: false,
            members: Vec::new(),
        };
        let shown = cache.messages(&list).items;
        let draft = shown[0].edit.as_deref().expect("yours to edit");
        assert_eq!(draft.text, "@Robin Kline can you look?");
        assert_eq!(draft.mentions, [person("u1", "Robin Kline")]);
        assert!(shown[0].can_delete && !shown[0].undelete);
        assert_eq!(text(&shown[1]), ["You deleted this message"]);
        assert!(shown[1].edit.is_none() && !shown[1].can_delete && shown[1].undelete);
        assert!(shown[2].edit.is_none() && !shown[2].can_delete && !shown[2].undelete);
        // Kept with the text while the message doesn't change, and gone
        // once it can't be edited.
        let again = cache.messages(&list).items;
        assert!(Arc::ptr_eq(
            shown[0].edit.as_ref().unwrap(),
            again[0].edit.as_ref().unwrap()
        ));
        list.messages[0].can_edit = false;
        assert_eq!(cache.messages(&list).items[0].edit, None);
        // Someone else's deleted message stays anonymous.
        let mut gone = message("4", robin(), now, "");
        gone.row.deleted_at = Some(now);
        assert_eq!(text(&items(&[gone])[0]), ["Message deleted"]);
    }

    #[test]
    fn finds_the_name_being_typed() {
        assert_eq!(mention_at("@", 1), Some((0, "")));
        assert_eq!(mention_at("hi @rob", 7), Some((3, "rob")));
        assert_eq!(mention_at("hi @rob", 5), Some((3, "r")), "up to the cursor");
        assert_eq!(mention_at("(@O'Br", 6), Some((1, "O'Br")));
        assert_eq!(mention_at("hi @rob kl", 10), None, "a space ends it");
        assert_eq!(mention_at("mail sam@contoso", 16), None, "not an address");
        assert_eq!(mention_at("@rob, ", 6), None);
        assert_eq!(mention_at("no at", 5), None);
        assert_eq!(mention_at("@åsa", "@åsa".len()), Some((0, "åsa")));
        assert_eq!(mention_at("@åsa", 2), None, "not on a character boundary");
    }

    #[test]
    fn matches_any_word_of_a_name() {
        let members = [
            person("u1", "Robin Kline"),
            person("u2", "Megan Bowen"),
            person("u3", "Alex Wilber"),
        ];
        let names = |typed| -> Vec<String> {
            mention_matches(&members, typed)
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        assert_eq!(names("ro"), ["Robin Kline"]);
        assert_eq!(names("WIL"), ["Alex Wilber"]);
        assert_eq!(names("b"), ["Megan Bowen"]);
        assert_eq!(names(""), ["Robin Kline", "Megan Bowen", "Alex Wilber"]);
        assert!(names("x").is_empty());
        let many: Vec<Person> = (0..20)
            .map(|n| person(&n.to_string(), &format!("Person {n}")))
            .collect();
        assert_eq!(mention_matches(&many, "pe").len(), MENTION_ROWS);
    }

    #[test]
    fn sends_only_the_mentions_still_written() {
        let robin = person("u1", "Robin Kline");
        let megan = person("u2", "Megan Bowen");
        let picked = [robin.clone(), megan.clone(), robin.clone()];
        let text = format!("{}and {}hi", mention_text(&robin), mention_text(&megan));
        assert_eq!(text, "@Robin Kline and @Megan Bowen hi");
        assert_eq!(mentioned(&text, &picked), [robin.clone(), megan]);
        assert_eq!(mentioned("@Robin Kline only", &picked), [robin]);
        assert!(mentioned("@Robin K", &picked).is_empty(), "cut short");
        assert!(mentioned("Robin Kline", &picked).is_empty(), "no @");
    }

    #[test]
    fn presence_colours() {
        let set = |chosen, away| PresenceStatus::Set { chosen, away };
        let line = |status: PresenceStatus| {
            let (dot, text, _) = presence_line(&status);
            (dot, text)
        };
        assert_eq!(line(set(None, false)), (colors::GOOD, "Available".into()));
        assert_eq!(line(set(None, true)), (colors::WARN, "Away".into()));
        assert_eq!(
            line(set(Some(Status::DoNotDisturb), true)),
            (colors::BAD, "Do not disturb".into())
        );
        assert_eq!(
            line(set(Some(Status::Busy), false)),
            (colors::BAD, "Busy".into())
        );
        assert_eq!(
            line(set(Some(Status::BeRightBack), false)),
            (colors::WARN, "Be right back".into())
        );
        assert_eq!(
            line(set(Some(Status::Away), false)),
            (colors::WARN, "Away".into())
        );
        assert_eq!(
            line(set(Some(Status::Offline), false)),
            (colors::DIM, "Offline".into())
        );
        assert_eq!(
            line(PresenceStatus::NeedsSignIn),
            (colors::DIM, "Sign in to show your status".into())
        );
        let (_, text, rgb) = presence_line(&PresenceStatus::Failed {
            reason: "403".into(),
        });
        assert_eq!(
            (text.as_str(), rgb),
            ("Couldn't set your status: 403", colors::WARN)
        );
    }

    #[test]
    fn chat_rows() {
        let chat = |unread, more, mentioned| ChatSummary {
            id: "c".into(),
            chat_type: ChatType::Group,
            title: "Release planning".into(),
            last_message_at: Some(comrade_core::timestamp::now_ms()),
            unread,
            unread_more: more,
            mentioned,
            preview: Some("Robin: see you\nthen".into()),
        };
        let rows = chat_items(&[
            chat(0, false, false),
            chat(3, false, false),
            chat(3, true, true),
            chat(0, true, false),
        ]);
        let badges: Vec<(&str, bool)> = rows.iter().map(|r| (r.badge.as_str(), r.unread)).collect();
        assert_eq!(
            badges,
            [("", false), ("3", true), ("@3+", true), ("•", true)]
        );
        assert_eq!(rows[0].preview, "Robin: see you");
    }
}
