//! Serde types for the parts of Graph comrade reads. No
//! `deny_unknown_fields`: Graph adds properties over time.

use serde::{Deserialize, Serialize};

/// One page of a collection.
#[derive(Debug, Clone, Deserialize)]
pub struct Page<T> {
    #[serde(default = "Vec::new")]
    pub value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    pub next_link: Option<String>,
}

/// `{"error": {"code": …, "message": …}}`
#[derive(Debug, Clone, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ErrorDetail {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
}

/// `GET /me`
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub id: String,
    pub display_name: Option<String>,
    pub mail: Option<String>,
    pub user_principal_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: String,
    pub topic: Option<String>,
    #[serde(default)]
    pub chat_type: ChatType,
    pub created_date_time: Option<String>,
    pub last_updated_date_time: Option<String>,
    pub tenant_id: Option<String>,
    pub web_url: Option<String>,
    /// Your read marker. Microsoft's examples call it both `viewpoint` and
    /// `chatViewpoint`.
    #[serde(alias = "chatViewpoint")]
    pub viewpoint: Option<Viewpoint>,
    pub last_message_preview: Option<LastMessagePreview>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatType {
    OneOnOne,
    Group,
    Meeting,
    #[default]
    #[serde(other)]
    Unknown,
}

impl ChatType {
    pub fn as_str(self) -> &'static str {
        match self {
            ChatType::OneOnOne => "oneOnOne",
            ChatType::Group => "group",
            ChatType::Meeting => "meeting",
            ChatType::Unknown => "unknown",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "oneOnOne" => ChatType::OneOnOne,
            "group" => ChatType::Group,
            "meeting" => ChatType::Meeting,
            _ => ChatType::Unknown,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewpoint {
    pub is_hidden: Option<bool>,
    pub last_message_read_date_time: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastMessagePreview {
    pub id: String,
    pub created_date_time: Option<String>,
    pub is_deleted: Option<bool>,
    pub message_type: Option<String>,
    pub body: Option<ItemBody>,
    pub from: Option<IdentitySet>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: String,
    pub reply_to_id: Option<String>,
    /// `message`, `systemEventMessage`, `chatEvent`, …
    #[serde(default = "default_message_type")]
    pub message_type: String,
    pub created_date_time: String,
    /// Changes with reactions too; `last_edited_date_time` is only edits.
    pub last_modified_date_time: Option<String>,
    pub last_edited_date_time: Option<String>,
    pub deleted_date_time: Option<String>,
    pub chat_id: Option<String>,
    /// Null for system events.
    pub from: Option<IdentitySet>,
    pub body: Option<ItemBody>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub mentions: Vec<Mention>,
    /// `normal`, `high` (Teams' "Important") or `urgent`.
    pub importance: Option<String>,
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    /// What a system event did (members added, chat renamed, call ended).
    /// Kept as raw JSON; there are many event types.
    pub event_detail: Option<serde_json::Value>,
}

fn default_message_type() -> String {
    "message".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemBody {
    /// `html` or `text`.
    #[serde(default)]
    pub content_type: String,
    pub content: Option<String>,
}

impl ItemBody {
    pub fn is_html(&self) -> bool {
        self.content_type.eq_ignore_ascii_case("html")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct IdentitySet {
    pub user: Option<Identity>,
    pub application: Option<Identity>,
    pub device: Option<Identity>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub id: Option<String>,
    pub display_name: Option<String>,
}

/// Who sent a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Sender {
    User {
        id: Option<String>,
        name: Option<String>,
    },
    Application {
        id: Option<String>,
        name: Option<String>,
    },
    /// System events: member added, chat renamed, call ended, …
    System,
}

impl Sender {
    pub fn from_identity_set(from: Option<&IdentitySet>) -> Self {
        let Some(from) = from else {
            return Sender::System;
        };
        if let Some(u) = &from.user {
            Sender::User {
                id: u.id.clone(),
                name: u.display_name.clone(),
            }
        } else if let Some(a) = &from.application {
            Sender::Application {
                id: a.id.clone(),
                name: a.display_name.clone(),
            }
        } else {
            Sender::System
        }
    }

    /// `user`, `application` or `None`, as stored in `messages.from_kind`.
    pub fn kind(&self) -> Option<&'static str> {
        match self {
            Sender::User { .. } => Some("user"),
            Sender::Application { .. } => Some("application"),
            Sender::System => None,
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Sender::User { id, .. } | Sender::Application { id, .. } => id.as_deref(),
            Sender::System => None,
        }
    }

    pub fn name(&self) -> Option<&str> {
        match self {
            Sender::User { name, .. } | Sender::Application { name, .. } => name.as_deref(),
            Sender::System => None,
        }
    }
}

impl ChatMessage {
    pub fn sender(&self) -> Sender {
        Sender::from_identity_set(self.from.as_ref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: Option<String>,
    /// `reference` for files, `application/vnd.microsoft.card.*` for cards,
    /// `messageReference` for a quoted reply.
    pub content_type: Option<String>,
    pub content_url: Option<String>,
    pub name: Option<String>,
    /// A quote's JSON, in a string: the quoted message's id, sender and
    /// text in short. Cards keep theirs here too.
    pub content: Option<serde_json::Value>,
}

/// Someone's reaction to a message.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reaction {
    /// An emoji; `like`, `heart`, `laugh`, `surprised`, `sad` or `angry`
    /// from older clients; `custom` for one of an organization's own.
    pub reaction_type: String,
    /// The reaction's name, which a custom one needs.
    pub display_name: Option<String>,
    /// Who reacted; Graph often leaves out their name.
    pub user: Option<IdentitySet>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mention {
    /// The `id` of its `<at>` tag in the body.
    pub id: i64,
    pub mention_text: Option<String>,
    pub mentioned: Option<MentionedIdentitySet>,
}

/// Who a mention is of: a person, an app, or the whole chat (`@everyone`
/// is a mention of the conversation).
#[derive(Debug, Clone, Deserialize)]
pub struct MentionedIdentitySet {
    pub user: Option<Identity>,
    pub application: Option<Identity>,
    pub conversation: Option<Identity>,
}

/// `GET /chats/{id}/members`
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMember {
    pub id: String,
    pub display_name: Option<String>,
    /// Set for `#microsoft.graph.aadUserConversationMember`.
    pub user_id: Option<String>,
    pub email: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// `GET /users`: what `User.ReadBasic.All` may read of someone.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub display_name: Option<String>,
    pub mail: Option<String>,
    pub user_principal_name: Option<String>,
}

// ------------------------------------------------------------ sent

/// A message to send, or the new version of one to edit.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMessage {
    pub body: NewBody,
    /// Sent even when empty, so an edit that takes a mention out clears
    /// it.
    pub mentions: Vec<NewMention>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosted_contents: Vec<NewHostedContent>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewBody {
    /// Always `html`.
    pub content_type: &'static str,
    pub content: String,
}

/// Who an `<at id="…">` in the body mentions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMention {
    pub id: i64,
    pub mention_text: String,
    pub mentioned: NewMentioned,
}

#[derive(Debug, Clone, Serialize)]
pub struct NewMentioned {
    pub user: NewMentionedUser,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMentionedUser {
    pub id: String,
    pub display_name: String,
    /// Always `aadUser`.
    pub user_identity_type: &'static str,
}

/// An image sent with a message: the body's
/// `<img src="../hostedContents/{temporary_id}/$value">`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewHostedContent {
    #[serde(rename = "@microsoft.graph.temporaryId")]
    pub temporary_id: String,
    /// Base64.
    pub content_bytes: String,
    pub content_type: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    #[test]
    fn me() {
        let me: Me = serde_json::from_str(&fixture("me.json")).unwrap();
        assert_eq!(me.id, "48d31887-5fad-4d73-a9f5-3c356e68a038");
        assert_eq!(me.display_name.as_deref(), Some("Megan Bowen"));
    }

    #[test]
    fn chats_page() {
        let page: Page<Chat> = serde_json::from_str(&fixture("chats.json")).unwrap();
        assert_eq!(page.value.len(), 4);
        assert!(page.next_link.as_deref().unwrap().contains("$skiptoken="));

        let one = &page.value[0];
        assert_eq!(one.chat_type, ChatType::OneOnOne);
        assert!(one.topic.is_none());
        let vp = one.viewpoint.as_ref().expect("viewpoint");
        assert_eq!(
            vp.last_message_read_date_time.as_deref(),
            Some("2021-03-01T18:19:52.105Z")
        );
        let preview = one.last_message_preview.as_ref().unwrap();
        assert_eq!(
            preview.created_date_time.as_deref(),
            Some("2021-03-01T18:20:12Z")
        );

        let group = &page.value[1];
        assert_eq!(group.chat_type, ChatType::Group);
        assert_eq!(group.topic.as_deref(), Some("Release planning"));
        // Spelled chatViewpoint in this chat.
        assert!(group.viewpoint.is_some(), "chatViewpoint alias");

        // A chat with no messages yet, and a chat type Graph added later.
        assert!(page.value[2].last_message_preview.is_none());
        assert_eq!(page.value[3].chat_type, ChatType::Unknown);
    }

    #[test]
    fn messages_page() {
        let page: Page<ChatMessage> = serde_json::from_str(&fixture("messages.json")).unwrap();
        let m = &page.value;
        assert_eq!(m.len(), 5);

        assert_eq!(
            m[0].sender(),
            Sender::User {
                id: Some("8ea0e38b-efb3-4757-924a-5f94061cf8c2".into()),
                name: Some("Robin Kline".into()),
            }
        );
        assert!(m[0].body.as_ref().unwrap().is_html());
        assert_eq!(m[0].mentions.len(), 1);
        let mentioned = m[0].mentions[0].mentioned.as_ref().unwrap();
        assert_eq!(
            mentioned.user.as_ref().unwrap().id.as_deref(),
            Some("48d31887-5fad-4d73-a9f5-3c356e68a038")
        );
        assert!(mentioned.conversation.is_none());

        // System event: `from` is null.
        assert_eq!(m[1].message_type, "systemEventMessage");
        assert_eq!(m[1].sender(), Sender::System);
        assert_eq!(m[1].sender().kind(), None);

        // Bot.
        assert_eq!(m[2].sender().kind(), Some("application"));
        assert_eq!(m[2].sender().name(), Some("Workflows"));
        assert!(
            m[2].attachments[0]
                .content_type
                .as_deref()
                .unwrap()
                .starts_with("application/vnd.microsoft.card")
        );

        // Deleted.
        assert!(m[3].deleted_date_time.is_some());

        // File attachment, plain-text body.
        assert_eq!(m[4].attachments[0].name.as_deref(), Some("report.pdf"));
        assert!(!m[4].body.as_ref().unwrap().is_html());
    }

    #[test]
    fn members() {
        let page: Page<ConversationMember> =
            serde_json::from_str(&fixture("members.json")).unwrap();
        assert_eq!(page.value.len(), 2);
        assert_eq!(
            page.value[0].user_id.as_deref(),
            Some("48d31887-5fad-4d73-a9f5-3c356e68a038")
        );
        assert_eq!(page.value[1].roles, vec!["owner".to_string()]);
    }

    #[test]
    fn error_body() {
        let e: ErrorBody = serde_json::from_str(
            r#"{"error":{"code":"Forbidden","message":"Missing scope permissions","innerError":{"date":"2026-12-08T09:00:00"}}}"#,
        )
        .unwrap();
        assert_eq!(e.error.code, "Forbidden");
    }
}
