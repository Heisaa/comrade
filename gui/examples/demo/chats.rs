//! Generated chats, the same every time: one busy group chat of 1,500
//! messages ("Release planning", the most recent) and 59 smaller ones, with
//! the kinds of text Teams sends: bold, links, mentions (some of you), code
//! blocks, lists, emoji, images and files.

use std::path::Path;

use comrade_core::graph::models::{ChatType, Sender};
use comrade_core::html;
use comrade_core::store::{
    self, AttachmentKind, AttachmentRow, ChatRow, Importance, MemberRow, MentionRow, MessageRow,
    Quote, ReactionRow,
};

/// Your user ID in the demo.
pub const ME: &str = "me";

/// Where an image in the demo's messages lives, on the offline Graph:
/// "screenshot", "photo" or "dance".
pub fn image_url(name: &str) -> String {
    format!(
        "{}/chats/demo/messages/demo/hostedContents/{name}/$value",
        comrade_gui::OFFLINE_GRAPH
    )
}

const PEOPLE: [(&str, &str); 6] = [
    ("u1", "Robin Kline"),
    ("u2", "Megan Bowen"),
    ("u3", "Alex Wilber"),
    ("u4", "Lidia Holloway"),
    ("u5", "Joni Sherman"),
    ("u6", "Diego Siciliani"),
];

const TOPICS: [&str; 6] = [
    "Design review",
    "Platform team",
    "Lunch",
    "Incident 2291",
    "Hiring loop",
    "Book club",
];

/// Make the demo cache at `path`. Returns your user ID.
pub fn fill(path: &Path) -> comrade_core::Result<String> {
    let mut conn = rusqlite::Connection::open(path)?;
    store::prepare(&mut conn)?;
    store::kv_set(&conn, "me", ME)?;
    let now = comrade_core::timestamp::now_ms();
    let mut random = Random(0x5eed);

    for chat in 0..60 {
        let id = format!("19:demo-{chat}@thread.v2");
        let (chat_type, topic, people): (_, Option<&str>, Vec<usize>) = if chat == 0 {
            (ChatType::Group, Some("Release planning"), (0..6).collect())
        } else if chat % 5 == 0 {
            let topic = TOPICS[(chat / 5) % TOPICS.len()];
            (
                ChatType::Group,
                Some(topic),
                vec![chat % 6, (chat + 2) % 6, (chat + 4) % 6],
            )
        } else {
            (ChatType::OneOnOne, None, vec![chat % 6])
        };
        let count = if chat == 0 {
            1500
        } else {
            10 + random.below(70) as usize
        };
        // Chat 0 is the most recent; the others are spread over 60 days.
        let newest = now
            - if chat == 0 {
                60_000
            } else {
                chat as i64 * 3_600_000 * 23
            };

        let mut members: Vec<MemberRow> = people
            .iter()
            .map(|&p| MemberRow {
                user_id: PEOPLE[p].0.into(),
                display_name: Some(PEOPLE[p].1.into()),
                email: None,
            })
            .collect();
        members.push(MemberRow {
            user_id: ME.into(),
            display_name: Some("Sam Taylor".into()),
            email: None,
        });
        store::upsert_chat(
            &conn,
            &ChatRow {
                id: id.clone(),
                chat_type,
                topic: topic.map(str::to_owned),
                last_message_at: Some(newest),
                last_read_at: None,
            },
        )?;
        store::set_members(&mut conn, &id, &members)?;

        let mut messages = Vec::with_capacity(count);
        let mut at = newest;
        let mut sender = 0usize;
        for n in 0..count {
            // Runs of messages from the same person, as in a real chat.
            if random.below(3) != 0 {
                sender = random.below(people.len() as u32 + 1) as usize;
            }
            let from = people.get(sender).map(|&p| PEOPLE[p]);
            // The images just above the newest message, to see at once.
            let kind = (chat == 0 && (1..=3).contains(&n)).then_some(9);
            messages.push(message(&id, n, at, from, kind, &mut random));
            at -= 30_000 + i64::from(random.below(40 * 60_000));
        }
        // Some replies quote a message a little before them; the newest
        // one too, to see at once.
        for n in (0..messages.len().saturating_sub(4)).filter(|n| n % 9 == 0) {
            let (newer, older) = messages.split_at_mut(n + 4);
            quote(&mut newer[n], &older[0]);
        }
        // One of yours near the newest, deleted, to bring back.
        if chat == 0
            && let Some(m) = messages
                .iter_mut()
                .skip(4)
                .take(20)
                .find(|m| m.sender.id() == Some(ME))
        {
            m.deleted_at = Some(m.created_at + 60_000);
            m.modified_at = m.created_at + 60_000;
        }
        // Reactions on every fifth, and now and then an important or
        // urgent one; the newest has both.
        for (n, m) in messages.iter_mut().enumerate() {
            if n % 5 == 0 {
                m.reactions = reactions(n);
            }
            m.importance = match (n, n % 29) {
                (0, _) | (_, 7) => Importance::Urgent,
                (_, 13) => Importance::High,
                _ => Importance::Normal,
            };
        }
        store::upsert_messages(&mut conn, &messages)?;
        // Every seventh chat has a few unread messages; the rest are read.
        let unread = if chat % 7 == 3 {
            1 + random.below(4) as usize
        } else {
            0
        };
        let read_up_to = messages.get(unread).map_or(newest, |m| m.created_at);
        store::set_last_read(&conn, &id, read_up_to)?;
    }
    Ok(ME.into())
}

fn message(
    chat_id: &str,
    n: usize,
    at: i64,
    from: Option<(&str, &str)>,
    kind: Option<u32>,
    random: &mut Random,
) -> MessageRow {
    let mut mentions = Vec::new();
    let mut attachments = Vec::new();
    let drawn = random.below(14);
    let body = match kind.unwrap_or(drawn) {
        0 => "<p>Morning! Did anyone look at last night's build?</p>".to_owned(),
        1 => format!(
            "<p>Yes, <strong>build {n}</strong> is green. The flaky test is <em>still</em> flaky though.</p>"
        ),
        2 => format!(
            r#"<p>See <a href="https://github.com/contoso/app/pull/{n}">the PR</a> for the fix, and https://contoso.atlassian.net/browse/APP-{n} for the background.</p>"#
        ),
        3 => {
            mentions.push(MentionRow {
                id: 0,
                user_id: Some("u1".into()),
                everyone: false,
            });
            r#"<p><at id="0">Robin Kline</at> can you review it before the release?</p>"#.to_owned()
        }
        4 => {
            mentions.push(MentionRow {
                id: 0,
                user_id: Some(ME.into()),
                everyone: false,
            });
            r#"<p><at id="0">Sam Taylor</at>, this one needs your sign-off.</p>"#.to_owned()
        }
        5 => format!(
            "<pre><code>fn main() {{\n    let build = {n};\n    println!(\"build {{build}} is green\");\n}}</code></pre>"
        ),
        6 => "<p>The release notes are mostly done. I still need the migration steps for the \
              database change, the screenshots for the new settings page, and someone to check \
              the wording of the upgrade warning, which last time confused a lot of people who \
              skipped a version.</p>"
            .to_owned(),
        7 => "<p>Three things:</p><p>one, the branch is cut</p><p>two, QA starts Monday</p><p>three, \
              lunch is on me</p>"
            .to_owned(),
        8 => r#"<p>nice <emoji id="smile" alt="😄" title="Smile"></emoji> thanks!</p>"#.to_owned(),
        // As Teams writes them: pasted images with the size they were
        // shown at, and GIFs from the picker. The photo says no size.
        9 => match n % 3 {
            0 => format!(
                r#"<p>Here's the screenshot</p><p><img alt="image" src="{}" width="480" height="300" style="vertical-align:bottom; width:480px; height:300px"></p>"#,
                image_url("screenshot")
            ),
            1 => format!(
                r#"<p>From the offsite</p><p><img alt="image" src="{}"></p>"#,
                image_url("photo")
            ),
            _ => format!(
                r#"<p><img src="{}" width="160" height="160" alt="Celebrate GIF" itemtype="http://schema.skype.com/Giphy"></p>"#,
                image_url("dance")
            ),
        },
        10 => {
            attachments.push(AttachmentRow {
                kind: AttachmentKind::File,
                name: Some(format!("Release {n} checklist.xlsx")),
                url: Some(format!(
                    "https://contoso.sharepoint.com/sites/release/Shared%20Documents/checklist-{n}.xlsx"
                )),
                quote: None,
            });
            "<p>The checklist is attached.</p>".to_owned()
        }
        11 => "<ul><li>first, merge the fix</li><li>then tag it with <code>git tag -s</code></li></ul>".to_owned(),
        12 => "<p>👍</p>".to_owned(),
        _ => format!("<p>ok, see you at {}:30</p>", 9 + n % 8),
    };
    let mut text = html::to_text(&body);
    for placeholder in attachments.iter().filter_map(AttachmentRow::placeholder) {
        text.push('\n');
        text.push_str(&placeholder);
    }
    let sender = match from {
        Some((id, name)) => Sender::User {
            id: Some(id.into()),
            name: Some(name.into()),
        },
        None => Sender::User {
            id: Some(ME.into()),
            name: Some("Sam Taylor".into()),
        },
    };
    MessageRow {
        chat_id: chat_id.into(),
        id: at.to_string(),
        message_type: "message".into(),
        sender,
        created_at: at,
        modified_at: at,
        edited_at: (n % 23 == 5).then_some(at + 60_000),
        deleted_at: None,
        reply_to_id: None,
        body_html: body,
        body_text: text,
        attachments,
        event_detail: None,
        mentions,
        importance: Default::default(),
        reactions: Vec::new(),
    }
}

/// Some people's reactions, yours among them now and then.
fn reactions(n: usize) -> Vec<ReactionRow> {
    let by = |emoji: &str, user: &str| ReactionRow {
        emoji: emoji.into(),
        user_id: Some(user.into()),
    };
    match n % 3 {
        0 => vec![by("👍", PEOPLE[0].0), by("👍", ME), by("🎉", PEOPLE[1].0)],
        1 => vec![by("❤️", PEOPLE[2].0)],
        _ => vec![
            by("😂", PEOPLE[3].0),
            by("😂", PEOPLE[4].0),
            by("😂", PEOPLE[1].0),
        ],
    }
}

/// Make `reply` quote `original`, as Graph keeps a reply.
fn quote(reply: &mut MessageRow, original: &MessageRow) {
    reply.body_html = format!(
        r#"<attachment id="{}"></attachment>{}"#,
        original.id, reply.body_html
    );
    reply.attachments.push(AttachmentRow {
        kind: AttachmentKind::Quote,
        name: None,
        url: None,
        quote: Some(Quote {
            message_id: Some(original.id.clone()),
            sender_id: original.sender.id().map(str::to_owned),
            sender: original.sender.name().map(str::to_owned),
            preview: store::one_line(&original.body_text)
                .chars()
                .take(120)
                .collect(),
        }),
    });
}

/// A small fixed-seed generator, so the demo is the same every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(n.max(1))) as u32
    }
}
