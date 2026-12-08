//! The Graph change-notification subscription for all of your chats.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::graph::Graph;
use crate::graph::models::Page;
use crate::timestamp::{format_ms, now_ms, parse_opt_ms};
use crate::{Error, Result};

/// Chat message subscriptions last at most an hour. Ask for a little less
/// so clock skew can't push the request over Graph's limit.
pub(crate) const LIFETIME: Duration = Duration::from_secs(59 * 60);
/// Renew this often; Graph also renews its authorization at each renewal.
pub(crate) const RENEW_EVERY: Duration = Duration::from_secs(45 * 60);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NewSubscription<'a> {
    change_type: &'a str,
    resource: String,
    notification_url: String,
    lifecycle_notification_url: String,
    include_resource_data: bool,
    client_state: &'a str,
    expiration_date_time: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Renewal {
    expiration_date_time: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Subscription {
    pub id: String,
    pub resource: Option<String>,
    pub expiration_date_time: Option<String>,
}

impl Subscription {
    pub fn expires_at_ms(&self) -> Option<i64> {
        parse_opt_ms(self.expiration_date_time.as_deref())
            .ok()
            .flatten()
    }

    /// When to renew: every 45 minutes, or 10 minutes before Graph's
    /// expiry if Graph granted less, but no sooner than in a minute.
    pub fn renew_in(&self) -> Duration {
        let Some(expires) = self.expires_at_ms() else {
            return RENEW_EVERY;
        };
        let left = Duration::from_millis(u64::try_from(expires - now_ms()).unwrap_or(0));
        RENEW_EVERY
            .min(left.saturating_sub(Duration::from_secs(600)))
            .max(Duration::from_secs(60))
    }
}

/// Resource for every message in every chat you're in.
pub(crate) fn resource(user_id: &str) -> String {
    format!("/users/{user_id}/chats/getAllMessages")
}

/// Create the subscription. Graph first checks the address by sending a
/// validation request, which the listener must answer within 10 seconds;
/// a brand-new Funnel certificate can make the first attempt fail, so
/// retry that a few times.
pub(crate) async fn create(
    graph: &Graph,
    user_id: &str,
    public_url: &str,
    path: &str,
    client_state: &str,
) -> Result<Subscription> {
    let body = NewSubscription {
        change_type: "created,updated,deleted",
        resource: resource(user_id),
        notification_url: format!("{public_url}/graph/{path}/notify"),
        lifecycle_notification_url: format!("{public_url}/graph/{path}/lifecycle"),
        include_resource_data: false,
        client_state,
        expiration_date_time: expiry(),
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        match graph.post(&graph.urls.subscriptions(), &body).await {
            Ok(sub) => return Ok(sub),
            Err(e) if attempt < 4 && is_retryable(&e) => {
                let wait = Duration::from_secs(5 * attempt);
                tracing::warn!(attempt, ?wait, "subscribe failed, retrying: {e}");
                if matches!(e, Error::Graph { status: 409, .. }) {
                    delete_leftovers(graph).await?;
                }
                tokio::time::sleep(wait).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Validation failures (Graph couldn't reach us in time), conflicts with a
/// leftover subscription, and server errors are worth another try.
fn is_retryable(e: &Error) -> bool {
    match e {
        Error::Graph {
            status, message, ..
        } => {
            *status == 409
                || *status >= 500
                || (*status == 400 && message.to_ascii_lowercase().contains("validation"))
        }
        Error::Http(_) => true,
        _ => false,
    }
}

pub(crate) async fn renew(graph: &Graph, id: &str) -> Result<Subscription> {
    graph
        .patch(
            &graph.urls.subscription(id),
            &Renewal {
                expiration_date_time: expiry(),
            },
        )
        .await
}

/// Delete a subscription; one that's already gone is fine.
pub(crate) async fn delete(graph: &Graph, id: &str) -> Result<()> {
    match graph.delete(&graph.urls.subscription(id)).await {
        Ok(()) | Err(Error::Graph { status: 404, .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Delete chat subscriptions left by an earlier run that didn't exit
/// cleanly; Graph refuses a duplicate. Returns how many it deleted.
pub(crate) async fn delete_leftovers(graph: &Graph) -> Result<usize> {
    let page: Page<Subscription> = graph.get(&graph.urls.subscriptions()).await?;
    let mut deleted = 0;
    for sub in page.value {
        let ours = sub
            .resource
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().ends_with("/chats/getallmessages"));
        if ours {
            delete(graph, &sub.id).await?;
            deleted += 1;
        }
    }
    if deleted > 0 {
        tracing::info!(deleted, "deleted leftover subscriptions");
    }
    Ok(deleted)
}

fn expiry() -> String {
    format_ms(now_ms() + LIFETIME.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer, test_graph};

    #[tokio::test]
    async fn subscribe_request() {
        let server = TestServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1.0/subscriptions") => Reply::json(
                201,
                r#"{"id":"sub-1","resource":"/users/u1/chats/getAllMessages","expirationDateTime":"2026-12-08T11:00:00Z"}"#,
            ),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let sub = create(
            &graph,
            "u1",
            "https://laptop.tail1234.ts.net",
            "p4th",
            "s3cret",
        )
        .await
        .unwrap();
        assert_eq!(sub.id, "sub-1");
        assert_eq!(sub.expires_at_ms(), Some(1_796_727_600_000));

        let request = server
            .requests()
            .into_iter()
            .find(|r| r.method == "POST" && r.path == "/v1.0/subscriptions")
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["changeType"], "created,updated,deleted");
        assert_eq!(body["resource"], "/users/u1/chats/getAllMessages");
        assert_eq!(
            body["notificationUrl"],
            "https://laptop.tail1234.ts.net/graph/p4th/notify"
        );
        assert_eq!(
            body["lifecycleNotificationUrl"],
            "https://laptop.tail1234.ts.net/graph/p4th/lifecycle"
        );
        assert_eq!(body["includeResourceData"], false);
        assert_eq!(body["clientState"], "s3cret");
        let expires =
            crate::timestamp::parse_ms(body["expirationDateTime"].as_str().unwrap()).unwrap();
        let minutes = (expires - now_ms()) as f64 / 60_000.0;
        assert!((58.0..=59.0).contains(&minutes), "{minutes}");
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_failed_validation() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let server = TestServer::start(move |req| match req.path.as_str() {
            "/v1.0/subscriptions" if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => Reply::json(
                400,
                r#"{"error":{"code":"ValidationError","message":"Subscription validation request failed. Notification endpoint must respond with 200 OK to validation request."}}"#,
            ),
            "/v1.0/subscriptions" => Reply::json(201, r#"{"id":"sub-2"}"#),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let sub = create(&graph, "u1", "https://x.ts.net", "p", "s")
            .await
            .unwrap();
        assert_eq!(sub.id, "sub-2");
    }

    #[tokio::test]
    async fn permission_errors_are_not_retried() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/v1.0/subscriptions" => Reply::json(
                403,
                r#"{"error":{"code":"ExtensionError","message":"Operation: Create; Exception: [Status Code: Forbidden; Reason: Forbidden]"}}"#,
            ),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let err = create(&graph, "u1", "https://x.ts.net", "p", "s")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Graph { status: 403, .. }));
        let posts = server
            .requests()
            .iter()
            .filter(|r| r.path == "/v1.0/subscriptions")
            .count();
        assert_eq!(posts, 1);
    }

    #[tokio::test]
    async fn cleans_up_only_chat_subscriptions() {
        let server = TestServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1.0/subscriptions") => Reply::json(
                200,
                r#"{"value":[
                  {"id":"old-1","resource":"/users/u1/chats/getAllMessages"},
                  {"id":"other","resource":"/me/mailFolders('Inbox')/messages"},
                  {"id":"old-2","resource":"/users/U1/Chats/GetAllMessages"}
                ]}"#,
            ),
            ("DELETE", "/v1.0/subscriptions/old-2") => Reply::json(
                404,
                r#"{"error":{"code":"ResourceNotFound","message":"gone"}}"#,
            ),
            ("DELETE", _) => Reply::status(204),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        assert_eq!(delete_leftovers(&graph).await.unwrap(), 2);
        let deleted: Vec<String> = server
            .requests()
            .into_iter()
            .filter(|r| r.method == "DELETE")
            .map(|r| r.path)
            .collect();
        assert_eq!(
            deleted,
            ["/v1.0/subscriptions/old-1", "/v1.0/subscriptions/old-2"]
        );
    }

    #[test]
    fn renewal_timing() {
        let sub = |minutes: i64| Subscription {
            id: "s".into(),
            resource: None,
            expiration_date_time: Some(format_ms(now_ms() + minutes * 60_000)),
        };
        assert_eq!(sub(59).renew_in(), RENEW_EVERY);
        let short = sub(30).renew_in().as_secs();
        assert!((1195..=1200).contains(&short), "{short}");
        assert_eq!(sub(5).renew_in(), Duration::from_secs(60));
        let unknown = Subscription {
            id: "s".into(),
            resource: None,
            expiration_date_time: None,
        };
        assert_eq!(unknown.renew_in(), RENEW_EVERY);
    }

    #[tokio::test]
    async fn renewal_body() {
        let server = TestServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
            ("PATCH", "/v1.0/subscriptions/sub-1") => Reply::json(
                200,
                r#"{"id":"sub-1","expirationDateTime":"2026-12-08T12:00:00Z"}"#,
            ),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        renew(&graph, "sub-1").await.unwrap();
        let patch = server
            .requests()
            .into_iter()
            .find(|r| r.method == "PATCH")
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&patch.body).unwrap();
        assert!(body["expirationDateTime"].as_str().unwrap().ends_with('Z'));
        assert_eq!(body.as_object().unwrap().len(), 1);
    }
}
