//! The webhook listener Funnel forwards to. Bound to `127.0.0.1` only.
//!
//! - `POST /graph/{path}/notify` and `/graph/{path}/lifecycle`, for the
//!   current subscription's random path: answer Graph's validation request,
//!   or check `clientState` and `subscriptionId`, reply 202 at once, and
//!   pass on only the chat ID.
//! - Everything else: 404. The machine's name is in public certificate
//!   logs, so expect strangers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::graph::ids::is_chat_id;
use crate::{Error, Result};

/// Larger bodies get 413. Graph batches notifications, but a batch of
/// ID-only notifications stays far below this.
pub(crate) const MAX_BODY: usize = 256 * 1024;

/// What the current subscription's requests must carry.
#[derive(Debug, Clone)]
pub(crate) struct Expected {
    pub path: String,
    pub client_state: String,
    /// Unknown until Graph answers the subscribe call; notifications can
    /// arrive just before that.
    pub subscription_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Incoming {
    Changed { chat_id: String },
    Lifecycle(Lifecycle),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lifecycle {
    ReauthorizationRequired,
    SubscriptionRemoved,
    Missed,
}

type Shared = Arc<RwLock<Option<Expected>>>;

#[derive(Clone)]
struct AppState {
    expected: Shared,
    tx: mpsc::UnboundedSender<Incoming>,
}

pub(crate) struct Listener {
    expected: Shared,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    /// Listen on `127.0.0.1:{port}`; port 0 picks one (tests).
    pub async fn start(port: u16, tx: mpsc::UnboundedSender<Incoming>) -> Result<Self> {
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                Error::Push(format!(
                    "port {port} is already in use; set listen_port in the config to a free port"
                ))
            } else {
                Error::Push(format!("can't listen on 127.0.0.1:{port}: {e}"))
            }
        })?;
        let addr = socket.local_addr()?;
        let expected: Shared = Arc::default();
        let app = router(AppState {
            expected: expected.clone(),
            tx,
        });
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(socket, app).await {
                tracing::error!("webhook listener stopped: {e}");
            }
        });
        Ok(Self {
            expected,
            addr,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn expect(&self, expected: Option<Expected>) {
        *self.expected.write().expect("poisoned") = expected;
    }

    pub fn set_subscription_id(&self, id: &str) {
        if let Some(e) = self.expected.write().expect("poisoned").as_mut() {
            e.subscription_id = Some(id.to_owned());
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/graph/{path}/{kind}", post(handle))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

#[derive(Deserialize)]
struct Collection {
    #[serde(default)]
    value: Vec<Notification>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    subscription_id: Option<String>,
    client_state: Option<String>,
    resource: Option<String>,
    lifecycle_event: Option<String>,
}

async fn handle(
    State(state): State<AppState>,
    Path((path, kind)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(expected) = state.expected.read().expect("poisoned").clone() else {
        tracing::info!(
            bytes = body.len(),
            "request while no subscription is active: 404"
        );
        return StatusCode::NOT_FOUND.into_response();
    };
    if !constant_time_eq(&path, &expected.path) || !matches!(kind.as_str(), "notify" | "lifecycle")
    {
        tracing::info!(
            bytes = body.len(),
            "request for an old or unknown path: 404"
        );
        return StatusCode::NOT_FOUND.into_response();
    }

    // Graph checks the address when subscribing: echo the token, decoded.
    if let Some(token) = query.get("validationToken") {
        if token.len() > 4096 {
            return StatusCode::BAD_REQUEST.into_response();
        }
        tracing::info!(kind, "answered Graph's validation request");
        return ([(header::CONTENT_TYPE, "text/plain")], token.clone()).into_response();
    }

    let collection = match serde_json::from_slice::<Collection>(&body) {
        Ok(collection) => collection,
        Err(e) => {
            tracing::warn!(
                kind,
                bytes = body.len(),
                "unreadable notification body: {e}"
            );
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let received = collection.value.len();
    let mut dropped = 0;
    for n in collection.value {
        let state_ok = n
            .client_state
            .as_deref()
            .is_some_and(|cs| constant_time_eq(cs, &expected.client_state));
        let id_ok = match (&expected.subscription_id, &n.subscription_id) {
            (Some(want), Some(got)) => want == got,
            (None, _) => true,
            (Some(_), None) => false,
        };
        if !state_ok || !id_ok {
            dropped += 1;
            continue;
        }
        let incoming = if let Some(event) = n.lifecycle_event.as_deref() {
            match event {
                "reauthorizationRequired" => {
                    Incoming::Lifecycle(Lifecycle::ReauthorizationRequired)
                }
                "subscriptionRemoved" => Incoming::Lifecycle(Lifecycle::SubscriptionRemoved),
                "missed" => Incoming::Lifecycle(Lifecycle::Missed),
                other => {
                    tracing::info!(event = other, "ignoring lifecycle event");
                    continue;
                }
            }
        } else {
            match n.resource.as_deref().and_then(chat_id_from_resource) {
                Some(chat_id) => Incoming::Changed { chat_id },
                None => {
                    dropped += 1;
                    continue;
                }
            }
        };
        let _ = state.tx.send(incoming);
    }
    tracing::info!(kind, received, dropped, "notifications from Graph");
    if dropped > 0 {
        tracing::warn!(dropped, "ignored notifications that failed the checks");
    }
    // Answer at once: Graph wants a reply within 3 seconds and slows down
    // delivery to endpoints that take longer.
    StatusCode::ACCEPTED.into_response()
}

/// `chats('19:…@unq.gbl.spaces')/messages('1612289765949')` → the chat ID,
/// if it looks like one.
pub(crate) fn chat_id_from_resource(resource: &str) -> Option<String> {
    let start = resource.find("chats('")? + "chats('".len();
    let len = resource[start..].find("')")?;
    let raw = &resource[start..start + len];
    let id = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    is_chat_id(&id).then(|| id.into_owned())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "19:8b081ef6-4792-4def-b2c9-c363a1bf41d5_5031bb31-22c0-4f6f-9f73-91d34ab2b32d@unq.gbl.spaces";

    async fn listener() -> (Listener, mpsc::UnboundedReceiver<Incoming>, String) {
        let (tx, rx) = mpsc::unbounded_channel();
        let l = Listener::start(0, tx).await.unwrap();
        l.expect(Some(Expected {
            path: "p4th".into(),
            client_state: "s3cret".into(),
            subscription_id: Some("sub-1".into()),
        }));
        let base = format!("http://{}", l.addr());
        (l, rx, base)
    }

    fn notification(sub: &str, client_state: &str, resource: &str) -> String {
        format!(
            r##"{{"value":[{{"subscriptionId":"{sub}","changeType":"created","clientState":"{client_state}","subscriptionExpirationDateTime":"2026-12-08T11:00:00Z","resource":"{resource}","resourceData":{{"id":"1612289765949","@odata.type":"#Microsoft.Graph.chatMessage","@odata.id":"{resource}"}},"tenantId":"t"}}]}}"##
        )
    }

    async fn post(url: &str, body: String) -> reqwest::Response {
        reqwest::Client::new()
            .post(url)
            .body(body)
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn validation_echoes_the_decoded_token() {
        let (_l, _rx, base) = listener().await;
        let resp = reqwest::Client::new()
            .post(format!("{base}/graph/p4th/notify?validationToken=Validation%3a+Testing+client+application+reachability"))
            .header("Content-Type", "text/plain")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["content-type"], "text/plain");
        assert_eq!(
            resp.text().await.unwrap(),
            "Validation: Testing client application reachability"
        );
    }

    #[tokio::test]
    async fn notification_passes_on_the_chat_id() {
        let (_l, mut rx, base) = listener().await;
        let resource = format!("chats('{CHAT}')/messages('1612289765949')");
        let resp = post(
            &format!("{base}/graph/p4th/notify"),
            notification("sub-1", "s3cret", &resource),
        )
        .await;
        assert_eq!(resp.status(), 202);
        assert_eq!(
            rx.try_recv().unwrap(),
            Incoming::Changed {
                chat_id: CHAT.into()
            }
        );
    }

    #[tokio::test]
    async fn wrong_path_is_404() {
        let (_l, mut rx, base) = listener().await;
        let body = notification("sub-1", "s3cret", &format!("chats('{CHAT}')/messages('1')"));
        for url in [
            format!("{base}/graph/wrong/notify"),
            format!("{base}/graph/p4th/other"),
            format!("{base}/graph/p4th"),
            format!("{base}/"),
            format!("{base}/graph/p4th/notify/extra"),
        ] {
            assert_eq!(post(&url, body.clone()).await.status(), 404, "{url}");
        }
        let get = reqwest::get(format!("{base}/graph/p4th/notify"))
            .await
            .unwrap();
        assert!(get.status().is_client_error());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn no_subscription_means_404() {
        let (l, _rx, base) = listener().await;
        l.expect(None);
        let resp = post(
            &format!("{base}/graph/p4th/notify?validationToken=x"),
            String::new(),
        )
        .await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn wrong_client_state_or_subscription_is_ignored() {
        let (_l, mut rx, base) = listener().await;
        let resource = format!("chats('{CHAT}')/messages('1')");
        for body in [
            notification("sub-1", "guess", &resource),
            notification("sub-2", "s3cret", &resource),
            r#"{"value":[{"subscriptionId":"sub-1","resource":"chats('19:a@thread.v2')/messages('1')"}]}"#.into(),
        ] {
            assert_eq!(post(&format!("{base}/graph/p4th/notify"), body).await.status(), 202);
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn before_the_subscription_id_is_known() {
        let (l, mut rx, base) = listener().await;
        l.expect(Some(Expected {
            path: "p4th".into(),
            client_state: "s3cret".into(),
            subscription_id: None,
        }));
        let resource = format!("chats('{CHAT}')/messages('1')");
        post(
            &format!("{base}/graph/p4th/notify"),
            notification("sub-9", "s3cret", &resource),
        )
        .await;
        assert!(rx.try_recv().is_ok());
        l.set_subscription_id("sub-1");
        post(
            &format!("{base}/graph/p4th/notify"),
            notification("sub-9", "s3cret", &resource),
        )
        .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn oversized_and_malformed_bodies() {
        let (_l, mut rx, base) = listener().await;
        let huge = "x".repeat(MAX_BODY + 1);
        assert_eq!(
            post(&format!("{base}/graph/p4th/notify"), huge)
                .await
                .status(),
            413
        );
        assert_eq!(
            post(&format!("{base}/graph/p4th/notify"), "{not json".into())
                .await
                .status(),
            400
        );
        for resource in [
            "chats('19:abc/../../me')/messages('1')",
            "chats('')/messages('1')",
            "users('x')",
            "chats('19:abc",
            "chats('19:a%2Fb@thread.v2')/messages('1')",
        ] {
            let body = notification("sub-1", "s3cret", resource);
            assert_eq!(
                post(&format!("{base}/graph/p4th/notify"), body)
                    .await
                    .status(),
                202
            );
        }
        assert!(rx.try_recv().is_err(), "malformed chat IDs are dropped");
    }

    #[tokio::test]
    async fn lifecycle_events() {
        let (_l, mut rx, base) = listener().await;
        for (event, expect) in [
            (
                "reauthorizationRequired",
                Lifecycle::ReauthorizationRequired,
            ),
            ("subscriptionRemoved", Lifecycle::SubscriptionRemoved),
            ("missed", Lifecycle::Missed),
        ] {
            let body = format!(
                r#"{{"value":[{{"subscriptionId":"sub-1","subscriptionExpirationDateTime":"2026-12-08T11:00:00Z","tenantId":"t","clientState":"s3cret","lifecycleEvent":"{event}"}}]}}"#
            );
            assert_eq!(
                post(&format!("{base}/graph/p4th/lifecycle"), body)
                    .await
                    .status(),
                202
            );
            assert_eq!(rx.try_recv().unwrap(), Incoming::Lifecycle(expect));
        }
    }

    #[test]
    fn resources() {
        assert_eq!(
            chat_id_from_resource(&format!("chats('{CHAT}')/messages('1612289765949')")).as_deref(),
            Some(CHAT)
        );
        assert_eq!(
            chat_id_from_resource(
                "/chats('19%3A561082c0f3f847a58069deb8eb300807%40thread.v2')/messages('1')"
            )
            .as_deref(),
            Some("19:561082c0f3f847a58069deb8eb300807@thread.v2")
        );
        assert_eq!(chat_id_from_resource("chats/getAllMessages"), None);
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}
