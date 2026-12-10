//! Your presence in Teams: Available while comrade runs, Away while your
//! desktop session is idle or locked, and the status you choose.
//!
//! comrade keeps a presence session of its own (`setPresence`, with the
//! app's client ID as the session ID), which Teams combines with your other
//! clients' sessions. An Available session fades to Away after five
//! minutes unless it's set again, so comrade sets it every four minutes
//! while you're there, and an Away one every 50 minutes (each lasts an
//! hour). Quitting ends the session, and so does sleep: comrade holds a
//! logind "delay" lock, as push does, to end it before the machine sleeps.
//!
//! The status you choose (`setUserPreferredPresence`) wins over every
//! session. Teams keeps it for a day (Busy, Do not disturb) or a week (the
//! others), and comrade remembers it as long. Graph can't say what you
//! chose in another client, so comrade shows only what it set.
//!
//! Whether you're away comes from logind: the session's `IdleHint` (GNOME
//! and KDE set it; swayidle's `idlehint` does too) and `LockedHint`.
//! Without logind you're Available while comrade runs.

use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::api::{Event, PresenceStatus, Status};
use crate::auth::PRESENCE_SCOPE;
use crate::graph::Graph;
use crate::push::sleep::{self, Power, SleepWatcher};
use crate::store::{self, Store};
use crate::{Error, Result, timestamp};

/// How often comrade checks whether you're idle.
const CHECK: Duration = Duration::from_secs(30);
/// Each session update lasts this long; Teams shows you Offline after it
/// if comrade can't set it again.
const SESSION_LIFE: &str = "PT1H";
/// Set an Available session again this often: it fades after five minutes.
const AVAILABLE_EVERY: Duration = Duration::from_secs(4 * 60);
/// Set an Away session again this often, before it ends.
const AWAY_EVERY: Duration = Duration::from_secs(50 * 60);
/// Longest wait before trying again after Graph refused.
const MAX_RETRY: Duration = Duration::from_secs(10 * 60);
/// Where the chosen status is kept: `"DoNotDisturb 1765000000000"`, the
/// status and when Teams lets it go (epoch ms).
const KV_CHOSEN: &str = "presence_chosen";

/// The running presence task.
pub(crate) struct Presence {
    tx: mpsc::UnboundedSender<Msg>,
    task: tokio::task::JoinHandle<()>,
}

enum Msg {
    Choose(Option<Status>),
    SignedIn,
}

impl Presence {
    pub fn start(
        graph: Graph,
        store: Store,
        user_id: String,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(graph, store, user_id, events, rx));
        Self { tx, task }
    }

    /// Choose a status, or go back to automatic (`None`).
    pub fn choose(&self, status: Option<Status>) {
        let _ = self.tx.send(Msg::Choose(status));
    }

    /// You signed in again: maybe with the permission this time.
    pub fn signed_in(&self) {
        let _ = self.tx.send(Msg::SignedIn);
    }

    /// End comrade's session, so Teams stops counting it. Waits at most
    /// four seconds.
    pub async fn stop(self) {
        let Self { tx, mut task } = self;
        drop(tx);
        if tokio::time::timeout(Duration::from_secs(4), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

/// What comrade's session says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    Available,
    Away,
}

impl Session {
    fn name(self) -> &'static str {
        match self {
            Session::Available => "Available",
            Session::Away => "Away",
        }
    }

    fn every(self) -> Duration {
        match self {
            Session::Available => AVAILABLE_EVERY,
            Session::Away => AWAY_EVERY,
        }
    }
}

struct State {
    graph: Graph,
    store: Store,
    me: String,
    events: mpsc::UnboundedSender<Event>,
    /// The token has `Presence.ReadWrite`.
    allowed: bool,
    chosen: Option<Status>,
    away: bool,
    asleep: bool,
    /// What the session was last set to, and when.
    sent: Option<(Session, Instant)>,
    /// After a failure, not before this.
    retry_at: Option<Instant>,
    retry_wait: Duration,
    /// What the frontend was last told.
    shown: Option<PresenceStatus>,
}

async fn run(
    graph: Graph,
    store: Store,
    me: String,
    events: mpsc::UnboundedSender<Event>,
    mut rx: mpsc::UnboundedReceiver<Msg>,
) {
    let chosen = store
        .call(|c| store::kv_get(c, KV_CHOSEN))
        .await
        .ok()
        .flatten()
        .and_then(|saved| restore_chosen(&saved, timestamp::now_ms()));
    let mut state = State {
        graph,
        store,
        me,
        events,
        allowed: false,
        chosen,
        away: false,
        asleep: false,
        sent: None,
        retry_at: None,
        retry_wait: CHECK,
        shown: None,
    };
    state.check_allowed().await;
    let idle = Idle::connect().await;
    let mut power = SleepWatcher::start("End your Teams presence before sleep").await;
    let mut tick = tokio::time::interval(CHECK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                None => break,
                Some(Msg::Choose(status)) => state.choose(status).await,
                Some(Msg::SignedIn) => {
                    state.retry_at = None;
                    state.check_allowed().await;
                }
            },
            change = sleep::next(&mut power) => match change {
                Power::GoingToSleep => {
                    state.asleep = true;
                    state.end_session().await;
                    if let Some(watcher) = &mut power {
                        watcher.release_lock();
                    }
                }
                Power::Resumed => {
                    state.asleep = false;
                    if let Some(watcher) = &mut power {
                        watcher.take_lock().await;
                    }
                }
            },
            _ = tick.tick() => {
                if let Some(idle) = &idle {
                    state.away = idle.is_idle().await;
                }
            }
        }
        state.keep_up().await;
    }
    state.end_session().await;
}

impl State {
    async fn check_allowed(&mut self) {
        // The token response says what was granted; renew it if there's
        // none yet. Offline, try anyway: Graph will say.
        let auth = self.graph.auth();
        if auth.has_scope(PRESENCE_SCOPE).is_none() {
            let _ = auth.access_token().await;
        }
        self.allowed = auth.has_scope(PRESENCE_SCOPE).unwrap_or(true);
        self.show();
    }

    fn show(&mut self) {
        let status = if !self.allowed {
            PresenceStatus::NeedsSignIn
        } else {
            PresenceStatus::Set {
                chosen: self.chosen,
                away: self.away,
            }
        };
        self.show_status(status);
    }

    fn show_status(&mut self, status: PresenceStatus) {
        if self.shown.as_ref() != Some(&status) {
            self.shown = Some(status.clone());
            let _ = self.events.send(Event::Presence(status));
        }
    }

    /// Set the session again if it's due, or changed.
    async fn keep_up(&mut self) {
        if !self.allowed || self.asleep {
            return;
        }
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let want = if self.away {
            Session::Away
        } else {
            Session::Available
        };
        let due = self
            .sent
            .is_none_or(|(sent, at)| sent != want || at.elapsed() >= sent.every());
        if !due {
            return;
        }
        let result = set_session(&self.graph, &self.me, want).await;
        match result {
            Ok(()) => {
                self.sent = Some((want, Instant::now()));
                self.retry_at = None;
                self.retry_wait = CHECK;
                self.show();
            }
            Err(e) => self.failed(e),
        }
    }

    fn failed(&mut self, e: Error) {
        tracing::warn!("setting your presence failed: {e}");
        if matches!(e, Error::Graph { status: 403, .. }) {
            self.allowed = false;
            self.show();
            return;
        }
        self.retry_at = Some(Instant::now() + self.retry_wait);
        self.retry_wait = (self.retry_wait * 2).min(MAX_RETRY);
        self.show_status(PresenceStatus::Failed {
            reason: e.to_string(),
        });
    }

    async fn choose(&mut self, status: Option<Status>) {
        if !self.allowed {
            self.show();
            return;
        }
        let result = set_chosen(&self.graph, &self.me, status).await;
        match result {
            Ok(()) => {
                self.chosen = status;
                let saved = status.map(|s| save_chosen(s, timestamp::now_ms()));
                let _ = self
                    .store
                    .call(move |c| store::kv_set(c, KV_CHOSEN, saved.as_deref().unwrap_or("")))
                    .await;
                self.show();
            }
            Err(e) => {
                tracing::warn!("setting your status failed: {e}");
                if matches!(e, Error::Graph { status: 403, .. }) {
                    self.allowed = false;
                    self.show();
                } else {
                    let _ = self
                        .events
                        .send(Event::Error(format!("Couldn't set your status: {e}")));
                }
            }
        }
    }

    /// Tell Teams comrade's session is over.
    async fn end_session(&mut self) {
        if self.sent.take().is_none() {
            return;
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Clear<'a> {
            session_id: &'a str,
        }
        let url = self.graph.urls.presence(&self.me, "clearPresence");
        let body = Clear {
            session_id: self.graph.auth().client_id(),
        };
        let clear = self.graph.post_no_content(&url, &body);
        match tokio::time::timeout(Duration::from_secs(3), clear).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::info!("ending the presence session failed: {e}"),
            Err(_) => tracing::info!("ending the presence session timed out"),
        }
    }
}

async fn set_session(graph: &Graph, me: &str, session: Session) -> Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SetPresence<'a> {
        session_id: &'a str,
        availability: &'a str,
        activity: &'a str,
        expiration_duration: &'a str,
    }
    let body = SetPresence {
        session_id: graph.auth().client_id(),
        availability: session.name(),
        activity: session.name(),
        expiration_duration: SESSION_LIFE,
    };
    graph
        .post_no_content(&graph.urls.presence(me, "setPresence"), &body)
        .await
}

async fn set_chosen(graph: &Graph, me: &str, status: Option<Status>) -> Result<()> {
    #[derive(Serialize)]
    struct Preferred<'a> {
        availability: &'a str,
        activity: &'a str,
    }
    match status {
        Some(status) => {
            let (availability, activity) = status.graph();
            graph
                .post_no_content(
                    &graph.urls.presence(me, "setUserPreferredPresence"),
                    &Preferred {
                        availability,
                        activity,
                    },
                )
                .await
        }
        None => {
            graph
                .post_empty(&graph.urls.presence(me, "clearUserPreferredPresence"))
                .await
        }
    }
}

/// `"DoNotDisturb 1765000000000"`: the status and when Teams lets it go.
fn save_chosen(status: Status, now_ms: i64) -> String {
    let day = 24 * 60 * 60 * 1000;
    let days = match status {
        Status::Busy | Status::DoNotDisturb => 1,
        _ => 7,
    };
    format!("{status:?} {}", now_ms + days * day)
}

fn restore_chosen(saved: &str, now_ms: i64) -> Option<Status> {
    let (name, until) = saved.split_once(' ')?;
    let until: i64 = until.parse().ok()?;
    if until <= now_ms {
        return None;
    }
    Status::ALL.into_iter().find(|s| format!("{s:?}") == name)
}

// ------------------------------------------------------------ logind

#[zbus::proxy(
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/user/self",
    interface = "org.freedesktop.login1.User"
)]
trait User {
    /// The user's graphical session, or `("", "/")` without one.
    #[zbus(property)]
    fn display(&self) -> zbus::Result<(String, zbus::OwnedObjectPath)>;
}

#[zbus::proxy(
    default_service = "org.freedesktop.login1",
    interface = "org.freedesktop.login1.Session"
)]
trait Session {
    #[zbus(property)]
    fn idle_hint(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
}

/// Whether your desktop session is idle or locked, as logind says.
struct Idle {
    session: SessionProxy<'static>,
}

impl Idle {
    /// Your graphical session, or the one comrade runs in; `None` without
    /// logind.
    async fn connect() -> Option<Self> {
        let result: zbus::Result<Self> = async {
            let bus = zbus::Connection::system().await?;
            let user = UserProxy::new(&bus).await?;
            let path = match user.display().await {
                Ok((_, path)) if path.as_str() != "/" => path.into_inner(),
                _ => zbus::ObjectPath::try_from("/org/freedesktop/login1/session/auto")?,
            };
            let session = SessionProxy::builder(&bus)
                .path(path)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            Ok(Self { session })
        }
        .await;
        match result {
            Ok(idle) => Some(idle),
            Err(e) => {
                tracing::info!("not watching for an idle desktop: {e}");
                None
            }
        }
    }

    async fn is_idle(&self) -> bool {
        let idle = self.session.idle_hint().await.unwrap_or(false);
        let locked = self.session.locked_hint().await.unwrap_or(false);
        idle || locked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_status_lasts_as_long_as_in_teams() {
        let now = 1_765_000_000_000;
        let day = 24 * 60 * 60 * 1000;
        let saved = save_chosen(Status::DoNotDisturb, now);
        assert_eq!(saved, format!("DoNotDisturb {}", now + day));
        assert_eq!(
            restore_chosen(&saved, now + day - 1),
            Some(Status::DoNotDisturb)
        );
        assert_eq!(restore_chosen(&saved, now + day), None);
        let saved = save_chosen(Status::BeRightBack, now);
        assert_eq!(
            restore_chosen(&saved, now + 6 * day),
            Some(Status::BeRightBack)
        );
        for bad in ["", "Nope 99999999999999", "Away soon"] {
            assert_eq!(restore_chosen(bad, now), None, "{bad:?}");
        }
    }
}
