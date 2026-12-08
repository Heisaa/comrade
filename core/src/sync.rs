//! Bringing the cache up to date. This has the per-chat fetch that runs
//! after a notification; the catch-up sync arrives with the chat view (M2).

use crate::Result;
use crate::graph::Graph;
use crate::store::{self, ChatRow, MemberRow, MessageRow, Store};

/// Most pages to follow when fetching one chat's changes.
const MAX_PAGES: usize = 5;

/// Fetch what changed in a chat since the cache last saw it, store it, and
/// return the messages that are new or changed, oldest first. A chat the
/// cache doesn't know yet is fetched with its members first.
pub async fn fetch_chat_changes(
    graph: &Graph,
    store: &Store,
    chat_id: &str,
) -> Result<Vec<MessageRow>> {
    let id = chat_id.to_owned();
    let (known, cursor) = store
        .call(move |c| Ok((store::chat_exists(c, &id)?, store::chat_cursor(c, &id)?)))
        .await?;
    if !known {
        let chat = ChatRow::from_graph(&graph.chat(chat_id).await?)?;
        let members: Vec<MemberRow> = graph
            .members(chat_id)
            .await?
            .iter()
            .filter_map(MemberRow::from_graph)
            .collect();
        let id = chat_id.to_owned();
        store
            .call(move |c| {
                store::upsert_chat(c, &chat)?;
                store::set_members(c, &id, &members)
            })
            .await?;
    }
    // One millisecond of overlap, in case two edits share the cursor's
    // millisecond; storing a message twice is harmless.
    let messages = match cursor {
        Some(cursor) => {
            graph
                .messages_modified_since(chat_id, cursor - 1, MAX_PAGES)
                .await?
        }
        None => graph.messages_newest(chat_id).await?.value,
    };
    let mut rows = messages
        .iter()
        .map(|m| MessageRow::from_graph(chat_id, m))
        .collect::<Result<Vec<_>>>()?;
    rows.sort_by_key(|r| (r.created_at, r.id.clone()));
    let changed: Vec<MessageRow> = rows
        .iter()
        .filter(|r| cursor.is_none_or(|c| r.modified_at > c))
        .cloned()
        .collect();
    store
        .call(move |c| store::upsert_messages(c, &rows))
        .await?;
    Ok(changed)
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
        let first = fetch_chat_changes(&graph, &store, CHAT).await.unwrap();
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
        let ids: Vec<_> = second.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["1614620000000"]);
        let chat_requests = server
            .requests()
            .iter()
            .filter(|r| r.path.contains("/members"))
            .count();
        assert_eq!(chat_requests, 1, "members fetched once");
    }
}
