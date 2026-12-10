//! The Graph HTTP client: adds the access token, renews it once on 401, and
//! backs off on 429 and 503 (honouring `Retry-After`).

use std::sync::Arc;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Urls;
use super::models::{Chat, ChatMessage, ConversationMember, ErrorBody, Me, NewMessage, Page, User};
use crate::auth::{Auth, snippet};
use crate::{Error, Result, random};

/// Attempts for one request when Graph throttles or is unavailable.
const MAX_ATTEMPTS: u32 = 6;
/// Longest wait between attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Graph {
    http: reqwest::Client,
    auth: Arc<Auth>,
    pub urls: Urls,
}

impl Graph {
    pub fn new(http: reqwest::Client, auth: Arc<Auth>) -> Self {
        Self::with_urls(http, auth, Urls::default())
    }

    pub fn with_urls(http: reqwest::Client, auth: Arc<Auth>, urls: Urls) -> Self {
        Self { http, auth, urls }
    }

    pub fn auth(&self) -> &Arc<Auth> {
        &self.auth
    }

    pub async fn me(&self) -> Result<Me> {
        self.get(&self.urls.me()).await
    }

    /// One page of chats, newest first. Pass `next_link` from the previous
    /// page to continue.
    pub async fn chats_page(&self, next_link: Option<&str>) -> Result<Page<Chat>> {
        match next_link {
            Some(url) => self.get(url).await,
            None => self.get(&self.urls.chats(super::urls::MAX_PAGE)).await,
        }
    }

    pub async fn chat(&self, chat_id: &str) -> Result<Chat> {
        self.get(&self.urls.chat(chat_id)).await
    }

    pub async fn members(&self, chat_id: &str) -> Result<Vec<ConversationMember>> {
        self.get_all(&self.urls.members(chat_id), 20).await
    }

    /// The newest page of messages in a chat.
    pub async fn messages_newest(&self, chat_id: &str) -> Result<Page<ChatMessage>> {
        self.get(&self.urls.messages_newest(chat_id, super::urls::MAX_PAGE))
            .await
    }

    /// The page of messages created before `before_ms`.
    pub async fn messages_before(
        &self,
        chat_id: &str,
        before_ms: i64,
    ) -> Result<Page<ChatMessage>> {
        self.get(
            &self
                .urls
                .messages_before(chat_id, before_ms, super::urls::MAX_PAGE),
        )
        .await
    }

    /// Every message created, edited or deleted after `since_ms`, up to
    /// `max_pages` pages.
    pub async fn messages_modified_since(
        &self,
        chat_id: &str,
        since_ms: i64,
        max_pages: usize,
    ) -> Result<Vec<ChatMessage>> {
        let url = self
            .urls
            .messages_modified_since(chat_id, since_ms, super::urls::MAX_PAGE);
        self.get_all(&url, max_pages).await
    }

    /// Send a message; with `quote`, as a reply that quotes that message
    /// above it, as Teams' "Reply" does. Its HTML must already be safe.
    pub async fn send_message(
        &self,
        chat_id: &str,
        message: &NewMessage,
        quote: Option<&str>,
    ) -> Result<ChatMessage> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Reply<'a> {
            message_ids: [&'a str; 1],
            reply_message: &'a NewMessage,
        }
        let (url, response) = match quote {
            None => {
                let url = self.urls.send_message(chat_id);
                let response = self
                    .send(Method::POST, &url, Some(message), Retry::OnlyIfRefused, &[])
                    .await;
                (url, response)
            }
            Some(id) => {
                let url = self.urls.reply_with_quote(chat_id);
                let reply = Reply {
                    message_ids: [id],
                    reply_message: message,
                };
                let response = self
                    .send(Method::POST, &url, Some(&reply), Retry::OnlyIfRefused, &[])
                    .await;
                (url, response)
            }
        };
        decode(response?, &url).await
    }

    /// Replace the text (and mentions) of one of your messages.
    pub async fn edit_message(
        &self,
        chat_id: &str,
        message_id: &str,
        message: &NewMessage,
    ) -> Result<()> {
        let url = self.urls.message(chat_id, message_id);
        self.send(Method::PATCH, &url, Some(message), Retry::Throttled, &[])
            .await?;
        Ok(())
    }

    /// One message as it is now.
    pub async fn message(&self, chat_id: &str, message_id: &str) -> Result<ChatMessage> {
        self.get(&self.urls.message(chat_id, message_id)).await
    }

    /// Delete one of your messages, or bring it back (`undo`).
    pub async fn delete_message(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        undo: bool,
    ) -> Result<()> {
        self.post_empty(&self.urls.delete_message(user_id, chat_id, message_id, undo))
            .await
    }

    /// Start a chat with these people (Entra user IDs), you included; a
    /// group chat with more than two, under `topic` if there is one. A
    /// one-on-one chat that exists already comes back as it is.
    pub async fn create_chat(&self, user_ids: &[&str], topic: Option<&str>) -> Result<Chat> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct NewChat<'a> {
            chat_type: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            topic: Option<&'a str>,
            members: Vec<NewMember>,
        }
        #[derive(Serialize)]
        struct NewMember {
            #[serde(rename = "@odata.type")]
            kind: &'static str,
            roles: [&'static str; 1],
            #[serde(rename = "user@odata.bind")]
            user: String,
        }
        let group = user_ids.len() > 2;
        let chat = NewChat {
            chat_type: if group { "group" } else { "oneOnOne" },
            topic: topic.filter(|t| group && !t.trim().is_empty()),
            members: user_ids
                .iter()
                .map(|id| NewMember {
                    kind: "#microsoft.graph.aadUserConversationMember",
                    roles: ["owner"],
                    // Graph's own address, whatever `urls` points at.
                    user: format!("{}/users('{id}')", super::urls::GRAPH_V1),
                })
                .collect(),
        };
        let url = self.urls.create_chat();
        // Not repeated after a 503: the chat may exist by then.
        let response = self
            .send(Method::POST, &url, Some(&chat), Retry::OnlyIfRefused, &[])
            .await?;
        decode(response, &url).await
    }

    /// People in your organization matching `query`, by name or address.
    pub async fn find_users(&self, query: &str, top: u32) -> Result<Vec<User>> {
        let url = self.urls.find_users(query, top);
        let response = self
            .send(
                Method::GET,
                &url,
                None::<&()>,
                Retry::Throttled,
                &[("ConsistencyLevel", "eventual")],
            )
            .await?;
        let page: Page<User> = decode(response, &url).await?;
        Ok(page.value)
    }

    pub async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let response = self
            .send(Method::GET, url, None::<&()>, Retry::Throttled, &[])
            .await?;
        decode(response, url).await
    }

    /// A file, such as an image in a message, up to `max` bytes.
    pub async fn get_bytes(&self, url: &str, max: usize) -> Result<Vec<u8>> {
        let response = self
            .send(Method::GET, url, None::<&()>, Retry::Throttled, &[])
            .await?;
        read_at_most(response, max).await
    }

    /// `url` from another site, without your sign-in: at most `max` bytes.
    pub async fn get_public_bytes(&self, url: &str, max: usize) -> Result<Vec<u8>> {
        let response = self.http.get(url).send().await?.error_for_status()?;
        read_at_most(response, max).await
    }

    /// Follow `@odata.nextLink` for up to `max_pages` pages.
    pub async fn get_all<T: DeserializeOwned>(
        &self,
        url: &str,
        max_pages: usize,
    ) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut next = Some(url.to_owned());
        for _ in 0..max_pages {
            let Some(url) = next.take() else { break };
            let page: Page<T> = self.get(&url).await?;
            items.extend(page.value);
            next = page.next_link;
        }
        if next.is_some() {
            tracing::debug!(url, max_pages, "stopped paging early");
        }
        Ok(items)
    }

    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, url: &str, body: &B) -> Result<T> {
        let response = self
            .send(Method::POST, url, Some(body), Retry::Throttled, &[])
            .await?;
        decode(response, url).await
    }

    /// POST that answers `204 No Content`, like `markChatReadForUser`.
    pub async fn post_no_content<B: Serialize>(&self, url: &str, body: &B) -> Result<()> {
        self.send(Method::POST, url, Some(body), Retry::Throttled, &[])
            .await?;
        Ok(())
    }

    /// POST with no body, answered with no content, like `softDelete`.
    pub async fn post_empty(&self, url: &str) -> Result<()> {
        self.send(Method::POST, url, None::<&()>, Retry::Throttled, &[])
            .await?;
        Ok(())
    }

    pub async fn patch<B: Serialize, T: DeserializeOwned>(&self, url: &str, body: &B) -> Result<T> {
        let response = self
            .send(Method::PATCH, url, Some(body), Retry::Throttled, &[])
            .await?;
        decode(response, url).await
    }

    pub async fn delete(&self, url: &str) -> Result<()> {
        self.send(Method::DELETE, url, None::<&()>, Retry::Throttled, &[])
            .await?;
        Ok(())
    }

    async fn send<B: Serialize>(
        &self,
        method: Method,
        url: &str,
        body: Option<&B>,
        retry: Retry,
        headers: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let mut renewed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.auth.access_token().await?;
            let mut request = self.http.request(method.clone(), url).bearer_auth(&token);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == StatusCode::UNAUTHORIZED && !renewed {
                tracing::debug!(%method, url, "401; renewing the access token");
                renewed = true;
                self.auth.invalidate(&token).await;
                continue;
            }
            let retryable = match retry {
                Retry::Throttled => matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                ),
                Retry::OnlyIfRefused => status == StatusCode::TOO_MANY_REQUESTS,
            };
            if retryable && attempt < MAX_ATTEMPTS {
                let wait = backoff(attempt, retry_after(&response), random::unit_f64());
                tracing::warn!(%method, url, %status, ?wait, attempt, "Graph asked us to slow down");
                tokio::time::sleep(wait).await;
                continue;
            }
            return Err(error_from(response).await);
        }
    }
}

/// When to try a request again.
#[derive(Debug, Clone, Copy)]
enum Retry {
    /// On 429, 503 and 504: for requests that are safe to repeat.
    Throttled,
    /// Only on 429, when Graph refused the request without running it. For
    /// sending messages: after a 503 or 504 the message may have been
    /// posted, and a retry would post it twice.
    OnlyIfRefused,
}

async fn decode<T: DeserializeOwned>(response: reqwest::Response, url: &str) -> Result<T> {
    let body = response.bytes().await?;
    serde_json::from_slice(&body).map_err(|source| Error::Decode {
        what: url.split('?').next().unwrap_or(url).to_owned(),
        source,
    })
}

async fn error_from(response: reqwest::Response) -> Error {
    let status = response.status();
    let body = response.bytes().await.unwrap_or_default();
    match serde_json::from_slice::<ErrorBody>(&body) {
        Ok(e) => Error::Graph {
            status: status.as_u16(),
            code: e.error.code,
            message: e.error.message,
        },
        Err(_) => Error::Graph {
            status: status.as_u16(),
            code: status.canonical_reason().unwrap_or("error").to_owned(),
            message: snippet(&body),
        },
    }
}

/// `Retry-After` in seconds. Graph doesn't send the HTTP-date form.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// How long to wait before attempt `attempt + 1`. `Retry-After` wins;
/// otherwise exponential from one second with jitter in `[50%, 100%]`,
/// capped at five minutes.
pub(crate) fn backoff(attempt: u32, retry_after: Option<Duration>, jitter: f64) -> Duration {
    if let Some(wait) = retry_after {
        return wait.min(MAX_BACKOFF);
    }
    let base = Duration::from_secs(1u64 << attempt.saturating_sub(1).min(16));
    base.min(MAX_BACKOFF)
        .mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

/// The body, unless it's larger than `max` bytes.
async fn read_at_most(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let too_big = || Error::Open(format!("it's larger than {} MB", max >> 20));
    if response.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > max {
            return Err(too_big());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Endpoints, SecretStore};
    use crate::test_server::{Reply, TestServer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN_OK: &str = r#"{"token_type":"Bearer","scope":"User.Read","expires_in":3599,"access_token":"AT","refresh_token":"RT"}"#;

    async fn graph_for(server: &TestServer, dir: &tempfile::TempDir) -> Graph {
        let secrets = SecretStore::file_only(&dir.path().join("refresh-token"));
        secrets.save("RT0").await.unwrap();
        let auth = Arc::new(Auth::new(
            reqwest::Client::new(),
            Endpoints::under(&server.url("/oauth")),
            "client",
            secrets,
        ));
        Graph::with_urls(
            reqwest::Client::new(),
            auth,
            Urls::new(&server.url("/v1.0")),
        )
    }

    #[test]
    fn backoff_schedule() {
        assert_eq!(backoff(1, None, 1.0), Duration::from_secs(1));
        assert_eq!(backoff(2, None, 1.0), Duration::from_secs(2));
        assert_eq!(backoff(4, None, 1.0), Duration::from_secs(8));
        assert_eq!(backoff(4, None, 0.0), Duration::from_secs(4));
        assert_eq!(backoff(30, None, 1.0), MAX_BACKOFF);
        assert_eq!(
            backoff(1, Some(Duration::from_secs(17)), 0.3),
            Duration::from_secs(17)
        );
        assert_eq!(
            backoff(1, Some(Duration::from_secs(9999)), 0.3),
            MAX_BACKOFF
        );
    }

    #[tokio::test]
    async fn sends_bearer_token() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            "/v1.0/me" => {
                assert_eq!(req.header("authorization"), Some("Bearer AT"));
                Reply::json(200, r#"{"id":"u1","displayName":"Me"}"#)
            }
            p => panic!("{p}"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let me = graph_for(&server, &dir).await.me().await.unwrap();
        assert_eq!(me.id, "u1");
    }

    #[tokio::test]
    async fn renews_once_on_401() {
        let calls = AtomicUsize::new(0);
        let server = TestServer::start(move |req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            "/v1.0/me" if calls.fetch_add(1, Ordering::SeqCst) == 0 => Reply::json(
                401,
                r#"{"error":{"code":"InvalidAuthenticationToken","message":"Access token has expired."}}"#,
            ),
            "/v1.0/me" => Reply::json(200, r#"{"id":"u1"}"#),
            p => panic!("{p}"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        graph_for(&server, &dir).await.me().await.unwrap();
        let token_calls = server
            .requests()
            .iter()
            .filter(|r| r.path == "/oauth/token")
            .count();
        assert_eq!(token_calls, 2);
    }

    #[tokio::test]
    async fn sending_never_repeats_a_post_that_may_have_run() {
        let calls = AtomicUsize::new(0);
        let server = TestServer::start(move |req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            "/v1.0/chats/19:a@thread.v2/messages" => {
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body["body"]["contentType"], "html");
                match calls.fetch_add(1, Ordering::SeqCst) {
                    // Refused outright: safe to try again.
                    0 => Reply::status(429).header("Retry-After", "0"),
                    // May have been posted: report it, don't repeat.
                    _ => Reply::status(504),
                }
            }
            p => panic!("{p}"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = graph_for(&server, &dir).await;
        let message = NewMessage {
            body: super::super::models::NewBody {
                content_type: "html",
                content: "<p>hi</p>".into(),
            },
            mentions: Vec::new(),
            hosted_contents: Vec::new(),
        };
        let err = graph
            .send_message("19:a@thread.v2", &message, None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Graph { status: 504, .. }), "{err:?}");
        let posts = server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/messages"))
            .count();
        assert_eq!(posts, 2);
    }

    #[tokio::test]
    async fn second_401_is_an_error() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            _ => Reply::json(
                401,
                r#"{"error":{"code":"InvalidAuthenticationToken","message":"nope"}}"#,
            ),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let err = graph_for(&server, &dir).await.me().await.unwrap_err();
        assert_eq!(err.graph_code(), Some("InvalidAuthenticationToken"));
        let me_calls = server
            .requests()
            .iter()
            .filter(|r| r.path == "/v1.0/me")
            .count();
        assert_eq!(me_calls, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_429_with_retry_after() {
        let calls = AtomicUsize::new(0);
        let server = TestServer::start(move |req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            _ if calls.fetch_add(1, Ordering::SeqCst) < 2 => Reply::json(
                429,
                r#"{"error":{"code":"TooManyRequests","message":"slow down"}}"#,
            )
            .header("Retry-After", "3"),
            _ => Reply::json(200, r#"{"id":"u1"}"#),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let start = tokio::time::Instant::now();
        graph_for(&server, &dir).await.me().await.unwrap();
        assert!(start.elapsed() >= Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_max_attempts() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            _ => Reply::status(503).header("Retry-After", "1"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let err = graph_for(&server, &dir).await.me().await.unwrap_err();
        assert!(matches!(err, Error::Graph { status: 503, .. }), "{err}");
        let me_calls = server
            .requests()
            .iter()
            .filter(|r| r.path == "/v1.0/me")
            .count();
        assert_eq!(me_calls, MAX_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn forbidden_is_reported_with_graph_code() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/oauth/token" => Reply::json(200, TOKEN_OK),
            _ => Reply::json(403, r#"{"error":{"code":"Forbidden","message":"Missing scope permissions on the request."}}"#),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let err = graph_for(&server, &dir)
            .await
            .chats_page(None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Graph returned 403 Forbidden: Missing scope permissions on the request."
        );
    }

    #[tokio::test]
    async fn follows_next_links() {
        let server_url = Arc::new(Mutex::new(String::new()));
        let base = server_url.clone();
        let server = TestServer::start(move |req| {
            let base = base.lock().unwrap().clone();
            match req.path.as_str() {
                "/oauth/token" => Reply::json(200, TOKEN_OK),
                "/v1.0/chats/48:notes/members" => Reply::json(
                    200,
                    &format!(
                        r#"{{"value":[{{"id":"m1"}}],"@odata.nextLink":"{base}/v1.0/page2"}}"#
                    ),
                ),
                "/v1.0/page2" => Reply::json(200, r#"{"value":[{"id":"m2"}]}"#),
                p => panic!("{p}"),
            }
        })
        .await;
        *server_url.lock().unwrap() = server.url("");
        let dir = tempfile::tempdir().unwrap();
        let members = graph_for(&server, &dir)
            .await
            .members("48:notes")
            .await
            .unwrap();
        let ids: Vec<_> = members.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2"]);
    }

    use std::sync::Mutex;
}
