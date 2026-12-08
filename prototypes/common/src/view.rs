//! The view model: what to draw for the chat list and the messages, and in
//! which colours, worked out once for every toolkit.

use comrade_core::api::Message;
use comrade_core::graph::models::{ChatType, Sender};
use comrade_core::html;
use comrade_core::store::ChatSummary;

/// Messages from the same person this close together share one header.
const GROUP_GAP_MS: i64 = 5 * 60 * 1000;

/// A colour, as red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// The palette every prototype uses: dark, like the TUI.
pub mod colors {
    use super::Rgb;

    pub const BACKGROUND: Rgb = Rgb(0x1e, 0x1f, 0x24);
    /// The chat list's background.
    pub const SIDEBAR: Rgb = Rgb(0x26, 0x27, 0x2e);
    /// The selected chat, and the compose box.
    pub const SELECTED: Rgb = Rgb(0x34, 0x36, 0x40);
    pub const TEXT: Rgb = Rgb(0xe4, 0xe4, 0xe7);
    pub const DIM: Rgb = Rgb(0x8b, 0x8d, 0x98);
    pub const ACCENT: Rgb = Rgb(0x5e, 0xc8, 0xd8);
    pub const LINK: Rgb = Rgb(0x7a, 0xa2, 0xf7);
    pub const CODE: Rgb = Rgb(0xe0, 0xc0, 0x7a);
    pub const CODE_BACKGROUND: Rgb = Rgb(0x2b, 0x2c, 0x33);
    /// Text of a mention of you, drawn on [`ACCENT`].
    pub const ON_ACCENT: Rgb = Rgb(0x10, 0x10, 0x14);
    pub const UNREAD: Rgb = Rgb(0xf7, 0x76, 0x8e);
    /// Sender names, picked by a hash of the sender.
    pub const NAMES: [Rgb; 6] = [
        Rgb(0x9e, 0xce, 0x6a),
        Rgb(0xe0, 0xaf, 0x68),
        Rgb(0xbb, 0x9a, 0xf7),
        Rgb(0x7d, 0xcf, 0xff),
        Rgb(0xf7, 0x76, 0x8e),
        Rgb(0x73, 0xda, 0xca),
    ];
}

/// One row of the chat list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatItem {
    pub id: String,
    pub title: String,
    /// "Robin: see you then"
    pub preview: String,
    /// "14:02" today, "Mon 3 Dec" before.
    pub time: String,
    /// "3", "@3" when one mentions you, "•" for "some"; empty when read.
    pub unread: String,
    pub group: bool,
}

pub fn chat_items(chats: &[ChatSummary]) -> Vec<ChatItem> {
    let today = crate::local(comrade_core::timestamp::now_ms()).date();
    chats
        .iter()
        .map(|c| {
            let unread = match (c.unread, c.unread_more, c.mentioned) {
                (0, false, _) => String::new(),
                (0, true, _) => "•".into(),
                (n, _, true) => format!("@{n}"),
                (n, _, false) => n.to_string(),
            };
            let time = c.last_message_at.map_or_else(String::new, |ms| {
                let at = crate::local(ms);
                if at.date() == today {
                    clock(ms)
                } else {
                    at.format(time::macros::format_description!(
                        "[weekday repr:short] [day padding:none] [month repr:short]"
                    ))
                    .unwrap_or_default()
                }
            });
            ChatItem {
                id: c.id.clone(),
                title: c.title.clone(),
                preview: c.preview.clone().unwrap_or_default(),
                time,
                unread,
                group: matches!(c.chat_type, ChatType::Group | ChatType::Meeting),
            }
        })
        .collect()
}

/// One message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageItem {
    pub id: String,
    /// The sender and time, on the first of a run of messages from one
    /// person.
    pub header: Option<Header>,
    /// The text, one paragraph per line as Teams wrote it; the toolkit wraps
    /// them. An empty paragraph is a blank line.
    pub paragraphs: Vec<Vec<Piece>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// A name, or "You".
    pub name: String,
    /// "14:02"
    pub time: String,
    pub color: Rgb,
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
    /// Monospace, in [`colors::CODE`].
    pub code: bool,
    /// In [`colors::LINK`], underlined; opens this address.
    pub link: Option<String>,
    /// `@Name`, bold in [`colors::ACCENT`].
    pub mention: bool,
    /// A mention of you: bold, [`colors::ON_ACCENT`] on [`colors::ACCENT`].
    pub mention_you: bool,
    /// In [`colors::DIM`]: placeholders, "(edited)", a link's site.
    pub dim: bool,
}

/// The messages to draw, oldest first.
pub fn message_items(messages: &[Message]) -> Vec<MessageItem> {
    let mut items = Vec::with_capacity(messages.len());
    let mut previous: Option<&Message> = None;
    for m in messages {
        let row = &m.row;
        let continues = previous.is_some_and(|p| {
            same_sender(&p.row.sender, &row.sender)
                && row.created_at - p.row.created_at < GROUP_GAP_MS
                && crate::local(p.row.created_at).date() == crate::local(row.created_at).date()
        });
        let header = (!continues).then(|| Header {
            name: if m.mine {
                "You".into()
            } else if row.sender == Sender::System {
                String::new()
            } else {
                row.sender.name().unwrap_or("Unknown").to_owned()
            },
            time: clock(row.created_at),
            color: name_color(&row.sender),
        });
        let mut paragraphs: Vec<Vec<Piece>> = Vec::new();
        let dim = |text: &str, italic| Piece {
            text: text.to_owned(),
            style: Style {
                dim: true,
                italic,
                ..Style::default()
            },
        };
        if row.sender == Sender::System {
            paragraphs.push(vec![dim(
                m.event_text.as_deref().unwrap_or("System event"),
                true,
            )]);
        } else if row.deleted_at.is_some() {
            paragraphs.push(vec![dim("Message deleted", true)]);
        } else {
            for line in html::styled_lines(&row.body_html, 100_000, &m.mentions_you) {
                paragraphs.push(
                    line.into_iter()
                        .map(|run| Piece {
                            text: run.text,
                            style: style(&run.style),
                        })
                        .collect(),
                );
            }
            for attachment in &row.attachments {
                if let Some(placeholder) = attachment.placeholder() {
                    let mut piece = dim(&placeholder, false);
                    piece.style.link = attachment.url.clone();
                    paragraphs.push(vec![piece]);
                }
            }
            if row.edited_at.is_some() {
                let edited = dim(" (edited)", false);
                match paragraphs.last_mut() {
                    Some(last) => last.push(edited),
                    None => paragraphs.push(vec![edited]),
                }
            }
        }
        items.push(MessageItem {
            id: row.id.clone(),
            header,
            paragraphs,
        });
        previous = Some(m);
    }
    items
}

fn style(s: &html::RunStyle) -> Style {
    Style {
        bold: s.bold,
        italic: s.italic || s.image,
        strike: s.strike,
        code: s.code || s.pre,
        link: s.link.clone(),
        mention: s.mention,
        mention_you: s.mention_of_you,
        dim: s.image || s.site,
    }
}

fn clock(ms: i64) -> String {
    crate::local(ms)
        .format(time::macros::format_description!("[hour]:[minute]"))
        .unwrap_or_default()
}

fn same_sender(a: &Sender, b: &Sender) -> bool {
    a.kind() == b.kind() && a.id().is_some() && a.id() == b.id()
}

fn name_color(sender: &Sender) -> Rgb {
    let key = sender.id().or(sender.name()).unwrap_or("");
    let hash = key
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    colors::NAMES[hash as usize % colors::NAMES.len()]
}
