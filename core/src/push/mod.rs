//! Live updates: Graph change notifications, delivered through Tailscale
//! Funnel to a listener on this machine.
//!
//! [`Push::start`] runs in the background and reports through
//! [`PushEvent`]s:
//!
//! 1. Check Tailscale and get this machine's public name.
//! 2. Start `tailscale funnel` as a foreground child, unless Funnel already
//!    forwards to the listener.
//! 3. Request the public address once so Tailscale fetches its certificate
//!    before Graph's 10-second validation check.
//! 4. Delete subscriptions left by earlier runs, then subscribe to every
//!    message in your chats with a fresh random path and `clientState`.
//! 5. Pass on changed chats (debounced per chat), renew every 45 minutes,
//!    and handle lifecycle events.
//! 6. Before sleep, when Tailscale goes down, or when Funnel stops: delete
//!    the subscription and start over once things are back.
//!
//! The only timed Graph calls are the renewals; messages are fetched in
//! response to notifications, as Microsoft's polling rules require.

mod listener;
pub(crate) mod sleep;
mod subscription;
pub mod tailscale;

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

pub use tailscale::Tailscale;

use crate::graph::Graph;
use crate::{Error, Result, random};
use listener::{Expected, Incoming, Lifecycle, Listener};
use sleep::{Power, SleepWatcher};
use tailscale::{FunnelChild, FunnelOutput, Node};

/// Wait this long after a chat's first notification before reporting it,
/// so a burst of messages costs one fetch.
const DEBOUNCE: Duration = Duration::from_millis(500);
/// How often to check that Tailscale is still up (a local call).
const TAILSCALE_CHECK: Duration = Duration::from_secs(60);
/// How long Funnel may take to come up.
const FUNNEL_START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for you to approve Funnel in the browser.
const FUNNEL_APPROVAL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
pub struct PushOptions {
    /// Your Entra user ID, from `GET /me`.
    pub user_id: String,
    /// Port of the local webhook listener.
    pub listen_port: u16,
    /// Public Funnel port: 443, 8443 or 10000.
    pub funnel_port: u16,
    pub tailscale: Tailscale,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PushStatus {
    /// Checking Tailscale, starting Funnel, subscribing.
    Connecting,
    /// Funnel isn't approved for this machine yet: open this link.
    ApproveFunnel { url: String },
    /// Notifications arrive at this address.
    Live { public_url: String },
    /// No live updates right now. Push retries by itself.
    Down { reason: String },
    /// Paused while the machine sleeps.
    Sleeping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushEvent {
    Status(PushStatus),
    /// Messages in this chat were created, edited or deleted.
    ChatChanged {
        chat_id: String,
    },
    /// Notifications may have been missed: run a catch-up sync.
    CatchUp,
}

/// The running push service.
pub struct Push {
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Push {
    pub fn start(graph: Graph, options: PushOptions, events: mpsc::Sender<PushEvent>) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (tx, incoming) = mpsc::unbounded_channel();
            let listener = match Listener::start(options.listen_port, tx).await {
                Ok(listener) => listener,
                Err(e) => {
                    let _ = events
                        .send(PushEvent::Status(PushStatus::Down {
                            reason: e.to_string(),
                        }))
                        .await;
                    return;
                }
            };
            let runner = Runner {
                graph,
                options,
                events,
                listener,
                incoming,
                sleep: SleepWatcher::start("Pause Teams notifications before sleep").await,
                pending: HashMap::new(),
            };
            runner.run(stopped).await;
        });
        Self {
            stop: Some(stop),
            task,
        }
    }

    /// Delete the subscription and stop Funnel. Waits at most ten seconds.
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut self.task).await;
    }
}

struct Runner {
    graph: Graph,
    options: PushOptions,
    events: mpsc::Sender<PushEvent>,
    listener: Listener,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    sleep: Option<SleepWatcher>,
    /// Chats waiting out the debounce, and when they're due.
    pending: HashMap<String, Instant>,
}

struct Session {
    public_url: String,
    funnel: Option<FunnelChild>,
    subscription_id: String,
    renew_at: Instant,
}

enum Ended {
    Stop,
    Sleep,
    Retry(String),
}

impl Runner {
    async fn run(mut self, mut stop: oneshot::Receiver<()>) {
        let mut failures = 0u32;
        loop {
            self.status(PushStatus::Connecting).await;
            let established = tokio::select! {
                result = self.establish() => result,
                _ = &mut stop => return,
            };
            let ended = match established {
                Ok(session) => {
                    failures = 0;
                    self.status(PushStatus::Live {
                        public_url: session.public_url.clone(),
                    })
                    .await;
                    self.emit(PushEvent::CatchUp).await;
                    self.live(session, &mut stop).await
                }
                Err(e) => {
                    failures += 1;
                    Ended::Retry(e.to_string())
                }
            };
            match ended {
                Ended::Stop => return,
                Ended::Sleep => {
                    if !self.sleep_until_resume(&mut stop).await {
                        return;
                    }
                }
                Ended::Retry(reason) => {
                    tracing::warn!("push is down: {reason}");
                    self.status(PushStatus::Down { reason }).await;
                    let wait = retry_delay(failures);
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = &mut stop => return,
                        power = sleep::next(&mut self.sleep) => {
                            if power == Power::GoingToSleep && !self.sleep_until_resume(&mut stop).await {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Steps 1–4: Tailscale, Funnel, certificate, subscription.
    async fn establish(&mut self) -> Result<Session> {
        let node = self.options.tailscale.node().await?;
        let public_url = public_url(&node, self.options.funnel_port);
        let listen_port = self.listener.addr().port();
        let funnel = if self
            .options
            .tailscale
            .funnel_forwards(&node, self.options.funnel_port, listen_port)
            .await?
        {
            tracing::info!("Funnel already forwards to the listener; using it");
            None
        } else {
            let child = self.start_funnel(&node).await?;
            // A Funnel that was already running has its certificate.
            warm_up(&public_url).await;
            Some(child)
        };

        subscription::delete_leftovers(&self.graph).await?;
        let (path, client_state) = (random::token(18), random::token(24));
        self.listener.expect(Some(Expected {
            path: path.clone(),
            client_state: client_state.clone(),
            subscription_id: None,
        }));
        let created = subscription::create(
            &self.graph,
            &self.options.user_id,
            &public_url,
            &path,
            &client_state,
        )
        .await;
        let sub = match created {
            Ok(sub) => sub,
            Err(e) => {
                self.listener.expect(None);
                if let Some(funnel) = funnel {
                    funnel.stop().await;
                }
                return Err(explain_subscribe_error(e));
            }
        };
        self.listener.set_subscription_id(&sub.id);
        tracing::info!(subscription = %sub.id, "subscribed; push is live at {public_url}");
        Ok(Session {
            public_url,
            funnel,
            renew_at: Instant::now() + sub.renew_in(),
            subscription_id: sub.id,
        })
    }

    async fn start_funnel(&self, node: &Node) -> Result<FunnelChild> {
        let tailscale = &self.options.tailscale;
        let (funnel_port, listen_port) = (self.options.funnel_port, self.listener.addr().port());
        let mut child = tailscale.start_funnel(funnel_port, listen_port)?;
        let mut deadline = Instant::now() + FUNNEL_START_TIMEOUT;
        let mut approval: Option<String> = None;
        let mut poll = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                out = child.next() => match out {
                    FunnelOutput::Approve(url) => {
                        self.status(PushStatus::ApproveFunnel { url: url.clone() }).await;
                        approval = Some(url);
                        deadline = Instant::now() + FUNNEL_APPROVAL_TIMEOUT;
                    }
                    FunnelOutput::Exited(msg) => {
                        return Err(Error::Push(match approval {
                            Some(url) => format!("Funnel needs approval for this machine: open {url}"),
                            None => msg,
                        }));
                    }
                    FunnelOutput::Line(_) => {}
                },
                _ = poll.tick() => {
                    if tailscale.funnel_forwards(node, funnel_port, listen_port).await? {
                        return Ok(child);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(Error::Push("Funnel didn't come up in time".into()));
                }
            }
        }
    }

    /// Step 5, until something needs a fresh start.
    async fn live(&mut self, mut session: Session, stop: &mut oneshot::Receiver<()>) -> Ended {
        let mut tailscale_check =
            tokio::time::interval_at(Instant::now() + TAILSCALE_CHECK, TAILSCALE_CHECK);
        let mut renew_failures = 0u32;
        loop {
            let next_due = self.pending.values().min().copied();
            tokio::select! {
                _ = &mut *stop => {
                    self.close(session).await;
                    return Ended::Stop;
                }
                Some(incoming) = self.incoming.recv() => match incoming {
                    Incoming::Changed { chat_id } => {
                        self.pending.entry(chat_id).or_insert_with(|| Instant::now() + DEBOUNCE);
                    }
                    Incoming::Lifecycle(Lifecycle::ReauthorizationRequired) => {
                        session.renew_at = Instant::now();
                    }
                    Incoming::Lifecycle(Lifecycle::SubscriptionRemoved) => {
                        tracing::warn!("Graph removed the subscription; subscribing again");
                        if let Err(e) = self.resubscribe(&mut session).await {
                            self.close(session).await;
                            return Ended::Retry(e.to_string());
                        }
                        self.emit(PushEvent::CatchUp).await;
                    }
                    Incoming::Lifecycle(Lifecycle::Missed) => self.emit(PushEvent::CatchUp).await,
                },
                _ = sleep_until_opt(next_due) => self.flush_due().await,
                _ = tokio::time::sleep_until(session.renew_at) => {
                    match subscription::renew(&self.graph, &session.subscription_id).await {
                        Ok(sub) => {
                            renew_failures = 0;
                            session.renew_at = Instant::now() + sub.renew_in();
                        }
                        Err(Error::Graph { status: 404, .. }) => {
                            tracing::warn!("subscription is gone; subscribing again");
                            if let Err(e) = self.resubscribe(&mut session).await {
                                self.close(session).await;
                                return Ended::Retry(e.to_string());
                            }
                            self.emit(PushEvent::CatchUp).await;
                        }
                        Err(e) => {
                            renew_failures += 1;
                            tracing::warn!(renew_failures, "renewal failed: {e}");
                            // A 59-minute subscription leaves 14 minutes of slack.
                            if renew_failures >= 10 {
                                self.close(session).await;
                                return Ended::Retry(format!("couldn't renew the subscription: {e}"));
                            }
                            session.renew_at = Instant::now() + Duration::from_secs(60);
                        }
                    }
                }
                _ = tailscale_check.tick() => {
                    if let Err(e) = self.options.tailscale.node().await {
                        self.close(session).await;
                        return Ended::Retry(e.to_string());
                    }
                }
                out = funnel_next(&mut session.funnel) => {
                    if let FunnelOutput::Exited(msg) = out {
                        self.close(session).await;
                        return Ended::Retry(msg);
                    }
                }
                power = sleep::next(&mut self.sleep) => {
                    if power == Power::GoingToSleep {
                        self.close(session).await;
                        return Ended::Sleep;
                    }
                }
            }
        }
    }

    /// Replace the subscription, keeping Funnel.
    async fn resubscribe(&mut self, session: &mut Session) -> Result<()> {
        let _ = subscription::delete(&self.graph, &session.subscription_id).await;
        let (path, client_state) = (random::token(18), random::token(24));
        self.listener.expect(Some(Expected {
            path: path.clone(),
            client_state: client_state.clone(),
            subscription_id: None,
        }));
        let sub = subscription::create(
            &self.graph,
            &self.options.user_id,
            &session.public_url,
            &path,
            &client_state,
        )
        .await
        .map_err(explain_subscribe_error)?;
        self.listener.set_subscription_id(&sub.id);
        session.renew_at = Instant::now() + sub.renew_in();
        session.subscription_id = sub.id;
        Ok(())
    }

    /// Delete the subscription, then stop Funnel.
    async fn close(&mut self, session: Session) {
        self.listener.expect(None);
        let delete = subscription::delete(&self.graph, &session.subscription_id);
        match tokio::time::timeout(Duration::from_secs(5), delete).await {
            Ok(Ok(())) => tracing::info!("deleted the subscription"),
            Ok(Err(e)) => tracing::warn!("couldn't delete the subscription: {e}"),
            Err(_) => tracing::warn!("deleting the subscription timed out"),
        }
        if let Some(funnel) = session.funnel {
            funnel.stop().await;
        }
    }

    /// Let the machine sleep, then wait for it to wake. `false` if told to
    /// stop meanwhile.
    async fn sleep_until_resume(&mut self, stop: &mut oneshot::Receiver<()>) -> bool {
        self.status(PushStatus::Sleeping).await;
        if let Some(watcher) = &mut self.sleep {
            watcher.release_lock();
        }
        loop {
            tokio::select! {
                power = sleep::next(&mut self.sleep) => {
                    if power == Power::Resumed {
                        break;
                    }
                }
                _ = &mut *stop => return false,
            }
        }
        if let Some(watcher) = &mut self.sleep {
            watcher.take_lock().await;
        }
        true
    }

    async fn flush_due(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(chat, _)| chat.clone())
            .collect();
        for chat_id in due {
            self.pending.remove(&chat_id);
            self.emit(PushEvent::ChatChanged { chat_id }).await;
        }
    }

    async fn status(&self, status: PushStatus) {
        self.emit(PushEvent::Status(status)).await;
    }

    async fn emit(&self, event: PushEvent) {
        let _ = self.events.send(event).await;
    }
}

fn public_url(node: &Node, funnel_port: u16) -> String {
    if funnel_port == 443 {
        format!("https://{}", node.dns_name)
    } else {
        format!("https://{}:{funnel_port}", node.dns_name)
    }
}

/// Request our own public address so Tailscale has its certificate before
/// Graph's validation request. Any HTTP answer will do.
async fn warm_up(public_url: &str) {
    let Ok(client) = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .timeout(Duration::from_secs(20))
        .build()
    else {
        return;
    };
    let attempts = if cfg!(test) { 1 } else { 3 };
    for attempt in 1..=attempts {
        match client.get(public_url).send().await {
            Ok(_) => return,
            Err(e) => {
                tracing::debug!(attempt, "warm-up request failed: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn explain_subscribe_error(e: Error) -> Error {
    match e {
        Error::Graph {
            status: 400,
            ref message,
            ..
        } if message.to_ascii_lowercase().contains("validation") => Error::Push(format!(
            "Graph couldn't reach this machine through Funnel ({message}). \
                 The public DNS name can take up to 10 minutes to appear the first time"
        )),
        Error::Graph {
            status: 403,
            ref message,
            ..
        } => Error::Push(format!(
            "Graph refused the subscription ({message}); the tenant may not allow chat subscriptions"
        )),
        other => other,
    }
}

fn retry_delay(failures: u32) -> Duration {
    const STEPS: [u64; 6] = [5, 15, 30, 60, 120, 300];
    Duration::from_secs(STEPS[(failures.saturating_sub(1) as usize).min(STEPS.len() - 1)])
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn funnel_next(funnel: &mut Option<FunnelChild>) -> FunnelOutput {
    match funnel {
        Some(child) => child.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer, test_graph};

    #[test]
    fn public_urls() {
        let node = Node {
            dns_name: "laptop.tail1234.ts.net".into(),
        };
        assert_eq!(public_url(&node, 443), "https://laptop.tail1234.ts.net");
        assert_eq!(
            public_url(&node, 8443),
            "https://laptop.tail1234.ts.net:8443"
        );
    }

    /// comrade starts Funnel itself: the approval link reaches the UI, push
    /// goes live once the child's config shows up, and stopping push stops
    /// the child, which is what removes the public address.
    #[tokio::test]
    async fn starts_and_stops_its_own_funnel() {
        use std::os::unix::fs::PermissionsExt;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let (up, args) = (dir.path().join("up"), dir.path().join("args"));
        let funnel_json = format!(
            r#"{{"Foreground":{{"s1":{{"Web":{{"laptop.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:{port}"}}}}}}}},"AllowFunnel":{{"laptop.ts.net:443":true}}}}}}}}"#
        );
        let script = format!(
            r#"#!/bin/sh
case "$1 $2" in
  "status --json") echo '{{"BackendState":"Running","Self":{{"DNSName":"laptop.ts.net."}}}}' ;;
  "funnel status") if [ -f {up} ]; then echo '{funnel_json}'; else echo '{{}}'; fi ;;
  funnel*)
    echo "$@" > {args}
    echo 'Funnel is not enabled on your tailnet. To enable, visit:'
    echo '         https://login.tailscale.com/f/funnel?node=n1'
    sleep 0.3
    touch {up}
    trap 'rm -f {up}; exit 0' TERM
    while true; do sleep 0.05; done ;;
esac
"#,
            up = up.display(),
            args = args.display()
        );
        let bin = dir.path().join("tailscale");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let server = TestServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1.0/subscriptions") => Reply::json(200, r#"{"value":[]}"#),
            ("POST", "/v1.0/subscriptions") => Reply::json(201, r#"{"id":"sub-1"}"#),
            ("DELETE", _) => Reply::status(204),
            _ => Reply::status(404),
        })
        .await;
        let graph = test_graph(&server, &dir).await;
        let (tx, mut rx) = mpsc::channel(16);
        let push = Push::start(
            graph,
            PushOptions {
                user_id: "u1".into(),
                listen_port: port,
                funnel_port: 443,
                tailscale: Tailscale::with_binary(&bin),
            },
            tx,
        );
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(next().await, PushEvent::Status(PushStatus::Connecting));
        assert_eq!(
            next().await,
            PushEvent::Status(PushStatus::ApproveFunnel {
                url: "https://login.tailscale.com/f/funnel?node=n1".into()
            })
        );
        assert!(matches!(
            next().await,
            PushEvent::Status(PushStatus::Live { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            format!("funnel --https=443 --yes {port}")
        );
        assert!(up.exists(), "Funnel is up while push runs");

        push.stop().await;
        assert!(!up.exists(), "stopping push stopped the Funnel child");
    }

    #[test]
    fn retry_schedule() {
        let secs: Vec<u64> = (1..=8).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [5, 15, 30, 60, 120, 300, 300, 300]);
    }

    /// End to end with a fake `tailscale` that reports an existing Funnel,
    /// and a fake Graph: subscribe, receive a notification on the real
    /// listener, get a debounced ChatChanged, and delete the subscription
    /// on stop.
    #[tokio::test]
    async fn subscribes_delivers_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;
        const CHAT: &str = "19:561082c0f3f847a58069deb8eb300807@thread.v2";

        // Pick a free port for the listener up front so the fake tailscale
        // can report a Funnel that forwards to it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tailscale");
        let funnel_json = format!(
            r#"{{"Web":{{"laptop.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:{port}"}}}}}}}},"AllowFunnel":{{"laptop.ts.net:443":true}}}}"#
        );
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  status) echo '{{\"BackendState\":\"Running\",\"Self\":{{\"DNSName\":\"laptop.ts.net.\"}}}}';;\n  funnel) echo '{funnel_json}';;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let created = std::sync::Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
        let seen = created.clone();
        let server = TestServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1.0/subscriptions") => Reply::json(200, r#"{"value":[]}"#),
            ("POST", "/v1.0/subscriptions") => {
                *seen.lock().unwrap() = Some(serde_json::from_str(&req.body).unwrap());
                Reply::json(
                    201,
                    r#"{"id":"sub-1","expirationDateTime":"2030-01-01T00:00:00Z"}"#,
                )
            }
            ("DELETE", "/v1.0/subscriptions/sub-1") => Reply::status(204),
            _ => Reply::status(404),
        })
        .await;
        let graph = test_graph(&server, &dir).await;
        let (tx, mut rx) = mpsc::channel(16);
        let push = Push::start(
            graph,
            PushOptions {
                user_id: "u1".into(),
                listen_port: port,
                funnel_port: 443,
                tailscale: Tailscale::with_binary(&bin),
            },
            tx,
        );

        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(next().await, PushEvent::Status(PushStatus::Connecting));
        assert_eq!(
            next().await,
            PushEvent::Status(PushStatus::Live {
                public_url: "https://laptop.ts.net".into()
            })
        );
        assert_eq!(next().await, PushEvent::CatchUp);

        // Deliver two notifications for the same chat, as Graph would.
        let body = created.lock().unwrap().clone().unwrap();
        let notify_url = body["notificationUrl"].as_str().unwrap();
        assert!(notify_url.starts_with("https://laptop.ts.net/graph/"));
        let local =
            notify_url.replace("https://laptop.ts.net", &format!("http://127.0.0.1:{port}"));
        let client_state = body["clientState"].as_str().unwrap();
        for id in ["1", "2"] {
            let n = format!(
                r#"{{"value":[{{"subscriptionId":"sub-1","clientState":"{client_state}","changeType":"created","resource":"chats('{CHAT}')/messages('{id}')"}}]}}"#
            );
            let resp = reqwest::Client::new()
                .post(&local)
                .body(n)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 202);
        }
        assert_eq!(
            next().await,
            PushEvent::ChatChanged {
                chat_id: CHAT.into()
            }
        );

        push.stop().await;
        let deletes = server
            .requests()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path == "/v1.0/subscriptions/sub-1")
            .count();
        assert_eq!(deletes, 1, "subscription deleted on stop");
        assert!(rx.try_recv().is_err(), "one event for the burst");
    }
}
