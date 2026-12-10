//! Laptop sleep, through logind.
//!
//! comrade holds a "delay" inhibitor lock. When logind announces sleep
//! (`PrepareForSleep(true)`), push deletes the subscription and stops Funnel,
//! then releases the lock so the machine can sleep; logind waits at most
//! `InhibitDelayMaxSec` (5 s by default). After resume
//! (`PrepareForSleep(false)`) push takes the lock again and starts over.
//! Without this, Graph's deliveries fail during sleep and Graph may then
//! delay notifications to this address by 10 minutes for a while.

use futures_util::StreamExt;

#[zbus::proxy(
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1",
    interface = "org.freedesktop.login1.Manager"
)]
trait Manager {
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<zbus::OwnedFd>;

    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

pub(crate) struct SleepWatcher {
    proxy: ManagerProxy<'static>,
    signals: PrepareForSleepStream,
    lock: Option<zbus::OwnedFd>,
    /// What the lock is for, as `systemd-inhibit --list` shows it.
    why: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Power {
    GoingToSleep,
    Resumed,
}

impl SleepWatcher {
    /// `None` without a system bus or logind (containers, some SSH hosts);
    /// push then just doesn't react to sleep. `why` says what comrade does
    /// before sleep.
    pub async fn start(why: &'static str) -> Option<Self> {
        let result: zbus::Result<Self> = async {
            let connection = zbus::Connection::system().await?;
            let proxy = ManagerProxy::new(&connection).await?;
            let signals = proxy.receive_prepare_for_sleep().await?;
            let mut watcher = Self {
                proxy,
                signals,
                lock: None,
                why,
            };
            watcher.take_lock().await;
            Ok(watcher)
        }
        .await;
        match result {
            Ok(watcher) => Some(watcher),
            Err(e) => {
                tracing::info!("not watching for sleep: {e}");
                None
            }
        }
    }

    /// Ask logind to wait for us before sleeping.
    pub async fn take_lock(&mut self) {
        if self.lock.is_some() {
            return;
        }
        match self
            .proxy
            .inhibit("sleep", "comrade", self.why, "delay")
            .await
        {
            Ok(fd) => self.lock = Some(fd),
            Err(e) => tracing::warn!("couldn't take the sleep inhibitor lock: {e}"),
        }
    }

    /// Let the machine sleep.
    pub fn release_lock(&mut self) {
        self.lock = None;
    }

    /// The next sleep or resume. Pending forever if logind goes away.
    pub async fn next(&mut self) -> Power {
        loop {
            let Some(signal) = self.signals.next().await else {
                return std::future::pending().await;
            };
            match signal.args() {
                Ok(args) if args.start => return Power::GoingToSleep,
                Ok(_) => return Power::Resumed,
                Err(e) => tracing::warn!("bad PrepareForSleep signal: {e}"),
            }
        }
    }
}

/// The next sleep or resume, or never without a watcher.
pub(crate) async fn next(watcher: &mut Option<SleepWatcher>) -> Power {
    match watcher {
        Some(w) => w.next().await,
        None => std::future::pending().await,
    }
}
