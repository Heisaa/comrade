//! Bringing the cache up to date: the catch-up sync, the per-chat fetch
//! that runs after a notification, older pages, and read markers.

use serde::Serialize;

use crate::api::{Person, Picture};
use crate::graph::Graph;
use crate::graph::models::{
    NewBody, NewHostedContent, NewMention, NewMentioned, NewMentionedUser, NewMessage,
};
use crate::graph::urls::MAX_PAGE;
use crate::store::{self, ChatRow, MemberRow, MessageRow, Store};
use crate::{Error, Result, timestamp};

/// Most pages to follow when fetching one chat's changes.
const MAX_PAGES: usize = 5;

/// First step of a catch-up sync: fetch the newest page of chats, store
/// them with your read markers, and return the chats whose messages need
/// fetching (new chats, and chats whose newest message is newer than the
/// cache's).
pub async fn list_chats(graph: &Graph, store: &Store) -> Result<Vec<String>> {
    let page = graph.chats_page(None).await?;
    let mut rows = Vec::with_capacity(page.value.len());
    let mut tenant = None;
    for chat in &page.value {
        match ChatRow::from_graph(chat) {
            Ok(row) => {
                let hidden = chat
                    .viewpoint
                    .as_ref()
                    .and_then(|v| v.is_hidden)
                    .unwrap_or(false);
                rows.push((row, hidden));
            }
            Err(e) => tracing::warn!(chat = chat.id, "skipping a chat: {e}"),
        }
        tenant = tenant.or(chat.tenant_id.clone());
    }
    store
        .call(move |c| {
            if let Some(tenant) = tenant {
                store::kv_set(c, "tenant", &tenant)?;
            }
            let mut stale = Vec::new();
            for (row, hidden) in rows {
                // Chats you hid stay out until they get a new message.
                if hidden && !store::chat_exists(c, &row.id)? {
                    continue;
                }
                // Compare with the cache's newest message rather than the
                // stored preview time, so a failed fetch is tried again.
                let newest = store::newest_message_at(c, &row.id)?;
                let needs_fetch = match (row.last_message_at, newest) {
                    (Some(last), Some(newest)) => last > newest,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                store::upsert_chat(c, &row)?;
                if needs_fetch {
                    stale.push(row.id);
                }
            }
            Ok(stale)
        })
        .await
}

/// What one fetch of a chat found.
#[derive(Debug, Default)]
pub struct ChatChanges {
    /// New, edited or deleted messages, oldest first. Reactions count as
    /// changes too.
    pub changed: Vec<MessageRow>,
    /// The messages posted since the previous fetch, oldest first. On a
    /// chat's first fetch, only those from the last few minutes.
    pub new: Vec<MessageRow>,
}

/// On a chat's first fetch, messages this recent count as new (someone
/// just started the chat).
const NEW_CHAT_WINDOW_MS: i64 = 5 * 60 * 1000;

/// Fetch what changed in a chat since the cache last saw it and store it.
/// A chat the cache doesn't know yet is fetched first, and members are
/// fetched when none are cached.
pub async fn fetch_chat_changes(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
) -> Result<ChatChanges> {
    let id = chat_id.to_owned();
    let (known, cursor, refetch, has_members) = store
        .call(move |c| {
            Ok((
                store::chat_exists(c, &id)?,
                store::chat_cursor(c, &id)?,
                store::refetch_newest(c, &id)?,
                !store::members(c, &id)?.is_empty(),
            ))
        })
        .await?;
    if !known {
        let chat = ChatRow::from_graph(&graph.chat(chat_id).await?)?;
        store.call(move |c| store::upsert_chat(c, &chat)).await?;
    }
    if !has_members {
        // Only names depend on members, so a failure here isn't fatal.
        match graph.members(chat_id).await {
            Ok(members) => {
                let members: Vec<MemberRow> =
                    members.iter().filter_map(MemberRow::from_graph).collect();
                let id = chat_id.to_owned();
                store
                    .call(move |c| store::set_members(c, &id, &members))
                    .await?;
            }
            Err(e) => tracing::warn!(chat = chat_id, "couldn't fetch the members: {e}"),
        }
    }
    // One millisecond of overlap, in case two edits share the cursor's
    // millisecond; storing a message twice is harmless.
    let mut messages = match cursor {
        Some(cursor) => {
            graph
                .messages_modified_since(chat_id, cursor - 1, MAX_PAGES)
                .await?
        }
        None => graph.messages_newest(chat_id).await?.value,
    };
    // Once after comrade starts keeping more of each message: the newest
    // ones again, to fill that in. Unchanged, they're stored but aren't
    // changes.
    if refetch && cursor.is_some() {
        messages.extend(graph.messages_newest(chat_id).await?.value);
    }
    let mut rows = messages
        .iter()
        .map(|m| MessageRow::from_graph(chat_id, m))
        .collect::<Result<Vec<_>>>()?;
    rows.sort_by_key(|r| (r.created_at, r.id.clone()));
    rows.dedup_by(|a, b| a.id == b.id);
    let changed: Vec<MessageRow> = rows
        .iter()
        .filter(|r| cursor.is_none_or(|c| r.modified_at > c))
        .cloned()
        .collect();
    // The cursor is the newest change already stored, so anything created
    // after it wasn't in the cache: edits and reactions to older messages
    // are changes, not new messages.
    let new_after = cursor.unwrap_or(timestamp::now_ms() - NEW_CHAT_WINDOW_MS);
    let new = changed
        .iter()
        .filter(|r| r.created_at > new_after)
        .cloned()
        .collect();
    let id = chat_id.to_owned();
    store
        .call(move |c| {
            store::upsert_messages(c, &rows)?;
            if refetch {
                store::refetched_newest(c, &id)?;
            }
            Ok(())
        })
        .await?;
    Ok(ChatChanges { changed, new })
}

/// Fetch the page of messages older than the oldest cached one. Returns
/// `true` once the start of the chat is reached.
pub async fn fetch_older(graph: &Graph, store: &Store, chat_id: &str) -> Result<bool> {
    let id = chat_id.to_owned();
    let oldest = store
        .call(move |c| store::oldest_message_at(c, &id))
        .await?;
    let page = match oldest {
        Some(oldest) => graph.messages_before(chat_id, oldest).await?,
        None => graph.messages_newest(chat_id).await?,
    };
    let at_start = page.value.len() < MAX_PAGE as usize && page.next_link.is_none();
    let rows = page
        .value
        .iter()
        .map(|m| MessageRow::from_graph(chat_id, m))
        .collect::<Result<Vec<_>>>()?;
    store
        .call(move |c| store::upsert_messages(c, &rows))
        .await?;
    Ok(at_start)
}

/// The largest image comrade sends with a message: Graph takes at most
/// 4 MB of hosted content.
pub const MAX_PICTURE: usize = 4 * 1024 * 1024;

/// What you wrote as Graph takes it: the text with each `@Name` of
/// `mentions` as a mention, and `pictures` under it.
pub fn new_message(text: &str, mentions: &[Person], pictures: &[Picture]) -> Result<NewMessage> {
    use base64::Engine;
    let names: Vec<&str> = mentions.iter().map(|p| p.name.as_str()).collect();
    let (mut content, who) = crate::html::text_with_mentions(text, &names);
    let mentions = who
        .iter()
        .enumerate()
        .map(|(id, &k)| NewMention {
            id: id as i64,
            mention_text: mentions[k].name.clone(),
            mentioned: NewMentioned {
                user: NewMentionedUser {
                    id: mentions[k].user_id.clone(),
                    display_name: mentions[k].name.clone(),
                    user_identity_type: "aadUser",
                },
            },
        })
        .collect();
    let mut hosted_contents = Vec::with_capacity(pictures.len());
    if !pictures.is_empty() && !text.trim().is_empty() {
        content = format!("<p>{content}</p>");
    } else if text.trim().is_empty() {
        content.clear();
    }
    for (i, picture) in pictures.iter().enumerate() {
        let content_type = picture_type(&picture.bytes)
            .ok_or_else(|| Error::Refused("comrade sends only PNG, JPEG and GIF images".into()))?;
        if picture.bytes.len() > MAX_PICTURE {
            return Err(Error::Refused(format!(
                "the image is {:.1} MB; Teams takes at most 4 MB",
                picture.bytes.len() as f64 / (1024.0 * 1024.0)
            )));
        }
        let id = i + 1;
        content.push_str("<p>");
        content.push_str(&crate::html::hosted_image(id, picture.size));
        content.push_str("</p>");
        hosted_contents.push(NewHostedContent {
            temporary_id: id.to_string(),
            content_bytes: base64::engine::general_purpose::STANDARD.encode(&picture.bytes),
            content_type,
        });
    }
    Ok(NewMessage {
        body: NewBody {
            content_type: "html",
            content,
        },
        mentions,
        hosted_contents,
    })
}

/// The image types Teams shows, from their first bytes.
fn picture_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        _ => None,
    }
}

/// Send a message, quoting the message `quote` names if there is one, and
/// store it so it shows at once (the notification for it arrives a few
/// seconds later).
pub async fn send_message(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
    message: &NewMessage,
    quote: Option<&str>,
) -> Result<()> {
    let sent = graph.send_message(chat_id, message, quote).await?;
    let row = MessageRow::from_graph(chat_id, &sent)?;
    store.call(move |c| store::upsert_messages(c, &[row])).await
}

/// Change the text of one of your messages, keeping what it quotes and
/// the files attached to it, and store the new version.
pub async fn edit_message(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
    message_id: &str,
    mut message: NewMessage,
) -> Result<()> {
    let (chat, id) = (chat_id.to_owned(), message_id.to_owned());
    let old = store
        .call(move |c| store::message(c, &chat, &id))
        .await?
        .ok_or_else(|| Error::Refused("that message isn't cached".into()))?;
    // Teams marks where a quote or file goes with an `<attachment>`; the
    // body has to keep them for them to stay.
    let kept: String = crate::html::attachment_ids(&old.body_html)
        .iter()
        .map(|id| {
            format!(
                "<attachment id=\"{}\"></attachment>",
                id.replace('"', "&quot;")
            )
        })
        .collect();
    message.body.content = kept + &message.body.content;
    graph.edit_message(chat_id, message_id, &message).await?;
    refetch_message(graph, store, chat_id, message_id).await
}

/// Delete one of your messages, or bring it back (`undo`), in Teams and
/// in the cache.
pub async fn delete_message(
    graph: &Graph,
    store: &Store,
    user_id: &str,
    chat_id: &str,
    message_id: &str,
    undo: bool,
) -> Result<()> {
    graph
        .delete_message(user_id, chat_id, message_id, undo)
        .await?;
    if undo {
        return refetch_message(graph, store, chat_id, message_id).await;
    }
    // Teams' own version comes with the change notification.
    let (chat, id) = (chat_id.to_owned(), message_id.to_owned());
    store
        .call(move |c| store::mark_deleted(c, &chat, &id, timestamp::now_ms()))
        .await
}

/// Store a message as Graph has it now.
async fn refetch_message(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
    message_id: &str,
) -> Result<()> {
    let row = MessageRow::from_graph(chat_id, &graph.message(chat_id, message_id).await?)?;
    store.call(move |c| store::upsert_messages(c, &[row])).await
}

/// Start a chat with `people` (and you), and cache it with them as its
/// members. Returns its ID; a one-on-one chat that existed already keeps
/// its own.
pub async fn start_chat(
    graph: &Graph,
    store: &Store,
    me: &str,
    people: &[Person],
    topic: Option<&str>,
) -> Result<String> {
    let mut ids: Vec<&str> = vec![me];
    for person in people {
        if !ids.contains(&person.user_id.as_str()) {
            ids.push(&person.user_id);
        }
    }
    if ids.len() < 2 {
        return Err(Error::Refused("pick someone to chat with".into()));
    }
    let chat = graph.create_chat(&ids, topic).await?;
    let row = ChatRow::from_graph(&chat)?;
    let id = row.id.clone();
    // Its members now, so the chat list names it at once; the people you
    // picked if that fails.
    let members: Vec<MemberRow> = match graph.members(&id).await {
        Ok(members) => members.iter().filter_map(MemberRow::from_graph).collect(),
        Err(e) => {
            tracing::warn!(chat = id, "couldn't fetch a new chat's members: {e}");
            people
                .iter()
                .map(|p| MemberRow {
                    user_id: p.user_id.clone(),
                    display_name: Some(p.name.clone()),
                    email: p.email.clone(),
                })
                .collect()
        }
    };
    store
        .call(move |c| {
            store::upsert_chat(c, &row)?;
            store::set_members(c, &row.id, &members)
        })
        .await?;
    Ok(id)
}

/// People in your organization matching `query`, as Graph finds them, not
/// you.
pub async fn find_people(graph: &Graph, me: &str, query: &str) -> Result<Vec<Person>> {
    Ok(graph
        .find_users(query, FIND_PEOPLE)
        .await?
        .into_iter()
        .filter(|u| u.id != me)
        .filter_map(|u| {
            Some(Person {
                name: u.display_name.filter(|n| !n.trim().is_empty())?,
                email: u.mail.or(u.user_principal_name),
                user_id: u.id,
            })
        })
        .collect())
}

/// People asked of Graph at most per search.
pub const FIND_PEOPLE: u32 = 20;

/// Mark a chat read for you, in Teams and in the cache.
pub async fn mark_read(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
    user_id: &str,
    tenant_id: &str,
) -> Result<()> {
    let body = ReadMarker {
        user: TeamworkUser {
            id: user_id,
            tenant_id,
        },
        last_message_read_date_time: None,
    };
    graph
        .post_no_content(&graph.urls.mark_read(chat_id), &body)
        .await?;
    let id = chat_id.to_owned();
    let now = timestamp::now_ms();
    store.call(move |c| store::set_last_read(c, &id, now)).await
}

/// Add your reaction to a message in Teams, or take it away.
pub async fn react(
    graph: &Graph,
    chat_id: &str,
    message_id: &str,
    emoji: &str,
    on: bool,
) -> Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Reaction<'a> {
        reaction_type: &'a str,
    }
    let url = graph.urls.reaction(chat_id, message_id, on);
    let result = graph
        .post_no_content(
            &url,
            &Reaction {
                reaction_type: emoji,
            },
        )
        .await;
    match (result, store::reaction_name(emoji)) {
        // One an old client made may be known by its name ("like").
        (Err(_), Some(name)) if !on => {
            graph
                .post_no_content(
                    &url,
                    &Reaction {
                        reaction_type: name,
                    },
                )
                .await
        }
        (result, _) => result,
    }
}

/// Mark a chat unread for you, in Teams and in the cache: its newest
/// message from someone else becomes unread, as in the official clients.
pub async fn mark_unread(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
    user_id: &str,
    tenant_id: &str,
) -> Result<()> {
    let (id, me) = (chat_id.to_owned(), user_id.to_owned());
    let at = store
        .call(move |c| store::unread_marker(c, &id, &me))
        .await?;
    // Without a time, Teams marks the last message unread.
    let body = ReadMarker {
        user: TeamworkUser {
            id: user_id,
            tenant_id,
        },
        last_message_read_date_time: at.map(timestamp::format_ms),
    };
    graph
        .post_no_content(&graph.urls.mark_unread(chat_id), &body)
        .await?;
    let Some(at) = at else { return Ok(()) };
    let id = chat_id.to_owned();
    store
        .call(move |c| store::set_last_read_back(c, &id, at))
        .await
}

/// Body of `markChatReadForUser` and `markChatUnreadForUser`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadMarker<'a> {
    user: TeamworkUser<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_message_read_date_time: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TeamworkUser<'a> {
    id: &'a str,
    tenant_id: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer, test_graph};

    const CHAT: &str = "19:561082c0f3f847a58069deb8eb300807@thread.v2";

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn messages_with_mentions_and_pictures() {
        let robin = Person {
            user_id: "u-robin".into(),
            name: "Robin Kline".into(),
            email: None,
        };
        let png = Picture {
            bytes: b"\x89PNG\r\n\x1a\nrest".to_vec(),
            size: Some((1000, 200)),
        };
        let message = new_message(
            "look @Robin Kline",
            std::slice::from_ref(&robin),
            std::slice::from_ref(&png),
        )
        .unwrap();
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "body": {"contentType": "html", "content":
                    "<p>look <at id=\"0\">Robin Kline</at></p>\
                     <p><img src=\"../hostedContents/1/$value\" width=\"500\" height=\"100\" alt=\"image\"></p>"},
                "mentions": [{"id": 0, "mentionText": "Robin Kline", "mentioned": {"user":
                    {"id": "u-robin", "displayName": "Robin Kline", "userIdentityType": "aadUser"}}}],
                "hostedContents": [{"@microsoft.graph.temporaryId": "1",
                    "contentBytes": "iVBORw0KGgpyZXN0", "contentType": "image/png"}],
            })
        );
        // A picture alone; text alone keeps its old form.
        let alone = new_message("  ", &[], std::slice::from_ref(&png)).unwrap();
        assert!(
            alone.body.content.starts_with("<p><img"),
            "{}",
            alone.body.content
        );
        let text = new_message("a\nb", &[robin], &[]).unwrap();
        assert_eq!(text.body.content, "a<br>b");
        assert!(text.mentions.is_empty());
        assert!(
            serde_json::to_value(&text)
                .unwrap()
                .get("hostedContents")
                .is_none()
        );
        // What Teams won't take.
        let webp = Picture {
            bytes: b"RIFF0000WEBPVP8 ".to_vec(),
            size: None,
        };
        assert!(new_message("", &[], &[webp]).is_err());
        let huge = Picture {
            bytes: [png.bytes.clone(), vec![0; MAX_PICTURE]].concat(),
            size: None,
        };
        let err = new_message("", &[], &[huge]).unwrap_err().to_string();
        assert!(err.contains("at most 4 MB"), "{err}");
    }

    #[tokio::test]
    async fn new_chat_then_changes_since_cursor() {
        let (chats, members, messages) = (
            fixture("chats.json"),
            fixture("members.json"),
            fixture("messages.json"),
        );
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path).decode_utf8().unwrap().into_owned();
            if path.starts_with(&format!("/v1.0/chats/{CHAT}?")) {
                // The group chat from the chats fixture.
                let page: serde_json::Value = serde_json::from_str(&chats).unwrap();
                Reply::json(200, &page["value"][1].to_string())
            } else if path == format!("/v1.0/chats/{CHAT}/members") {
                Reply::json(200, &members)
            } else if path.contains("lastModifiedDateTime gt 2021-03-01T17:05:01.999Z") {
                Reply::json(
                    200,
                    r#"{"value":[{"id":"1614620000000","messageType":"message","createdDateTime":"2021-03-01T17:33:20Z","lastModifiedDateTime":"2021-03-01T17:33:20Z","from":{"user":{"id":"u2","displayName":"Robin Kline"}},"body":{"contentType":"html","content":"<p>new one</p>"}},
                                  {"id":"1614618259349","messageType":"message","createdDateTime":"2021-03-01T17:04:19.349Z","lastModifiedDateTime":"2021-03-01T17:05:02Z","from":{"user":{"id":"u2","displayName":"Robin Kline"}},"body":{"contentType":"html","content":"<p>unchanged</p>"}}]}"#,
                )
            } else if path.contains("lastModifiedDateTime gt 2021-03-01T17:33:19.999Z") {
                Reply::json(200, r#"{"value":[]}"#)
            } else if path.starts_with(&format!("/v1.0/chats/{CHAT}/messages?$top=50&$orderby=createdDateTime desc")) {
                Reply::json(200, &messages)
            } else {
                panic!("unexpected {path}")
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();

        // First sight: chat, members and the newest page.
        let first = fetch_chat_changes(&graph, &store, CHAT)
            .await
            .unwrap()
            .changed;
        assert_eq!(first.len(), 5);
        assert!(
            first.windows(2).all(|w| w[0].created_at <= w[1].created_at),
            "oldest first"
        );
        let (topic, names, cursor) = store
            .call(|c| {
                let chat = store::chats(c)?.remove(0);
                let names: Vec<_> = store::members(c, CHAT)?
                    .into_iter()
                    .filter_map(|m| m.display_name)
                    .collect();
                Ok((chat.topic, names, store::chat_cursor(c, CHAT)?))
            })
            .await
            .unwrap();
        assert_eq!(topic.as_deref(), Some("Release planning"));
        assert_eq!(names, ["Megan Bowen", "Robin Kline"]);
        assert_eq!(cursor, Some(1_614_618_302_000));

        // After a notification: only what changed since the cursor.
        let second = fetch_chat_changes(&graph, &store, CHAT).await.unwrap();
        assert_eq!(second.new.len(), 1, "posted after the cursor");
        let second = second.changed;
        let ids: Vec<_> = second.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["1614620000000"]);
        let chat_requests = server
            .requests()
            .iter()
            .filter(|r| r.path.contains("/members"))
            .count();
        assert_eq!(chat_requests, 1, "members fetched once");

        // Cached before comrade kept reactions: the newest messages once
        // more, stored though they haven't changed.
        store
            .call(|c| {
                c.execute("UPDATE chats SET refetch_newest = 1", [])?;
                c.execute("UPDATE messages SET reactions = NULL", [])?;
                Ok(())
            })
            .await
            .unwrap();
        let newest = |server: &TestServer| {
            server
                .requests()
                .iter()
                .filter(|r| r.path.contains("orderby=createdDateTime%20desc"))
                .count()
        };
        let before = newest(&server);
        let third = fetch_chat_changes(&graph, &store, CHAT).await.unwrap();
        assert!(
            third.new.is_empty() && third.changed.is_empty(),
            "{third:?}"
        );
        assert_eq!(newest(&server), before + 1);
        let (refetch, reactions) = store
            .call(|c| {
                let reactions = store::message(c, CHAT, "1614618259349")?.unwrap().reactions;
                Ok((store::refetch_newest(c, CHAT)?, reactions.len()))
            })
            .await
            .unwrap();
        assert_eq!((refetch, reactions), (false, 3));
        fetch_chat_changes(&graph, &store, CHAT).await.unwrap();
        assert_eq!(newest(&server), before + 1, "only once");
    }
}
