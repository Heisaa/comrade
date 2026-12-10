//! Every Graph URL comrade calls, built in one place and unit-tested.
//!
//! Graph applies a message `$filter` only when `$orderby` sorts by the same
//! property; otherwise it silently ignores the filter. The tests check that.

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

use crate::timestamp::format_ms;

pub const GRAPH_V1: &str = "https://graph.microsoft.com/v1.0";

/// Largest page Graph serves for chats and messages.
pub const MAX_PAGE: u32 = 50;

/// Characters to escape in a path segment. Chat IDs keep their `:` and `@`,
/// as in Microsoft's own examples.
const SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Characters to escape in a query value. Spaces become `%20`, not `+`.
const QUERY_VALUE: &AsciiSet = &SEGMENT
    .remove(b'/')
    .add(b'&')
    .add(b'+')
    .add(b'=')
    .add(b'\'');

#[derive(Debug, Clone)]
pub struct Urls {
    base: String,
}

impl Default for Urls {
    fn default() -> Self {
        Self::new(GRAPH_V1)
    }
}

impl Urls {
    /// `base` is `https://graph.microsoft.com/v1.0` except in tests.
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
        }
    }

    /// An image in a message (`…/hostedContents/{id}/$value`) on this
    /// Graph: the only URLs comrade sends your token to outside its own
    /// calls, so the scheme, host and port have to match exactly.
    pub fn is_hosted_content(&self, url: &str) -> bool {
        let (Ok(base), Ok(url)) = (url::Url::parse(&self.base), url::Url::parse(url)) else {
            return false;
        };
        url.origin() == base.origin()
            && url.query().is_none()
            && url.path().contains("/hostedContents/")
            && url.path().ends_with("/$value")
            && !url.path().contains("/../")
    }

    pub fn me(&self) -> String {
        format!("{}/me", self.base)
    }

    /// Your chats, most recent message first, with each chat's last message
    /// preview and your read marker.
    pub fn chats(&self, top: u32) -> String {
        self.with_query(
            "/me/chats",
            &[
                ("$expand", "lastMessagePreview"),
                ("$orderby", "lastMessagePreview/createdDateTime desc"),
                ("$top", &top.min(MAX_PAGE).to_string()),
            ],
        )
    }

    /// One chat, for a chat ID first seen in a notification.
    pub fn chat(&self, chat_id: &str) -> String {
        self.with_query(
            &format!("/chats/{}", segment(chat_id)),
            &[("$expand", "lastMessagePreview")],
        )
    }

    /// Members of a chat. `$expand=members` on the chat caps at 25.
    pub fn members(&self, chat_id: &str) -> String {
        format!("{}/chats/{}/members", self.base, segment(chat_id))
    }

    /// The newest page of a chat's messages.
    pub fn messages_newest(&self, chat_id: &str, top: u32) -> String {
        self.with_query(
            &messages_path(chat_id),
            &[
                ("$top", &top.min(MAX_PAGE).to_string()),
                ("$orderby", "createdDateTime desc"),
            ],
        )
    }

    /// Scroll-back: the page of messages created before `before_ms`.
    pub fn messages_before(&self, chat_id: &str, before_ms: i64, top: u32) -> String {
        self.with_query(
            &messages_path(chat_id),
            &[
                ("$top", &top.min(MAX_PAGE).to_string()),
                ("$orderby", "createdDateTime desc"),
                (
                    "$filter",
                    &format!("createdDateTime lt {}", format_ms(before_ms)),
                ),
            ],
        )
    }

    /// Messages created, edited or deleted after `since_ms`.
    pub fn messages_modified_since(&self, chat_id: &str, since_ms: i64, top: u32) -> String {
        self.with_query(
            &messages_path(chat_id),
            &[
                ("$top", &top.min(MAX_PAGE).to_string()),
                ("$orderby", "lastModifiedDateTime desc"),
                (
                    "$filter",
                    &format!("lastModifiedDateTime gt {}", format_ms(since_ms)),
                ),
            ],
        )
    }

    pub fn send_message(&self, chat_id: &str) -> String {
        format!("{}{}", self.base, messages_path(chat_id))
    }

    pub fn reply_with_quote(&self, chat_id: &str) -> String {
        format!("{}{}/replyWithQuote", self.base, messages_path(chat_id))
    }

    /// Add your reaction to a message (`setReaction`), or take it away
    /// (`unsetReaction`).
    pub fn reaction(&self, chat_id: &str, message_id: &str, on: bool) -> String {
        let action = if on { "setReaction" } else { "unsetReaction" };
        format!(
            "{}{}/{}/{action}",
            self.base,
            messages_path(chat_id),
            segment(message_id)
        )
    }

    /// One message: to fetch it, or to edit it (`PATCH`).
    pub fn message(&self, chat_id: &str, message_id: &str) -> String {
        format!(
            "{}{}/{}",
            self.base,
            messages_path(chat_id),
            segment(message_id)
        )
    }

    /// Delete one of your messages (`softDelete`), or bring it back
    /// (`undoSoftDelete`). Only under `/users/{id}`, unlike the rest.
    pub fn delete_message(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        undo: bool,
    ) -> String {
        let action = if undo { "undoSoftDelete" } else { "softDelete" };
        format!(
            "{}/users/{}/chats/{}/messages/{}/{action}",
            self.base,
            segment(user_id),
            segment(chat_id),
            segment(message_id)
        )
    }

    /// Start a chat.
    pub fn create_chat(&self) -> String {
        format!("{}/chats", self.base)
    }

    /// People in your organization whose name starts with each word of
    /// `query` (or whose address starts with it, for one word). Needs
    /// `ConsistencyLevel: eventual`.
    pub fn find_users(&self, query: &str, top: u32) -> String {
        // Quotes and backslashes would end the search term early.
        let words: Vec<String> = query
            .split_whitespace()
            .map(|w| w.replace(['"', '\\'], ""))
            .filter(|w| !w.is_empty())
            .collect();
        let search = match words.as_slice() {
            [one] => format!("\"displayName:{one}\" OR \"mail:{one}\""),
            words => words
                .iter()
                .map(|w| format!("\"displayName:{w}\""))
                .collect::<Vec<_>>()
                .join(" AND "),
        };
        self.with_query(
            "/users",
            &[
                ("$search", &search),
                ("$select", "id,displayName,mail,userPrincipalName"),
                ("$top", &top.to_string()),
            ],
        )
    }

    /// Your presence: `setPresence`, `clearPresence`,
    /// `setUserPreferredPresence` or `clearUserPreferredPresence`.
    pub fn presence(&self, user_id: &str, action: &str) -> String {
        format!("{}/users/{}/presence/{action}", self.base, segment(user_id))
    }

    pub fn mark_read(&self, chat_id: &str) -> String {
        format!(
            "{}/chats/{}/markChatReadForUser",
            self.base,
            segment(chat_id)
        )
    }

    pub fn mark_unread(&self, chat_id: &str) -> String {
        format!(
            "{}/chats/{}/markChatUnreadForUser",
            self.base,
            segment(chat_id)
        )
    }

    pub fn subscriptions(&self) -> String {
        format!("{}/subscriptions", self.base)
    }

    pub fn subscription(&self, id: &str) -> String {
        format!("{}/subscriptions/{}", self.base, segment(id))
    }

    fn with_query(&self, path: &str, pairs: &[(&str, &str)]) -> String {
        let mut url = format!("{}{}", self.base, path);
        for (i, (key, value)) in pairs.iter().enumerate() {
            url.push(if i == 0 { '?' } else { '&' });
            url.push_str(key);
            url.push('=');
            url.extend(utf8_percent_encode(value, QUERY_VALUE));
        }
        url
    }
}

fn segment(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

fn messages_path(chat_id: &str) -> String {
    format!("/chats/{}/messages", segment(chat_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "19:8b081ef6-4792-4def-b2c9-c363a1bf41d5_5031bb31-22c0-4f6f-9f73-91d34ab2b32d@unq.gbl.spaces";
    const B: &str = "https://graph.microsoft.com/v1.0";

    fn urls() -> Urls {
        Urls::default()
    }

    #[test]
    fn hosted_contents_only_on_graph() {
        let u = urls();
        let image = format!("{B}/chats/{CHAT}/messages/1615971548136/hostedContents/aWQ9/$value");
        assert!(u.is_hosted_content(&image));
        assert!(u.is_hosted_content(&image.replace("graph.microsoft.com", "GRAPH.microsoft.com")));
        for not in [
            image.replace("https://", "http://"),
            image.replace("graph.microsoft.com", "graph.microsoft.com.evil.example"),
            image.replace("graph.microsoft.com", "evil.example/graph.microsoft.com"),
            image.replace("graph.microsoft.com", "graph.microsoft.com:8443"),
            image.replace("graph.microsoft.com", "user@evil.example"),
            format!("{image}?x=1"),
            format!("{B}/me"),
            format!("{B}/chats/{CHAT}/messages/1/hostedContents/x/$value/../../../me"),
            "https://us-api.asm.skype.com/v1/objects/0-weu-d1/views/imgo".to_owned(),
            "not a url".to_owned(),
        ] {
            assert!(!u.is_hosted_content(&not), "{not}");
        }
    }

    /// The query parameters of `url`, decoded.
    fn query(url: &str) -> Vec<(String, String)> {
        let q = url.split_once('?').map_or("", |(_, q)| q);
        q.split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (
                    k.to_owned(),
                    percent_encoding::percent_decode_str(v)
                        .decode_utf8()
                        .unwrap()
                        .into_owned(),
                )
            })
            .collect()
    }

    fn param(url: &str, key: &str) -> Option<String> {
        query(url)
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    /// A filter is applied only if `$orderby` sorts by the property it filters on.
    fn assert_filter_matches_orderby(url: &str) {
        let filter = param(url, "$filter").expect("has $filter");
        let orderby = param(url, "$orderby").expect("has $orderby");
        let filter_prop = filter.split(' ').next().unwrap();
        let order_prop = orderby.split(' ').next().unwrap();
        assert_eq!(
            filter_prop, order_prop,
            "Graph would ignore this filter: {url}"
        );
    }

    #[test]
    fn me() {
        assert_eq!(urls().me(), format!("{B}/me"));
    }

    #[test]
    fn chats() {
        assert_eq!(
            urls().chats(50),
            format!(
                "{B}/me/chats?$expand=lastMessagePreview&$orderby=lastMessagePreview/createdDateTime%20desc&$top=50"
            )
        );
        assert_eq!(
            param(&urls().chats(500), "$top").unwrap(),
            "50",
            "Graph's max page is 50"
        );
    }

    #[test]
    fn chat_id_keeps_colon_and_at() {
        assert_eq!(urls().members(CHAT), format!("{B}/chats/{CHAT}/members"));
        assert_eq!(
            urls().chat(CHAT),
            format!("{B}/chats/{CHAT}?$expand=lastMessagePreview")
        );
    }

    #[test]
    fn hostile_ids_cannot_change_the_path_or_query() {
        let url = urls().members("19:x/../../me?$select=id#");
        assert_eq!(
            url,
            format!("{B}/chats/19:x%2F..%2F..%2Fme%3F$select=id%23/members")
        );
    }

    #[test]
    fn messages_newest() {
        let url = urls().messages_newest(CHAT, 50);
        assert_eq!(
            url,
            format!("{B}/chats/{CHAT}/messages?$top=50&$orderby=createdDateTime%20desc")
        );
    }

    #[test]
    fn messages_before() {
        let url = urls().messages_before(CHAT, 1_614_622_792_105, 50);
        assert_eq!(
            url,
            format!(
                "{B}/chats/{CHAT}/messages?$top=50&$orderby=createdDateTime%20desc&$filter=createdDateTime%20lt%202021-03-01T18:19:52.105Z"
            )
        );
        assert_filter_matches_orderby(&url);
    }

    #[test]
    fn messages_modified_since() {
        let url = urls().messages_modified_since(CHAT, 1_614_622_792_000, 50);
        assert_eq!(
            url,
            format!(
                "{B}/chats/{CHAT}/messages?$top=50&$orderby=lastModifiedDateTime%20desc&$filter=lastModifiedDateTime%20gt%202021-03-01T18:19:52.000Z"
            )
        );
        assert_filter_matches_orderby(&url);
    }

    #[test]
    fn actions() {
        assert_eq!(
            urls().send_message(CHAT),
            format!("{B}/chats/{CHAT}/messages")
        );
        assert_eq!(
            urls().mark_read(CHAT),
            format!("{B}/chats/{CHAT}/markChatReadForUser")
        );
        assert_eq!(
            urls().reaction(CHAT, "1615971548136", true),
            format!("{B}/chats/{CHAT}/messages/1615971548136/setReaction")
        );
        assert_eq!(
            urls().reaction(CHAT, "1615971548136", false),
            format!("{B}/chats/{CHAT}/messages/1615971548136/unsetReaction")
        );
        assert_eq!(
            urls().mark_unread(CHAT),
            format!("{B}/chats/{CHAT}/markChatUnreadForUser")
        );
        assert_eq!(urls().subscriptions(), format!("{B}/subscriptions"));
        assert_eq!(
            urls().subscription("7f105c7d-2dc5-4530-97cd-4e7ae6534c07"),
            format!("{B}/subscriptions/7f105c7d-2dc5-4530-97cd-4e7ae6534c07")
        );
    }

    #[test]
    fn your_messages_and_presence() {
        const USER: &str = "48d31887-5fad-4d73-a9f5-3c356e68a038";
        assert_eq!(
            urls().message(CHAT, "1615971548136"),
            format!("{B}/chats/{CHAT}/messages/1615971548136")
        );
        assert_eq!(
            urls().delete_message(USER, CHAT, "1615971548136", false),
            format!("{B}/users/{USER}/chats/{CHAT}/messages/1615971548136/softDelete")
        );
        assert_eq!(
            urls().delete_message(USER, CHAT, "1615971548136", true),
            format!("{B}/users/{USER}/chats/{CHAT}/messages/1615971548136/undoSoftDelete")
        );
        assert_eq!(urls().create_chat(), format!("{B}/chats"));
        assert_eq!(
            urls().presence(USER, "setPresence"),
            format!("{B}/users/{USER}/presence/setPresence")
        );
    }

    #[test]
    fn find_users() {
        let url = urls().find_users("rob", 20);
        assert!(url.starts_with(&format!("{B}/users?$search=")), "{url}");
        assert_eq!(
            param(&url, "$search").unwrap(),
            r#""displayName:rob" OR "mail:rob""#
        );
        assert_eq!(
            param(&urls().find_users("  robin \"kl\\ ", 20), "$search").unwrap(),
            r#""displayName:robin" AND "displayName:kl""#
        );
        assert_eq!(
            param(&url, "$select").unwrap(),
            "id,displayName,mail,userPrincipalName"
        );
        // Nothing typed can add a parameter.
        let url = urls().find_users("a&$top=999", 20);
        assert_eq!(param(&url, "$top").unwrap(), "20");
    }

    #[test]
    fn base_for_tests() {
        assert_eq!(
            Urls::new("http://127.0.0.1:9/v1.0/").me(),
            "http://127.0.0.1:9/v1.0/me"
        );
    }
}
