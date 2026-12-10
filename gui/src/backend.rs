//! The core's side: a tokio runtime on threads of its own, which keeps
//! GPUI's executor and tokio apart. It starts the core (config, the
//! single-instance lock, sign-in, the cache, live updates) and turns the
//! core's events into [`Update`]s for the window, rendering messages there
//! rather than on the UI thread.

use std::path::PathBuf;
use std::sync::Arc;

use comrade_core::api::{Api, ApiOptions, Event};
use comrade_core::auth::{self, Auth, Endpoints, SecretStore, SignInMethod, SignInPrompt};
use comrade_core::config::{self, Config};
use comrade_core::graph::{Graph, Urls};
use comrade_core::lock::InstanceLock;
use comrade_core::notify::DesktopNotifier;
use comrade_core::paths::Paths;
use comrade_core::push::{PushOptions, Tailscale};
use comrade_core::store::{self, Store};
use comrade_core::{Error, Result};
use tokio::sync::mpsc;

use crate::keys::Keymap;
use crate::model::{self, ChatItem, MessageCache, Messages};

/// Where the chats come from.
#[derive(Debug, Clone)]
pub enum Source {
    /// Your account: the config file, your sign-in, Graph and live updates.
    Account,
    /// A cache file, offline: nothing reaches Teams, and sending fails.
    /// For trying the window out (`examples/demo`).
    Offline {
        database: PathBuf,
        /// Your user ID in that cache.
        me: String,
        /// For the sign-in file and downloaded images. Images in messages
        /// under [`OFFLINE_GRAPH`] show if they're already in `images/`,
        /// named by `comrade_core::open::cache_name`.
        scratch: PathBuf,
    },
}

/// Graph's address when offline: a closed port, so the catch-up sync
/// fails at once.
pub const OFFLINE_GRAPH: &str = "http://127.0.0.1:9/v1.0";

/// What the backend tells the window.
pub enum Update {
    /// Starting up: what it's doing.
    Starting(String),
    /// Sign-in needed: what to tell you, and the address to open.
    SignIn {
        text: String,
        url: String,
    },
    /// Couldn't start; the window shows why.
    Failed(String),
    /// The window's keys, from the config file.
    Keys(Keymap),
    /// The core runs.
    Ready {
        api: Api,
        notifier: Option<Arc<DesktopNotifier>>,
    },
    Chats(Vec<ChatItem>),
    Messages(Messages),
    /// Every other event from the core, as it is.
    Core(Event),
    /// SIGTERM, SIGINT or SIGHUP: close the window and stop.
    Quit,
}

/// The runtime the core runs on.
pub struct Backend {
    runtime: tokio::runtime::Runtime,
}

impl Backend {
    pub fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("comrade-core")
            .enable_all()
            .build()?;
        Ok(Self { runtime })
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }
}

/// Start the core from `source` on `runtime`. What happens comes out of the
/// receiver; it ends after the core has stopped.
pub fn start(source: Source, runtime: &tokio::runtime::Handle) -> mpsc::UnboundedReceiver<Update> {
    let (tx, rx) = mpsc::unbounded_channel();
    runtime.spawn(watch_signals(tx.clone()));
    runtime.spawn(async move {
        let started = match &source {
            Source::Account => account(&tx).await,
            Source::Offline {
                database,
                me,
                scratch,
            } => offline(database, me, scratch),
        };
        match started {
            Ok(Started {
                api,
                events,
                notifier,
                lock,
            }) => {
                let _ = tx.send(Update::Ready { api, notifier });
                forward(events, &tx).await;
                // Held until the core has stopped.
                drop(lock);
            }
            Err(e) => {
                let mut text = e.to_string();
                if let Some(hint) = auth::hint(&e) {
                    text = format!("{text}\n\n{hint}");
                }
                let _ = tx.send(Update::Failed(text));
            }
        }
    });
    rx
}

struct Started {
    api: Api,
    events: mpsc::UnboundedReceiver<Event>,
    notifier: Option<Arc<DesktopNotifier>>,
    lock: Option<InstanceLock>,
}

/// Your account, as `comrade` in the terminal would open it.
async fn account(tx: &mpsc::UnboundedSender<Update>) -> Result<Started> {
    let starting = |what: &str| {
        let _ = tx.send(Update::Starting(what.to_owned()));
    };
    let paths = Paths::from_env()?;
    let Some(config) = Config::load(&paths.config_file())? else {
        return Err(Error::Config(format!(
            "comrade isn't set up yet. Run `comrade init` in a terminal, set {} and {}, \
             or create {} with client_id and tenant_id.",
            config::ENV_CLIENT_ID,
            config::ENV_TENANT_ID,
            paths.config_file().display()
        )));
    };
    // First, so a mistake in them stops it here.
    let keys = Keymap::new(&config.keys.gui).map_err(Error::Config)?;
    let _ = tx.send(Update::Keys(keys));
    let lock = InstanceLock::acquire(&paths.lock_file())?;
    let http = comrade_core::http_client()?;
    let secrets =
        SecretStore::open(&config.tenant_id, &config.client_id, &paths.token_file()).await;
    let auth = Arc::new(
        Auth::new(
            http.clone(),
            Endpoints::entra(&config.tenant_id),
            &config.client_id,
            secrets,
        )
        .with_presence(config.presence),
    );
    let graph = Graph::new(http, auth.clone());

    // Offline is fine: the window works from the cache.
    starting("Signing in…");
    if let Err(Error::AuthRequired(why)) = auth.access_token().await {
        starting(&format!("Sign-in needed ({why})."));
        auth.sign_in(SignInMethod::for_this_session(), |prompt| {
            let (text, url) = match prompt {
                SignInPrompt::Browser { url, opened: true } => (
                    "Your browser opened to sign in. If nothing appeared, open:".to_owned(),
                    url.to_owned(),
                ),
                SignInPrompt::Browser { url, opened: false } => (
                    "Open this address in a browser on this machine to sign in:".to_owned(),
                    url.to_owned(),
                ),
                SignInPrompt::DeviceCode {
                    message,
                    verification_uri,
                    ..
                } => (message.to_owned(), verification_uri.to_owned()),
            };
            let _ = tx.send(Update::SignIn { text, url });
        })
        .await?;
    }

    starting("Opening the cache…");
    let store = Store::open(&paths.database())?;
    let me = my_user_id(&graph, &store).await?;
    let push = PushOptions {
        user_id: me.clone(),
        listen_port: config.listen_port,
        funnel_port: config.funnel_port,
        tailscale: Tailscale::default(),
    };
    let notifier = if config.notifications {
        DesktopNotifier::connect().await.map(Arc::new)
    } else {
        None
    };
    let (api, events) = Api::start(
        graph,
        store,
        ApiOptions {
            user_id: me,
            push: Some(push),
            images_dir: paths.images_dir(),
            presence: config.presence,
        },
    );
    Ok(Started {
        api,
        events,
        notifier,
        lock: Some(lock),
    })
}

/// Your user ID: from Graph, or from the cache when offline.
async fn my_user_id(graph: &Graph, store: &Store) -> Result<String> {
    match graph.me().await {
        Ok(me) => {
            let id = me.id.clone();
            store.call(move |c| store::kv_set(c, "me", &id)).await?;
            Ok(me.id)
        }
        Err(e @ Error::Http(_)) => store.call(|c| store::kv_get(c, "me")).await?.ok_or(e),
        Err(e) => Err(e),
    }
}

/// A cache file with Graph out of reach: everything comes from the file.
fn offline(database: &std::path::Path, me: &str, scratch: &std::path::Path) -> Result<Started> {
    let nowhere = OFFLINE_GRAPH.trim_end_matches("/v1.0");
    let http = comrade_core::http_client()?;
    let auth = Arc::new(Auth::new(
        http.clone(),
        Endpoints::under(nowhere),
        "offline",
        SecretStore::file_only(&scratch.join("refresh-token")),
    ));
    let graph = Graph::with_urls(http, auth, Urls::new(OFFLINE_GRAPH));
    let store = Store::open(database)?;
    let (api, events) = Api::start(
        graph,
        store,
        ApiOptions {
            user_id: me.to_owned(),
            push: None,
            images_dir: scratch.join("images"),
            // Nothing to tell, offline.
            presence: false,
        },
    );
    Ok(Started {
        api,
        events,
        notifier: None,
        lock: None,
    })
}

/// Pass the core's events on, with the chat list and messages ready to
/// draw.
async fn forward(mut events: mpsc::UnboundedReceiver<Event>, tx: &mpsc::UnboundedSender<Update>) {
    let mut cache = MessageCache::default();
    while let Some(event) = events.recv().await {
        let update = match event {
            Event::Chats(chats) => Update::Chats(model::chat_items(&chats)),
            Event::Messages(messages) => Update::Messages(cache.messages(&messages)),
            other => Update::Core(other),
        };
        if tx.send(update).is_err() {
            break;
        }
    }
}

/// Close the window on SIGTERM, SIGINT or SIGHUP, so the core can delete
/// its subscription on the way out.
async fn watch_signals(tx: mpsc::UnboundedSender<Update>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hup.recv() => {}
    }
    let _ = tx.send(Update::Quit);
}
