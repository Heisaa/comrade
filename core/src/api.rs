//! The handle frontends use: send [`Command`]s, receive [`Event`]s.
//!
//! The core runs as one task that owns the sync state. Fetches run as
//! their own tasks (at most [`MAX_FETCHES`] at a time, never two for the
//! same chat) and report back to it, so the frontend never waits on Graph.
//! `Command` and `Event` are serializable so the core can move into its own
//! process later.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::auth::{SignInMethod, SignInPrompt};
use crate::graph::Graph;
use crate::presence::Presence;
use crate::push::{Push, PushEvent, PushOptions, PushStatus};
use crate::store::{self, ChatSummary, MessageRow, Store};
use crate::{Error, Result, html, open, sync, timestamp};

/// Chats fetched at the same time. Graph allows one request per second per
/// chat, so parallel fetches are for different chats.
const MAX_FETCHES: usize = 4;
/// Messages shown when a chat opens, and added per "load older".
const PAGE: u32 = 50;
/// Search results returned at most.
const SEARCH_LIMIT: u32 = 200;
/// Messages shown above a search hit.
const SEARCH_CONTEXT: u32 = 5;
/// How long typing a name has to pause before Graph is asked.
const PEOPLE_PAUSE: Duration = Duration::from_millis(300);
/// The most characters of a quoted message's text kept for its preview,
/// when comrade takes it from the message itself.
const QUOTE_PREVIEW: usize = 300;

pub struct ApiOptions {
    /// Your Entra user ID, from `GET /me`.
    pub user_id: String,
    /// Live updates; `None` runs without them.
    pub push: Option<PushOptions>,
    /// Where images from messages are downloaded to open them.
    pub images_dir: PathBuf,
    /// Show you as Available in Teams while comrade runs, and let you set
    /// your status.
    pub presence: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Run a catch-up sync.
    Refresh,
    /// Show a chat: cached messages at once, then fresh ones from Graph.
    OpenChat { chat_id: String },
    /// Show a chat from a little before this message on (a search hit).
    ShowMessage { chat_id: String, message_id: String },
    /// Show the page before the oldest message shown.
    LoadOlder { chat_id: String },
    /// Search cached messages; answered with [`Event::SearchResults`].
    Search { query: String },
    /// Mark a chat read, in Teams too.
    MarkRead { chat_id: String },
    /// Mark a chat unread, in Teams too: its newest message from someone
    /// else counts as unread again.
    MarkUnread { chat_id: String },
    /// Open a link in the browser, or download an image from a message and
    /// open it in the image viewer. Answered with [`Event::Opened`].
    Open { url: String },
    /// Download an image from a message to show it there, if it isn't
    /// already: Teams' own, and GIFs from Giphy. Answered with
    /// [`Event::ImageFetched`].
    FetchImage { url: String },
    /// Add your reaction to a message (`on`), or take it away. It shows at
    /// once, and goes again if Teams refuses (with [`Event::Error`]).
    React {
        chat_id: String,
        message_id: String,
        emoji: String,
        on: bool,
    },
    /// Send a plain-text message. `local_id` comes back in
    /// [`Event::Sent`]. Messages are sent one at a time, in order.
    Send {
        chat_id: String,
        text: String,
        local_id: u64,
        /// The id of a message in the chat to quote above the text: a
        /// reply, as Teams' "Reply" sends.
        quote: Option<String>,
        /// People the text mentions, each written `@` and their name.
        mentions: Vec<Person>,
        /// Images under the text.
        pictures: Vec<Picture>,
    },
    /// Change the text of one of your messages (see [`edit_draft`]). It
    /// keeps what it quotes and its files. Sent in turn with
    /// [`Command::Send`]s, and answered the same way, with
    /// [`Event::Sent`].
    Edit {
        chat_id: String,
        message_id: String,
        text: String,
        local_id: u64,
        mentions: Vec<Person>,
    },
    /// Delete one of your messages; [`Event::Error`] if Teams refuses.
    Delete { chat_id: String, message_id: String },
    /// Bring back one of your messages you deleted.
    Undelete { chat_id: String, message_id: String },
    /// Find people to chat with or mention: those comrade knows at once,
    /// then your organization's too, in [`Event::People`]. Send it as the
    /// query changes; an empty one stops.
    FindPeople { query: String },
    /// Start a chat with these people (one-on-one with one, a group chat
    /// with more), or find the one-on-one chat you have. Answered with
    /// [`Event::ChatStarted`].
    StartChat {
        people: Vec<Person>,
        /// A group chat's name.
        topic: Option<String>,
    },
    /// Choose your status in Teams, or go back to automatic (`None`):
    /// Available while comrade runs, Away while your desktop is idle.
    SetStatus(Option<Status>),
    /// Sign in again, in the browser (or with a device code over SSH):
    /// after [`Event::SignedOut`], or to allow setting your presence.
    /// Answered with [`Event::SignInPrompt`] and then
    /// [`Event::SignedIn`].
    SignIn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// Every chat, most recent first. Sent whenever something changes.
    Chats(Vec<ChatSummary>),
    /// The open chat's messages. Sent whenever they change.
    Messages(ChatMessages),
    Push(PushStatus),
    Sync(SyncStatus),
    /// A message from [`Command::Send`] was sent, or `error` says why not.
    Sent {
        local_id: u64,
        chat_id: String,
        error: Option<String>,
    },
    /// A [`Command::Open`] is done, or `error` says why it failed.
    Opened {
        url: String,
        error: Option<String>,
    },
    /// The file a [`Command::FetchImage`] downloaded, or why it couldn't.
    ImageFetched {
        url: String,
        result: std::result::Result<PathBuf, String>,
    },
    /// Messages matching `query`, newest first.
    SearchResults {
        query: String,
        results: Vec<SearchResult>,
    },
    /// New messages from others arrived live: worth a desktop
    /// notification, unless you're looking at that chat.
    Notify(Notification),
    /// The sign-in is gone (revoked, expired, or signed out elsewhere):
    /// nothing reaches Graph until you sign in again. Says why.
    SignedOut(String),
    /// People matching the query of a [`Command::FindPeople`]: those
    /// comrade knows first, then others in your organization. `complete`
    /// once the organization was searched too (or couldn't be, `error`).
    People {
        query: String,
        people: Vec<Person>,
        complete: bool,
        error: Option<String>,
    },
    /// The chat a [`Command::StartChat`] started (or found), to open it;
    /// or why it couldn't.
    ChatStarted(std::result::Result<String, String>),
    /// What comrade tells Teams your presence is.
    Presence(PresenceStatus),
    /// Sign in at this address: the browser opened to it, or (with a
    /// device code) enter the code `text` gives there.
    SignInPrompt {
        text: String,
        url: String,
    },
    /// Signed in again, or `Err` with why not.
    SignedIn(std::result::Result<(), String>),
    /// Something failed that you should know about.
    Error(String),
}

/// Someone in your organization: a chat's member, a mention, someone to
/// start a chat with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    /// Their Entra user ID.
    pub user_id: String,
    /// Their display name. A mention of them is written `@` and this.
    pub name: String,
    pub email: Option<String>,
}

/// An image to send with a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    /// A PNG, JPEG or GIF file, at most [`sync::MAX_PICTURE`] bytes.
    pub bytes: Vec<u8>,
    /// Width and height in pixels, if known: Teams shows it that size, or
    /// smaller.
    pub size: Option<(u32, u32)>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Picture")
            .field("bytes", &self.bytes.len())
            .field("size", &self.size)
            .finish()
    }
}

/// One of your messages as the compose box takes it, to edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// Plain text, with mentions written `@Name`.
    pub text: String,
    /// Who the text mentions.
    pub mentions: Vec<Person>,
}

/// The text of one of your messages to edit, with its mentions as you'd
/// type them. Formatting such as bold and lists becomes plain text.
pub fn edit_draft(row: &MessageRow) -> Draft {
    let (text, people) = html::to_editable(&row.body_html, |id| {
        row.mentions
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.user_id.clone())
    });
    Draft {
        text,
        mentions: people
            .into_iter()
            .map(|(user_id, name)| Person {
                user_id,
                name,
                email: None,
            })
            .collect(),
    }
}

/// A status you can choose in Teams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Available,
    Busy,
    DoNotDisturb,
    BeRightBack,
    /// "Appear away".
    Away,
    /// "Appear offline".
    Offline,
}

impl Status {
    /// In the order Teams lists them.
    pub const ALL: [Status; 6] = [
        Status::Available,
        Status::Busy,
        Status::DoNotDisturb,
        Status::BeRightBack,
        Status::Away,
        Status::Offline,
    ];

    /// As Teams' status menu names it.
    pub fn label(self) -> &'static str {
        match self {
            Status::Available => "Available",
            Status::Busy => "Busy",
            Status::DoNotDisturb => "Do not disturb",
            Status::BeRightBack => "Be right back",
            Status::Away => "Appear away",
            Status::Offline => "Appear offline",
        }
    }

    /// `availability` and `activity` for `setUserPreferredPresence`.
    pub(crate) fn graph(self) -> (&'static str, &'static str) {
        match self {
            Status::Available => ("Available", "Available"),
            Status::Busy => ("Busy", "Busy"),
            Status::DoNotDisturb => ("DoNotDisturb", "DoNotDisturb"),
            Status::BeRightBack => ("BeRightBack", "BeRightBack"),
            Status::Away => ("Away", "Away"),
            Status::Offline => ("Offline", "OffWork"),
        }
    }
}

/// Your presence, as comrade sets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresenceStatus {
    /// Your sign-in doesn't allow setting it: sign in again
    /// ([`Command::SignIn`]) and accept the new permission.
    NeedsSignIn,
    /// Teams shows you as `chosen`, if you chose a status; otherwise as
    /// Available, or Away (`away`) while your desktop is idle or locked.
    Set { chosen: Option<Status>, away: bool },
    /// Teams refused just now; comrade tries again in a while.
    Failed { reason: String },
}

impl PresenceStatus {
    /// "Available", "Away", "Do not disturb"…; `None` unless set.
    pub fn label(&self) -> Option<&'static str> {
        match self {
            PresenceStatus::Set {
                chosen: Some(status),
                ..
            } => Some(match status {
                Status::Away => "Away",
                Status::Offline => "Offline",
                status => status.label(),
            }),
            PresenceStatus::Set { away: true, .. } => Some("Away"),
            PresenceStatus::Set { away: false, .. } => Some("Available"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub hit: store::SearchHit,
    pub chat_title: String,
    /// Sent by you.
    pub mine: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub chat_id: String,
    /// "Robin Kline", or "Robin Kline · Release planning" in a group;
    /// "Robin Kline mentioned you" when one of the messages does.
    pub summary: String,
    /// The newest messages' text, plain.
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessages {
    pub chat_id: String,
    /// Oldest first.
    pub messages: Vec<Message>,
    /// The chat's first message is included.
    pub at_start: bool,
    /// Older messages are on their way.
    pub loading_older: bool,
    /// The chat's members but you, by name: who you can mention.
    pub members: Vec<Person>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub row: MessageRow,
    /// A system event in words.
    pub event_text: Option<String>,
    /// You sent it.
    pub mine: bool,
    /// The body's `<at>` tags that mention you (or everyone).
    pub mentions_you: Vec<i64>,
    /// The message it replies to, quoted above its text.
    pub quote: Option<Quoted>,
    /// Its reactions, one entry per emoji, in the order they were first
    /// used.
    pub reactions: Vec<Reactions>,
    /// Yours, and comrade can edit it: not deleted, and without images
    /// (which an edit would lose).
    pub can_edit: bool,
    /// Yours and not deleted. Deleted, yours can be brought back
    /// ([`Command::Undelete`]).
    pub can_delete: bool,
}

/// Everyone's reactions to a message with one emoji.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reactions {
    /// The emoji, or a custom reaction's name.
    pub emoji: String,
    /// Who reacted with it, in the order they did: "You" for you,
    /// "Someone" when the cache doesn't know the name.
    pub names: Vec<String>,
    /// You're one of them.
    pub mine: bool,
}

/// The message a reply quotes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quoted {
    /// Its id; `None` if Teams didn't say.
    pub message_id: Option<String>,
    /// Who wrote it; `None` if Teams didn't say.
    pub sender: Option<String>,
    /// You wrote it.
    pub mine: bool,
    /// Its text in short, on one line.
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncStatus {
    /// `done` of `total` chats fetched; `total` is 0 while listing chats.
    Running {
        done: usize,
        total: usize,
    },
    /// Finished at `at` (epoch ms); `failed` chats couldn't be fetched.
    Done {
        at: i64,
        failed: usize,
    },
    Failed {
        reason: String,
    },
}

/// Sends commands to the core, as [`Api::send`] does.
#[derive(Clone)]
pub struct CommandSender(mpsc::WeakUnboundedSender<Command>);

impl CommandSender {
    pub fn send(&self, command: Command) {
        if let Some(commands) = self.0.upgrade() {
            let _ = commands.send(command);
        }
    }
}

/// The running core.
pub struct Api {
    commands: mpsc::UnboundedSender<Command>,
    task: tokio::task::JoinHandle<()>,
}

impl Api {
    /// Start the core on the current tokio runtime. It sends the cached
    /// chat list at once, then runs a catch-up sync.
    pub fn start(
        graph: Graph,
        store: Store,
        options: ApiOptions,
    ) -> (Self, mpsc::UnboundedReceiver<Event>) {
        Self::start_with(graph, store, options, Hooks::default())
    }

    /// Like `start`, with change notifications fed in by a test.
    #[cfg(test)]
    fn start_with_fake_push(
        graph: Graph,
        store: Store,
        options: ApiOptions,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<Event>,
        mpsc::Sender<PushEvent>,
    ) {
        let (tx, rx) = mpsc::channel(64);
        let hooks = Hooks {
            fake_push: Some(rx),
            ..Hooks::default()
        };
        let (api, events) = Self::start_with(graph, store, options, hooks);
        (api, events, tx)
    }

    /// Like `start`, with what `Command::Open` would open sent to a test.
    #[cfg(test)]
    fn start_recording_opens(
        graph: Graph,
        store: Store,
        options: ApiOptions,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<Event>,
        mpsc::UnboundedReceiver<open::Opening>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let hooks = Hooks {
            opened: Some(tx),
            ..Hooks::default()
        };
        let (api, events) = Self::start_with(graph, store, options, hooks);
        (api, events, rx)
    }

    fn start_with(
        graph: Graph,
        store: Store,
        options: ApiOptions,
        hooks: Hooks,
    ) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let core = Core {
            graph,
            store,
            me: options.user_id.clone(),
            events,
            done_tx,
            open: None,
            fetches: Fetches::default(),
            sync: SyncState::default(),
            outbox: VecDeque::new(),
            sending: false,
            images: options.images_dir.clone(),
            image_fetches: Arc::new(tokio::sync::Semaphore::new(4)),
            presence: None,
            people: None,
            signing_in: None,
            #[cfg(test)]
            opened: hooks.opened,
        };
        let task = tokio::spawn(core.run(
            command_rx,
            done_rx,
            options.push,
            options.presence,
            hooks.fake_push,
        ));
        (Self { commands, task }, event_rx)
    }

    /// An `Api` with no core behind it: what's sent to it comes out of the
    /// receiver. For testing frontends.
    pub fn detached() -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (commands, received) = mpsc::unbounded_channel();
        let task = tokio::spawn(async {});
        (Self { commands, task }, received)
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Something else that can send commands, such as a frontend's image
    /// loader. It doesn't keep the core running: after [`Api::shutdown`]
    /// its commands go nowhere.
    pub fn sender(&self) -> CommandSender {
        CommandSender(self.commands.downgrade())
    }

    /// Stop: delete the subscription and stop Funnel. Waits at most 12
    /// seconds.
    pub async fn shutdown(self) {
        let Self { commands, mut task } = self;
        drop(commands);
        if tokio::time::timeout(Duration::from_secs(12), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

/// What tests put in place of the outside world.
#[derive(Default)]
struct Hooks {
    fake_push: Option<mpsc::Receiver<PushEvent>>,
    #[cfg(test)]
    opened: Option<mpsc::UnboundedSender<open::Opening>>,
}

struct Core {
    graph: Graph,
    store: Store,
    me: String,
    events: mpsc::UnboundedSender<Event>,
    done_tx: mpsc::UnboundedSender<Done>,
    open: Option<Open>,
    fetches: Fetches,
    sync: SyncState,
    /// Messages waiting to be sent: (local ID, chat ID, text).
    outbox: VecDeque<Outgoing>,
    sending: bool,
    images: PathBuf,
    /// Images downloaded at once for showing in messages.
    image_fetches: Arc<tokio::sync::Semaphore>,
    presence: Option<Presence>,
    /// The people search under way: its query, and who the cache found.
    people: Option<(String, Vec<Person>)>,
    /// A sign-in waiting for you in the browser.
    signing_in: Option<tokio::task::JoinHandle<()>>,
    /// Tests get what `Command::Open` would open here instead.
    #[cfg(test)]
    opened: Option<mpsc::UnboundedSender<open::Opening>>,
}

/// The chat on screen.
struct Open {
    chat_id: String,
    /// Messages from this time on are shown; `None` until some are cached.
    from: Option<i64>,
    at_start: bool,
    loading_older: bool,
}

#[derive(Default)]
struct Fetches {
    queue: VecDeque<String>,
    running: HashSet<String>,
    /// Asked for again while running: fetch once more afterwards.
    again: HashSet<String>,
    /// Fetches a change notification asked for: their new messages are
    /// worth a desktop notification.
    live: HashSet<String>,
}

#[derive(Default)]
struct SyncState {
    listing: bool,
    /// Chats this sync still has to fetch.
    waiting: HashSet<String>,
    total: usize,
    failed: usize,
    /// Asked for while running: sync once more afterwards.
    again: bool,
}

/// A message waiting its turn to be sent, or an edit.
struct Outgoing {
    local_id: u64,
    chat_id: String,
    text: String,
    mentions: Vec<Person>,
    what: Sending,
}

enum Sending {
    New {
        quote: Option<String>,
        pictures: Vec<Picture>,
    },
    Edit {
        message_id: String,
    },
}

/// Results of background work.
enum Done {
    Listed(Result<Vec<String>>),
    Fetched {
        chat_id: String,
        result: Result<sync::ChatChanges>,
    },
    Older {
        chat_id: String,
        result: Result<bool>,
    },
    /// Reacted, or took a reaction away; `shown` if the cache changed at
    /// once (and so must change back if it failed).
    Reacted {
        chat_id: String,
        message_id: String,
        emoji: String,
        on: bool,
        shown: bool,
        result: Result<()>,
    },
    /// Marked read, or unread.
    Marked {
        chat_id: String,
        unread: bool,
        result: Result<()>,
    },
    Sent {
        local_id: u64,
        chat_id: String,
        result: Result<()>,
    },
    Opened {
        url: String,
        result: Result<()>,
    },
    ImageFetched {
        url: String,
        result: Result<PathBuf>,
    },
    /// Deleted one of your messages, or brought it back.
    Deleted {
        chat_id: String,
        undo: bool,
        result: Result<()>,
    },
    /// Time to ask Graph for people matching `query`, if it's still the
    /// one being typed.
    PeopleDue {
        query: String,
    },
    PeopleFound {
        query: String,
        result: Result<Vec<Person>>,
    },
    ChatStarted(Result<String>),
    SignedIn(Result<()>),
}

impl Core {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut done: mpsc::UnboundedReceiver<Done>,
        push: Option<PushOptions>,
        presence: bool,
        fake_push: Option<mpsc::Receiver<PushEvent>>,
    ) {
        let (push_tx, mut push_rx) = mpsc::channel(64);
        let push = push.map(|options| Push::start(self.graph.clone(), options, push_tx));
        if presence {
            self.presence = Some(Presence::start(
                self.graph.clone(),
                self.store.clone(),
                self.me.clone(),
                self.events.clone(),
            ));
        }
        let mut push_open = push.is_some();
        if let Some(fake) = fake_push {
            push_rx = fake;
            push_open = true;
        }

        self.emit_chats().await;
        self.start_sync();
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => break,
                },
                event = push_rx.recv(), if push_open => match event {
                    Some(event) => self.push_event(event).await,
                    None => push_open = false,
                },
                Some(result) = done.recv() => self.done(result).await,
            }
        }
        if let Some(task) = self.signing_in.take() {
            task.abort();
        }
        // Both end in Teams, at the same time.
        let presence = async {
            if let Some(presence) = self.presence.take() {
                presence.stop().await;
            }
        };
        let push = async {
            if let Some(push) = push {
                push.stop().await;
            }
        };
        tokio::join!(presence, push);
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::Refresh => self.start_sync(),
            Command::OpenChat { chat_id } => {
                self.open = Some(Open {
                    chat_id: chat_id.clone(),
                    from: None,
                    at_start: false,
                    loading_older: false,
                });
                self.emit_messages().await;
                self.fetch(chat_id, true);
            }
            Command::ShowMessage {
                chat_id,
                message_id,
            } => {
                let id = chat_id.clone();
                // A few messages of context above the one asked for.
                let from = self
                    .store
                    .call(move |c| {
                        let Some(at) = store::message_created_at(c, &id, &message_id)? else {
                            return Ok(None);
                        };
                        let context = store::messages_before(c, &id, Some(at), SEARCH_CONTEXT)?;
                        Ok(Some(context.first().map_or(at, |m| m.created_at)))
                    })
                    .await
                    .ok()
                    .flatten();
                self.open = Some(Open {
                    chat_id: chat_id.clone(),
                    from,
                    at_start: false,
                    loading_older: false,
                });
                self.emit_messages().await;
                self.fetch(chat_id, true);
            }
            Command::LoadOlder { chat_id } => self.load_older(&chat_id).await,
            Command::Search { query } => {
                let me = self.me.clone();
                let q = query.clone();
                let results = self
                    .store
                    .call(move |c| {
                        let mut titles = std::collections::HashMap::new();
                        store::search(c, &q, SEARCH_LIMIT)?
                            .into_iter()
                            .map(|hit| {
                                let chat_title = match titles.get(&hit.chat_id) {
                                    Some(title) => String::clone(title),
                                    None => {
                                        let title = store::chat_title(c, &hit.chat_id, Some(&me))?;
                                        titles.insert(hit.chat_id.clone(), title.clone());
                                        title
                                    }
                                };
                                let mine = hit.from_id.as_deref() == Some(me.as_str());
                                Ok(SearchResult {
                                    hit,
                                    chat_title,
                                    mine,
                                })
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .await;
                match results {
                    Ok(results) => self.emit(Event::SearchResults { query, results }),
                    Err(e) => tracing::warn!("search failed: {e}"),
                }
            }
            Command::Send {
                chat_id,
                text,
                local_id,
                quote,
                mentions,
                pictures,
            } => {
                self.outbox.push_back(Outgoing {
                    local_id,
                    chat_id,
                    text,
                    mentions,
                    what: Sending::New { quote, pictures },
                });
                self.send_next();
            }
            Command::Edit {
                chat_id,
                message_id,
                text,
                local_id,
                mentions,
            } => {
                self.outbox.push_back(Outgoing {
                    local_id,
                    chat_id,
                    text,
                    mentions,
                    what: Sending::Edit { message_id },
                });
                self.send_next();
            }
            Command::Delete {
                chat_id,
                message_id,
            } => self.delete(chat_id, message_id, false),
            Command::Undelete {
                chat_id,
                message_id,
            } => self.delete(chat_id, message_id, true),
            Command::FindPeople { query } => self.find_people(query).await,
            Command::StartChat { people, topic } => {
                let (graph, store, me, done) = self.task_parts();
                tokio::spawn(async move {
                    let result =
                        sync::start_chat(&graph, &store, &me, &people, topic.as_deref()).await;
                    let _ = done.send(Done::ChatStarted(result));
                });
            }
            Command::SetStatus(status) => match &self.presence {
                Some(presence) => presence.choose(status),
                None => self.emit(Event::Error(
                    "comrade doesn't set your status: presence = false in the config".into(),
                )),
            },
            Command::SignIn => self.sign_in(),
            Command::React {
                chat_id,
                message_id,
                emoji,
                on,
            } => self.react(chat_id, message_id, emoji, on).await,
            Command::MarkRead { chat_id } => self.mark(chat_id, false).await,
            Command::MarkUnread { chat_id } => self.mark(chat_id, true).await,
            Command::Open { url } => self.open_url(url),
            Command::FetchImage { url } => self.fetch_image(url),
        }
    }

    /// Download an image for showing in the background, a few at a time;
    /// the result comes back as `Done::ImageFetched`.
    fn fetch_image(&self, url: String) {
        let (graph, images, done, fetches) = (
            self.graph.clone(),
            self.images.clone(),
            self.done_tx.clone(),
            self.image_fetches.clone(),
        );
        tokio::spawn(async move {
            let Ok(_permit) = fetches.acquire().await else {
                return;
            };
            let result = open::fetch_image(&graph, &images, &url).await;
            let _ = done.send(Done::ImageFetched { url, result });
        });
    }

    /// Open a link or image in the background; the result comes back as
    /// `Done::Opened`.
    fn open_url(&self, url: String) {
        let (graph, images, done) = (
            self.graph.clone(),
            self.images.clone(),
            self.done_tx.clone(),
        );
        #[cfg(test)]
        let opened = self.opened.clone();
        tokio::spawn(async move {
            let prepared = open::prepare(&graph, &images, &url).await;
            #[cfg(not(test))]
            let result = match prepared {
                Ok(opening) => open::launch(opening).await,
                Err(e) => Err(e),
            };
            #[cfg(test)]
            let result = prepared.map(|opening| {
                if let Some(opened) = opened {
                    let _ = opened.send(opening);
                }
            });
            let _ = done.send(Done::Opened { url, result });
        });
    }

    async fn push_event(&mut self, event: PushEvent) {
        match event {
            PushEvent::Status(status) => self.emit(Event::Push(status)),
            PushEvent::ChatChanged { chat_id } => {
                self.fetches.live.insert(chat_id.clone());
                self.fetch(chat_id, true);
            }
            PushEvent::CatchUp => self.start_sync(),
        }
    }

    async fn done(&mut self, done: Done) {
        match done {
            Done::Listed(Ok(stale)) => {
                self.sync.listing = false;
                self.emit_chats().await;
                self.sync.total = stale.len();
                self.sync.failed = 0;
                for chat_id in stale {
                    self.sync.waiting.insert(chat_id.clone());
                    self.fetch(chat_id, false);
                }
                if self.sync.waiting.is_empty() {
                    self.finish_sync();
                } else {
                    self.sync_progress();
                }
            }
            Done::Listed(Err(e)) => {
                tracing::warn!("catch-up sync failed: {e}");
                self.sync.listing = false;
                self.sync.again = false;
                self.report(&e);
                self.emit(Event::Sync(SyncStatus::Failed {
                    reason: e.to_string(),
                }));
            }
            Done::Fetched { chat_id, result } => {
                self.fetches.running.remove(&chat_id);
                // A live fetch that runs again keeps its flag for the
                // re-run, which has the message that triggered it.
                let live = if self.fetches.again.contains(&chat_id) {
                    self.fetches.live.contains(&chat_id)
                } else {
                    self.fetches.live.remove(&chat_id)
                };
                let failed = match result {
                    Ok(changes) => {
                        if live && !changes.new.is_empty() {
                            self.notify(&chat_id, changes.new).await;
                        }
                        false
                    }
                    Err(e) => {
                        tracing::warn!(chat = chat_id, "fetching a chat failed: {e}");
                        self.report(&e);
                        true
                    }
                };
                self.emit_chats().await;
                if self.is_open(&chat_id) {
                    self.emit_messages().await;
                }
                if self.sync.waiting.remove(&chat_id) {
                    self.sync.failed += usize::from(failed);
                    if self.sync.waiting.is_empty() && !self.sync.listing {
                        self.finish_sync();
                    } else {
                        self.sync_progress();
                    }
                }
                if self.fetches.again.remove(&chat_id) {
                    self.fetches.queue.push_front(chat_id);
                }
                self.pump();
            }
            Done::Older { chat_id, result } => {
                if !self.is_open(&chat_id) {
                    return;
                }
                if let Some(open) = &mut self.open {
                    open.loading_older = false;
                }
                match result {
                    Ok(at_start) => {
                        if let Some(open) = &mut self.open {
                            open.at_start = at_start;
                        }
                        self.extend_older().await;
                    }
                    Err(e) => {
                        tracing::warn!(chat = chat_id, "loading older messages failed: {e}");
                        self.emit(Event::Error(format!("Couldn't load older messages: {e}")));
                    }
                }
                self.emit_messages().await;
            }
            Done::Sent {
                local_id,
                chat_id,
                result,
            } => {
                self.sending = false;
                let error = match result {
                    Ok(()) => None,
                    Err(e) => {
                        tracing::warn!(chat = chat_id, "sending failed: {e}");
                        Some(e.to_string())
                    }
                };
                let sent = error.is_none();
                self.emit(Event::Sent {
                    local_id,
                    chat_id: chat_id.clone(),
                    error,
                });
                if sent {
                    self.emit_chats().await;
                    if self.is_open(&chat_id) {
                        self.emit_messages().await;
                    }
                }
                self.send_next();
            }
            Done::Reacted {
                chat_id,
                message_id,
                emoji,
                on,
                shown,
                result: Err(e),
            } => {
                tracing::warn!(chat = chat_id, message_id, "reacting failed: {e}");
                if shown {
                    self.show_my_reaction(&chat_id, &message_id, &emoji, !on)
                        .await;
                }
                let what = if on {
                    "react"
                } else {
                    "take your reaction away"
                };
                self.emit(Event::Error(format!("Couldn't {what}: {e}")));
                self.report(&e);
            }
            // Teams' change notification brings the rest.
            Done::Reacted { .. } => {}
            Done::Marked {
                chat_id,
                unread,
                result,
            } => match result {
                Ok(()) => self.emit_chats().await,
                Err(e) if unread => {
                    tracing::warn!(chat = chat_id, "marking unread failed: {e}");
                    self.emit(Event::Error(format!("Couldn't mark the chat unread: {e}")));
                }
                Err(e) => {
                    tracing::warn!(chat = chat_id, "marking read failed: {e}");
                    self.report(&e);
                }
            },
            Done::Opened { url, result } => {
                if let Err(e) = &result {
                    tracing::warn!(url, "opening failed: {e}");
                }
                self.emit(Event::Opened {
                    url,
                    error: result.err().map(|e| e.to_string()),
                });
            }
            Done::ImageFetched { url, result } => {
                if let Err(e) = &result {
                    tracing::debug!(url, "fetching an image failed: {e}");
                }
                self.emit(Event::ImageFetched {
                    url,
                    result: result.map_err(|e| e.to_string()),
                });
            }
            Done::Deleted {
                chat_id,
                undo,
                result,
            } => match result {
                Ok(()) => {
                    self.emit_chats().await;
                    if self.is_open(&chat_id) {
                        self.emit_messages().await;
                    }
                }
                Err(e) => {
                    tracing::warn!(chat = chat_id, undo, "deleting a message failed: {e}");
                    let what = if undo {
                        "bring the message back"
                    } else {
                        "delete the message"
                    };
                    self.emit(Event::Error(format!("Couldn't {what}: {e}")));
                    self.report(&e);
                }
            },
            Done::PeopleDue { query } => {
                if self.people.as_ref().is_none_or(|(q, _)| *q != query) {
                    return;
                }
                let (graph, _, me, done) = self.task_parts();
                tokio::spawn(async move {
                    let result = sync::find_people(&graph, &me, &query).await;
                    let _ = done.send(Done::PeopleFound { query, result });
                });
            }
            Done::PeopleFound { query, result } => {
                let Some((current, known)) = &self.people else {
                    return;
                };
                if *current != query {
                    return;
                }
                let mut people = known.clone();
                let error = match result {
                    Ok(found) => {
                        for person in found {
                            if !people.iter().any(|p| p.user_id == person.user_id) {
                                people.push(person);
                            }
                        }
                        None
                    }
                    Err(e) => {
                        tracing::warn!("searching your organization failed: {e}");
                        self.report(&e);
                        Some(e.to_string())
                    }
                };
                self.emit(Event::People {
                    query,
                    people,
                    complete: true,
                    error,
                });
            }
            Done::ChatStarted(result) => match result {
                Ok(chat_id) => {
                    self.emit_chats().await;
                    self.fetch(chat_id.clone(), true);
                    self.emit(Event::ChatStarted(Ok(chat_id)));
                }
                Err(e) => {
                    tracing::warn!("starting a chat failed: {e}");
                    self.report(&e);
                    self.emit(Event::ChatStarted(Err(e.to_string())));
                }
            },
            Done::SignedIn(result) => {
                self.signing_in = None;
                match result {
                    Ok(()) => {
                        self.emit(Event::SignedIn(Ok(())));
                        if let Some(presence) = &self.presence {
                            presence.signed_in();
                        }
                        self.start_sync();
                    }
                    Err(e) => {
                        tracing::warn!("signing in failed: {e}");
                        let mut why = e.to_string();
                        if let Some(hint) = crate::auth::hint(&e) {
                            why = format!("{why} {hint}");
                        }
                        self.emit(Event::SignedIn(Err(why)));
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ sync

    fn start_sync(&mut self) {
        if self.sync.listing || !self.sync.waiting.is_empty() {
            self.sync.again = true;
            return;
        }
        self.sync.listing = true;
        self.emit(Event::Sync(SyncStatus::Running { done: 0, total: 0 }));
        let (graph, store, _, done) = self.task_parts();
        tokio::spawn(async move {
            let result = sync::list_chats(&graph, &store).await;
            let _ = done.send(Done::Listed(result));
        });
    }

    fn sync_progress(&self) {
        self.emit(Event::Sync(SyncStatus::Running {
            done: self.sync.total - self.sync.waiting.len(),
            total: self.sync.total,
        }));
    }

    fn finish_sync(&mut self) {
        self.emit(Event::Sync(SyncStatus::Done {
            at: timestamp::now_ms(),
            failed: self.sync.failed,
        }));
        if std::mem::take(&mut self.sync.again) {
            self.start_sync();
        }
    }

    /// Queue a chat fetch; `urgent` ones (notifications, the open chat) go
    /// first.
    fn fetch(&mut self, chat_id: String, urgent: bool) {
        if self.fetches.running.contains(&chat_id) {
            self.fetches.again.insert(chat_id);
        } else if let Some(at) = self.fetches.queue.iter().position(|c| *c == chat_id) {
            if urgent {
                self.fetches.queue.remove(at);
                self.fetches.queue.push_front(chat_id);
            }
        } else if urgent {
            self.fetches.queue.push_front(chat_id);
        } else {
            self.fetches.queue.push_back(chat_id);
        }
        self.pump();
    }

    fn pump(&mut self) {
        while self.fetches.running.len() < MAX_FETCHES {
            let Some(chat_id) = self.fetches.queue.pop_front() else {
                break;
            };
            self.fetches.running.insert(chat_id.clone());
            let (graph, store, _, done) = self.task_parts();
            tokio::spawn(async move {
                let result = sync::fetch_chat_changes(&graph, &store, &chat_id).await;
                let _ = done.send(Done::Fetched { chat_id, result });
            });
        }
    }

    fn send_next(&mut self) {
        if self.sending {
            return;
        }
        let Some(Outgoing {
            local_id,
            chat_id,
            text,
            mentions,
            what,
        }) = self.outbox.pop_front()
        else {
            return;
        };
        self.sending = true;
        let (graph, store, _, done) = self.task_parts();
        tokio::spawn(async move {
            let result = match what {
                Sending::New { quote, pictures } => {
                    match sync::new_message(&text, &mentions, &pictures) {
                        Ok(message) => {
                            sync::send_message(&graph, &store, &chat_id, &message, quote.as_deref())
                                .await
                        }
                        Err(e) => Err(e),
                    }
                }
                Sending::Edit { message_id } => match sync::new_message(&text, &mentions, &[]) {
                    Ok(message) => {
                        sync::edit_message(&graph, &store, &chat_id, &message_id, message).await
                    }
                    Err(e) => Err(e),
                },
            };
            let _ = done.send(Done::Sent {
                local_id,
                chat_id,
                result,
            });
        });
    }

    /// Delete one of your messages, or bring it back.
    fn delete(&self, chat_id: String, message_id: String, undo: bool) {
        let (graph, store, me, done) = self.task_parts();
        tokio::spawn(async move {
            let result =
                sync::delete_message(&graph, &store, &me, &chat_id, &message_id, undo).await;
            let _ = done.send(Done::Deleted {
                chat_id,
                undo,
                result,
            });
        });
    }

    /// People the cache knows at once; Graph is asked once typing pauses.
    async fn find_people(&mut self, query: String) {
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.people = None;
            return;
        }
        let (q, me) = (trimmed.clone(), self.me.clone());
        let known: Vec<Person> = self
            .store
            .call(move |c| store::find_users(c, &q, &me, sync::FIND_PEOPLE as usize))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                Some(Person {
                    name: m.display_name?,
                    user_id: m.user_id,
                    email: m.email,
                })
            })
            .collect();
        // Graph's search needs two letters.
        let ask_graph = trimmed.chars().count() >= 2;
        self.people = Some((query.clone(), known.clone()));
        self.emit(Event::People {
            query: query.clone(),
            people: known,
            complete: !ask_graph,
            error: None,
        });
        if ask_graph {
            let done = self.done_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(PEOPLE_PAUSE).await;
                let _ = done.send(Done::PeopleDue { query });
            });
        }
    }

    /// Start signing in; the prompt and the result come as events.
    fn sign_in(&mut self) {
        if let Some(task) = self.signing_in.take() {
            task.abort();
        }
        let (graph, done, events) = (
            self.graph.clone(),
            self.done_tx.clone(),
            self.events.clone(),
        );
        self.signing_in = Some(tokio::spawn(async move {
            let result = graph
                .auth()
                .sign_in(SignInMethod::for_this_session(), |prompt| {
                    let (text, url) = match prompt {
                        SignInPrompt::Browser { url, opened: true } => (
                            "Sign in in your browser. If it didn't open, open this address:"
                                .to_owned(),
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
                    let _ = events.send(Event::SignInPrompt { text, url });
                })
                .await;
            let _ = done.send(Done::SignedIn(result));
        }));
    }

    // ------------------------------------------------------------ open chat

    fn is_open(&self, chat_id: &str) -> bool {
        self.open.as_ref().is_some_and(|o| o.chat_id == chat_id)
    }

    async fn load_older(&mut self, chat_id: &str) {
        let Some(open) = &self.open else { return };
        if open.chat_id != chat_id || open.at_start || open.loading_older {
            return;
        }
        // From the cache first; Graph when the cache runs out.
        if self.extend_older().await >= PAGE as usize {
            self.emit_messages().await;
            return;
        }
        if let Some(open) = &mut self.open {
            open.loading_older = true;
        }
        self.emit_messages().await;
        let (graph, store, _, done) = self.task_parts();
        let chat_id = chat_id.to_owned();
        tokio::spawn(async move {
            let result = sync::fetch_older(&graph, &store, &chat_id).await;
            let _ = done.send(Done::Older { chat_id, result });
        });
    }

    /// Show up to a page more of cached older messages; returns how many.
    async fn extend_older(&mut self) -> usize {
        let Some(open) = &self.open else { return 0 };
        let (chat_id, from) = (open.chat_id.clone(), open.from);
        let older = self
            .store
            .call(move |c| store::messages_before(c, &chat_id, from, PAGE))
            .await
            .unwrap_or_default();
        if let (Some(open), Some(first)) = (&mut self.open, older.first()) {
            open.from = Some(first.created_at);
        }
        older.len()
    }

    // ------------------------------------------------------------ events

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    async fn emit_chats(&self) {
        let me = self.me.clone();
        match self
            .store
            .call(move |c| store::chat_summaries(c, Some(&me)))
            .await
        {
            Ok(chats) => self.emit(Event::Chats(chats)),
            Err(e) => tracing::error!("reading the chat list failed: {e}"),
        }
    }

    async fn emit_messages(&mut self) {
        let Some(open) = &self.open else { return };
        let (chat_id, from, me) = (open.chat_id.clone(), open.from, self.me.clone());
        let result = self
            .store
            .call(move |c| {
                let rows = match from {
                    Some(from) => store::messages_from(c, &chat_id, from)?,
                    None => store::messages_before(c, &chat_id, None, PAGE)?,
                };
                let members = store::members(c, &chat_id)?
                    .into_iter()
                    .filter(|m| m.user_id != me)
                    .filter_map(|m| {
                        Some(Person {
                            name: m.display_name.filter(|n| !n.trim().is_empty())?,
                            user_id: m.user_id,
                            email: m.email,
                        })
                    })
                    .collect::<Vec<_>>();
                let messages = rows
                    .into_iter()
                    .map(|row| to_message(c, row, &me))
                    .collect::<Vec<_>>();
                Ok((messages, members))
            })
            .await;
        let (messages, members) = match result {
            Ok(found) => found,
            Err(e) => {
                tracing::error!("reading messages failed: {e}");
                return;
            }
        };
        let Some(open) = &mut self.open else { return };
        if open.from.is_none() {
            open.from = messages.first().map(|m| m.row.created_at);
        }
        let event = Event::Messages(ChatMessages {
            chat_id: open.chat_id.clone(),
            messages,
            at_start: open.at_start,
            loading_older: open.loading_older,
            members,
        });
        self.emit(event);
    }

    async fn notify(&self, chat_id: &str, new: Vec<MessageRow>) {
        let (id, me) = (chat_id.to_owned(), self.me.clone());
        match self
            .store
            .call(move |c| notification(c, &id, &new, &me))
            .await
        {
            Ok(Some(notification)) => self.emit(Event::Notify(notification)),
            Ok(None) => {}
            Err(e) => tracing::warn!("building a notification failed: {e}"),
        }
    }

    /// Tell the frontend about errors you can act on.
    fn report(&self, e: &Error) {
        if let Error::AuthRequired(why) = e {
            self.emit(Event::SignedOut(why.clone()));
        }
    }

    /// React in the cache at once, so it shows, and then in Teams.
    async fn react(&mut self, chat_id: String, message_id: String, emoji: String, on: bool) {
        let shown = self
            .show_my_reaction(&chat_id, &message_id, &emoji, on)
            .await;
        let (graph, _, _, done) = self.task_parts();
        tokio::spawn(async move {
            let result = sync::react(&graph, &chat_id, &message_id, &emoji, on).await;
            let _ = done.send(Done::Reacted {
                chat_id,
                message_id,
                emoji,
                on,
                shown,
                result,
            });
        });
    }

    /// Your reaction in the cached message, shown if the chat is open.
    /// Whether that changed anything.
    async fn show_my_reaction(
        &mut self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
        on: bool,
    ) -> bool {
        let (chat, id, me, e) = (
            chat_id.to_owned(),
            message_id.to_owned(),
            self.me.clone(),
            emoji.to_owned(),
        );
        let changed = self
            .store
            .call(move |c| store::set_my_reaction(c, &chat, &id, &me, &e, on))
            .await;
        match changed {
            Ok(true) => {
                if self.open.as_ref().is_some_and(|o| o.chat_id == chat_id) {
                    self.emit_messages().await;
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("caching a reaction failed: {e}");
                false
            }
        }
    }

    /// Mark a chat read or unread, in Teams and then in the cache.
    async fn mark(&mut self, chat_id: String, unread: bool) {
        let tenant = self
            .store
            .call(|c| store::kv_get(c, "tenant"))
            .await
            .ok()
            .flatten();
        let Some(tenant) = tenant else {
            tracing::warn!("can't mark read or unread before the chat list has loaded");
            if unread {
                self.emit(Event::Error(
                    "Couldn't mark the chat unread: the chat list hasn't loaded yet.".into(),
                ));
            }
            return;
        };
        let (graph, store, me, done) = self.task_parts();
        tokio::spawn(async move {
            let result = if unread {
                sync::mark_unread(&graph, &store, &chat_id, &me, &tenant).await
            } else {
                sync::mark_read(&graph, &store, &chat_id, &me, &tenant).await
            };
            let _ = done.send(Done::Marked {
                chat_id,
                unread,
                result,
            });
        });
    }

    fn task_parts(&self) -> (Graph, Store, String, mpsc::UnboundedSender<Done>) {
        (
            self.graph.clone(),
            self.store.clone(),
            self.me.clone(),
            self.done_tx.clone(),
        )
    }
}

/// Teams' quick reactions, offered first, with their names.
pub const QUICK_REACTIONS: [(&str, &str); 6] = [
    ("👍", "Like"),
    ("❤️", "Heart"),
    ("😆", "Laugh"),
    ("😮", "Surprised"),
    ("😢", "Sad"),
    ("😡", "Angry"),
];

/// Whether you can react with this: an emoji, not the name of a custom
/// reaction (those are kept by name, which Graph doesn't take back).
pub fn can_react_with(emoji: &str) -> bool {
    !emoji.is_empty() && !emoji.chars().any(char::is_alphabetic)
}

/// Longest notification body, in characters.
const NOTIFICATION_TEXT: usize = 300;

/// A notification for the messages others posted among `new`; `None` if
/// there are none (only yours, system events, deletions).
fn notification(
    conn: &rusqlite::Connection,
    chat_id: &str,
    new: &[MessageRow],
    me: &str,
) -> Result<Option<Notification>> {
    use crate::graph::models::{ChatType, Sender};
    let from_others: Vec<&MessageRow> = new
        .iter()
        .filter(|m| {
            m.message_type == "message"
                && m.deleted_at.is_none()
                && m.sender != Sender::System
                && m.sender.id() != Some(me)
        })
        .collect();
    let Some(last) = from_others.last() else {
        return Ok(None);
    };
    // Name whoever mentioned you, if anyone did.
    let mention = from_others
        .iter()
        .rev()
        .find(|m| !m.mentions_of(me).is_empty());
    let sender = mention.unwrap_or(last).sender.name().unwrap_or("Someone");
    let who = match mention {
        Some(_) => format!("{sender} mentioned you"),
        None => sender.to_owned(),
    };
    let who = if from_others
        .iter()
        .any(|m| m.importance == store::Importance::Urgent)
    {
        format!("Urgent: {who}")
    } else {
        who
    };
    let group = store::chat(conn, chat_id)?.is_some_and(|c| c.chat_type != ChatType::OneOnOne);
    let summary = if group {
        format!("{who} · {}", store::chat_title(conn, chat_id, Some(me))?)
    } else {
        who
    };
    // The last three, each with its sender's first name when several
    // people wrote.
    let several = from_others
        .iter()
        .any(|m| m.sender.name() != last.sender.name());
    let recent = &from_others[from_others.len().saturating_sub(3)..];
    let lines: Vec<String> = recent
        .iter()
        .map(|m| {
            let text = if m.body_text.trim().is_empty() {
                "New message".to_owned()
            } else {
                m.body_text.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            match m.sender.name().and_then(|n| n.split_whitespace().next()) {
                Some(first) if several => format!("{first}: {text}"),
                _ => text,
            }
        })
        .collect();
    let mut body = lines.join("\n");
    if body.chars().count() > NOTIFICATION_TEXT {
        body = body.chars().take(NOTIFICATION_TEXT - 1).collect::<String>() + "…";
    }
    Ok(Some(Notification {
        chat_id: chat_id.to_owned(),
        summary,
        body,
    }))
}

fn to_message(conn: &rusqlite::Connection, row: MessageRow, me: &str) -> Message {
    let event_text = (row.sender == crate::graph::models::Sender::System
        && row.deleted_at.is_none())
    .then(|| store::describe_event(conn, &row, Some(me)));
    let mine = row.sender.id() == Some(me);
    let mentions_you = row.mentions_of(me);
    let quote = quoted(conn, &row, me);
    let reactions = reactions(conn, &row, me);
    let can_delete = mine && row.message_type == "message" && row.deleted_at.is_none();
    let can_edit = can_delete && !has_images(&row.body_html);
    Message {
        row,
        event_text,
        mine,
        mentions_you,
        quote,
        reactions,
        can_edit,
        can_delete,
    }
}

/// Whether a body has an `<img>`.
fn has_images(html: &str) -> bool {
    html.to_ascii_lowercase()
        .match_indices("<img")
        .any(|(at, _)| {
            html[at + 4..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_whitespace() || c == '>' || c == '/')
        })
}

/// A message's reactions by emoji, with who made them: Graph often leaves
/// out their names, so they come from the cache.
fn reactions(conn: &rusqlite::Connection, row: &MessageRow, me: &str) -> Vec<Reactions> {
    let mut out: Vec<Reactions> = Vec::new();
    for reaction in &row.reactions {
        let mine = reaction.user_id.as_deref() == Some(me);
        let name = if mine {
            "You".to_owned()
        } else {
            reaction
                .user_id
                .as_deref()
                .and_then(|id| store::user_name(conn, id).ok().flatten())
                .unwrap_or_else(|| "Someone".to_owned())
        };
        match out.iter_mut().find(|r| r.emoji == reaction.emoji) {
            Some(same) => {
                same.names.push(name);
                same.mine |= mine;
            }
            None => out.push(Reactions {
                emoji: reaction.emoji.clone(),
                names: vec![name],
                mine,
            }),
        }
    }
    out
}

/// What a reply quotes: as Teams keeps it with the reply or, in a reply
/// cached before comrade kept that, from the quoted message if it's cached.
/// Teams puts an `<attachment id>` in the body where the quote goes, with
/// the quoted message's id.
fn quoted(conn: &rusqlite::Connection, row: &MessageRow, me: &str) -> Option<Quoted> {
    let attachment = row
        .attachments
        .iter()
        .find(|a| a.kind == store::AttachmentKind::Quote)?;
    let quote = match &attachment.quote {
        Some(quote) => quote.clone(),
        None => html::attachment_ids(&row.body_html)
            .into_iter()
            .find_map(|id| store::message(conn, &row.chat_id, &id).ok().flatten())
            .filter(|original| !original.body_text.is_empty())
            .map(|original| store::Quote {
                message_id: Some(original.id.clone()),
                sender_id: original.sender.id().map(str::to_owned),
                sender: original.sender.name().map(str::to_owned),
                preview: store::one_line(&original.body_text)
                    .chars()
                    .take(QUOTE_PREVIEW)
                    .collect(),
            })?,
    };
    Some(Quoted {
        mine: quote.sender_id.as_deref() == Some(me),
        message_id: quote.message_id,
        sender: quote.sender,
        preview: quote.preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer, test_graph};

    const ME: &str = "48d31887-5fad-4d73-a9f5-3c356e68a038";
    const GROUP: &str = "19:561082c0f3f847a58069deb8eb300807@thread.v2";
    const ONE: &str = "19:8b081ef6-4792-4def-b2c9-c363a1bf41d5_48d31887-5fad-4d73-a9f5-3c356e68a038@unq.gbl.spaces";

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    async fn next(
        events: &mut mpsc::UnboundedReceiver<Event>,
        what: &str,
        mut matches: impl FnMut(&Event) -> bool,
    ) -> Event {
        let wait = async {
            loop {
                let event = events.recv().await.expect("core stopped");
                if matches(&event) {
                    return event;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| panic!("no {what} event"))
    }

    #[tokio::test]
    async fn opens_links_and_downloads_images_first() {
        let server = TestServer::start(|req| {
            if req.path.ends_with("/hostedContents/a/$value") {
                Reply::bytes(200, b"GIF89a...")
            } else if req.path.starts_with("/v1.0/me/chats") {
                Reply::json(200, r#"{"value":[]}"#)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let (api, mut events, mut opened) = Api::start_recording_opens(
            graph,
            Store::open_in_memory().unwrap(),
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        let image = server.url("/v1.0/chats/c/messages/1/hostedContents/a/$value");
        for url in [
            image.clone(),
            "https://example.com/a".into(),
            "file:///etc/passwd".into(),
            server.url("/v1.0/chats/c/messages/1/hostedContents/gone/$value"),
        ] {
            api.send(Command::Open { url: url.clone() });
            let Event::Opened { url: done, error } =
                next(&mut events, "opened", |e| matches!(e, Event::Opened { .. })).await
            else {
                unreachable!()
            };
            assert_eq!(done, url);
            match url.as_str() {
                u if u == image => {
                    assert_eq!(error, None);
                    let open::Opening::File(path) = opened.recv().await.unwrap() else {
                        panic!("not a file");
                    };
                    assert_eq!(std::fs::read(path).unwrap(), b"GIF89a...");
                }
                "https://example.com/a" => {
                    assert_eq!(error, None);
                    assert_eq!(
                        opened.recv().await.unwrap(),
                        open::Opening::Browser(url.clone())
                    );
                }
                _ => assert!(error.is_some(), "{url}"),
            }
        }
        assert!(opened.try_recv().is_err());
        api.shutdown().await;
    }

    #[tokio::test]
    async fn fetches_images_to_show_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let downloads = Arc::new(AtomicUsize::new(0));
        let counted = downloads.clone();
        let server = TestServer::start(move |req| {
            if req.path.ends_with("/hostedContents/a/$value") {
                counted.fetch_add(1, Ordering::SeqCst);
                Reply::bytes(200, b"\x89PNG\r\n\x1a\n...")
            } else if req.path.starts_with("/v1.0/me/chats") {
                Reply::json(200, r#"{"value":[]}"#)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let (api, mut events) = Api::start(
            graph,
            Store::open_in_memory().unwrap(),
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        let sender = api.sender();
        let image = server.url("/v1.0/chats/c/messages/1/hostedContents/a/$value");
        let mut fetch = async |url: String| {
            sender.send(Command::FetchImage { url: url.clone() });
            let Event::ImageFetched { url: done, result } = next(&mut events, "fetched", |e| {
                matches!(e, Event::ImageFetched { .. })
            })
            .await
            else {
                unreachable!()
            };
            assert_eq!(done, url);
            result
        };
        let path = fetch(image.clone()).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\x89PNG\r\n\x1a\n...");
        assert_eq!(path.extension().unwrap(), "png");
        // The second time it's already there.
        assert_eq!(fetch(image).await.unwrap(), path);
        assert_eq!(downloads.load(Ordering::SeqCst), 1);
        for refused in [
            "https://example.com/a.png".to_owned(),
            "file:///etc/passwd".into(),
            server.url("/v1.0/chats/c/messages/1/hostedContents/gone/$value"),
        ] {
            assert!(fetch(refused.clone()).await.is_err(), "{refused}");
        }
        // A sender left over doesn't keep the core running.
        api.shutdown().await;
        sender.send(Command::Refresh);
    }

    #[tokio::test]
    async fn sync_open_scroll_back_and_mark_read() {
        let (chats, members, messages) = (
            fixture("chats.json"),
            fixture("members.json"),
            fixture("messages.json"),
        );
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            if path.starts_with("/v1.0/me/chats?") {
                Reply::json(200, &chats)
            } else if path.ends_with("/members") {
                Reply::json(200, &members)
            } else if path.ends_with("/markChatReadForUser")
                || path.ends_with("/markChatUnreadForUser")
            {
                Reply::status(204)
            } else if path.starts_with(&format!("/v1.0/chats/{GROUP}/messages?"))
                && path.contains("orderby=createdDateTime desc")
                && !path.contains("createdDateTime lt")
            {
                Reply::json(200, &messages)
            } else if path.contains("/messages?") {
                Reply::json(200, r#"{"value":[]}"#)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );

        // Cached list first (empty), then the catch-up sync.
        let first = next(&mut events, "chats", |e| matches!(e, Event::Chats(_))).await;
        assert_eq!(first, Event::Chats(Vec::new()));
        next(&mut events, "sync done", |e| {
            matches!(e, Event::Sync(SyncStatus::Done { failed: 0, .. }))
        })
        .await;
        api.send(Command::Refresh);
        let mut latest = None;
        next(&mut events, "second sync", |e| {
            if let Event::Chats(chats) = e {
                latest = Some(chats.clone());
            }
            matches!(e, Event::Sync(SyncStatus::Done { .. }))
        })
        .await;
        let chats = latest.expect("chat list during the sync");
        let group = chats.iter().find(|c| c.id == GROUP).unwrap();
        assert_eq!(group.title, "Release planning");
        assert_eq!((group.unread, group.unread_more), (1, false));
        let one = chats.iter().find(|c| c.id == ONE).unwrap();
        assert_eq!(one.title, "Robin Kline", "named after the other member");
        assert_eq!(
            chats.first().map(|c| c.id.as_str()),
            Some(ONE),
            "newest first"
        );

        // The second sync fetched nothing: both chats were up to date.
        let message_fetches = server
            .requests()
            .iter()
            .filter(|r| {
                let path = percent_encoding::percent_decode_str(&r.path).decode_utf8_lossy();
                path.contains(&format!("{GROUP}/messages"))
            })
            .count();
        assert_eq!(message_fetches, 1);

        // Open: cached messages at once, with system events in words.
        api.send(Command::OpenChat {
            chat_id: GROUP.into(),
        });
        let Event::Messages(shown) =
            next(&mut events, "messages", |e| matches!(e, Event::Messages(_))).await
        else {
            unreachable!()
        };
        assert_eq!(shown.messages.len(), 5);
        assert!(!shown.at_start);
        let event = shown
            .messages
            .iter()
            .find(|m| m.row.message_type == "systemEventMessage")
            .unwrap();
        assert!(event.event_text.as_deref().unwrap().contains("added"));
        assert!(shown.messages.iter().any(|m| m.mine));

        // Scroll back: the cache has no more, so Graph is asked, and it has
        // none either.
        api.send(Command::LoadOlder {
            chat_id: GROUP.into(),
        });
        next(
            &mut events,
            "start of chat",
            |e| matches!(e, Event::Messages(m) if m.at_start && !m.loading_older),
        )
        .await;
        assert!(
            server
                .requests()
                .iter()
                .any(|r| r.path.contains("createdDateTime%20lt%20"))
        );

        // Mark read: Teams is told, and the unread count goes.
        api.send(Command::MarkRead {
            chat_id: GROUP.into(),
        });
        next(
            &mut events,
            "read",
            |e| matches!(e, Event::Chats(c) if c.iter().any(|c| c.id == GROUP && c.unread == 0)),
        )
        .await;
        let mark = server
            .requests()
            .into_iter()
            .find(|r| r.path.ends_with("/markChatReadForUser"))
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&mark.body).unwrap();
        assert_eq!(body["user"]["id"], ME);
        assert_eq!(
            body["user"]["tenantId"],
            "2432b57b-0abd-43db-aa7b-16eadd115d34"
        );
        assert!(body.get("lastMessageReadDateTime").is_none());

        // Mark unread: Robin's message (the newest from someone else) is
        // unread again, in Teams and here.
        api.send(Command::MarkUnread {
            chat_id: GROUP.into(),
        });
        next(
            &mut events,
            "unread",
            |e| matches!(e, Event::Chats(c) if c.iter().any(|c| c.id == GROUP && c.unread == 1)),
        )
        .await;
        let mark = server
            .requests()
            .into_iter()
            .find(|r| r.path.ends_with("/markChatUnreadForUser"))
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&mark.body).unwrap();
        assert_eq!(body["user"]["id"], ME);
        assert_eq!(body["lastMessageReadDateTime"], "2021-03-01T17:04:19.348Z");

        api.shutdown().await;
    }

    #[tokio::test]
    async fn notifies_about_new_messages_from_others_only_when_live() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Cached: one message at T0. Graph then has a reaction to it, a new
        // message from Robin and one from you; later one more from Robin.
        const T0: &str = "2025-12-06T05:00:00Z";
        let message = |id: &str, created: &str, modified: &str, from: &str, html: &str| {
            serde_json::json!({
                "id": id, "messageType": "message",
                "createdDateTime": created, "lastModifiedDateTime": modified,
                "from": {"user": {"id": from, "displayName": if from == ME { "Megan Bowen" } else { "Robin Kline" }}},
                "body": {"contentType": "html", "content": html},
            })
        };
        let first = serde_json::json!({"value": [
            message("1764997200000", T0, "2025-12-06T05:09:00Z", "u2", "<p>old, now with a reaction</p>"),
            message("1764997740000", "2025-12-06T05:09:00Z", "2025-12-06T05:09:00Z", "u2", "<p>Are you <b>coming</b>?</p>"),
            message("1764997800000", "2025-12-06T05:10:00Z", "2025-12-06T05:10:00Z", ME, "<p>yes</p>"),
        ]})
        .to_string();
        let second = serde_json::json!({"value": [
            message("1764997860000", "2025-12-06T05:11:00Z", "2025-12-06T05:11:00Z", "u2", "<p>Great, see you</p>"),
        ]})
        .to_string();
        let calls = AtomicUsize::new(0);
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            if path.contains("/messages?") && path.contains("lastModifiedDateTime gt") {
                match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Reply::json(200, &first),
                    _ => Reply::json(200, &second),
                }
            } else {
                Reply::json(200, r#"{"value":[]}"#)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        let cached = message("1764997200000", T0, T0, "u2", "<p>old</p>");
        store
            .call(move |c| {
                store::upsert_chat(
                    c,
                    &store::ChatRow {
                        id: GROUP.into(),
                        chat_type: crate::graph::models::ChatType::Group,
                        topic: Some("Release planning".into()),
                        last_message_at: None,
                        last_read_at: None,
                    },
                )?;
                let m: crate::graph::models::ChatMessage = serde_json::from_value(cached).unwrap();
                store::upsert_messages(c, &[MessageRow::from_graph(GROUP, &m)?])
            })
            .await
            .unwrap();
        let (api, mut events, push) = Api::start_with_fake_push(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );

        // Opening the chat fetches the new messages: no notification, since
        // no change notification asked for the fetch.
        api.send(Command::OpenChat {
            chat_id: GROUP.into(),
        });
        let mut notified = false;
        next(&mut events, "fetched messages", |e| {
            notified |= matches!(e, Event::Notify(_));
            matches!(e, Event::Messages(m) if m.messages.len() == 3)
        })
        .await;
        assert!(!notified);

        // A change notification: Robin's next message is worth one.
        push.send(PushEvent::ChatChanged {
            chat_id: GROUP.into(),
        })
        .await
        .unwrap();
        let Event::Notify(notification) = next(&mut events, "notification", |e| {
            matches!(e, Event::Notify(_))
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(notification.summary, "Robin Kline · Release planning");
        assert_eq!(notification.body, "Great, see you");
        api.shutdown().await;
    }

    #[tokio::test]
    async fn search_and_show_a_hit_with_context() {
        let server = TestServer::start(|_| Reply::json(200, r#"{"value":[]}"#)).await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        store
            .call(|c| {
                store::upsert_chat(
                    c,
                    &store::ChatRow {
                        id: GROUP.into(),
                        chat_type: crate::graph::models::ChatType::Group,
                        topic: Some("Release planning".into()),
                        last_message_at: None,
                        last_read_at: None,
                    },
                )?;
                let rows: Vec<MessageRow> = (1..=20)
                    .map(|i: i64| {
                        let text = if i == 15 { "the needle".to_owned() } else { format!("hay {i}") };
                        let from = if i == 15 { ME } else { "u2" };
                        let m: crate::graph::models::ChatMessage = serde_json::from_value(serde_json::json!({
                            "id": (1_700_000_000_000 + i * 1000).to_string(),
                            "messageType": "message",
                            "createdDateTime": crate::timestamp::format_ms(1_700_000_000_000 + i * 1000),
                            "from": {"user": {"id": from, "displayName": "Robin Kline"}},
                            "body": {"contentType": "text", "content": text},
                        }))
                        .unwrap();
                        MessageRow::from_graph(GROUP, &m).unwrap()
                    })
                    .collect();
                store::upsert_messages(c, &rows)
            })
            .await
            .unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );

        api.send(Command::Search {
            query: "need".into(),
        });
        let Event::SearchResults { query, results } = next(&mut events, "results", |e| {
            matches!(e, Event::SearchResults { .. })
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(query, "need");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chat_title, "Release planning");
        assert!(results[0].hit.snippet.contains("needle"));
        assert!(results[0].mine);

        api.send(Command::ShowMessage {
            chat_id: GROUP.into(),
            message_id: results[0].hit.message_id.clone(),
        });
        let Event::Messages(shown) =
            next(&mut events, "messages", |e| matches!(e, Event::Messages(_))).await
        else {
            unreachable!()
        };
        let texts: Vec<&str> = shown
            .messages
            .iter()
            .map(|m| m.row.body_text.as_str())
            .collect();
        assert_eq!(texts.first(), Some(&"hay 10"), "five messages of context");
        assert_eq!(texts.last(), Some(&"hay 20"), "and everything after");
        api.shutdown().await;
    }

    #[test]
    fn quotes_in_replies_cached_before_comrade_kept_them() {
        use crate::graph::models::Sender;
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        store::prepare(&mut c).unwrap();
        let row = |id: &str, html: &str, text: &str| MessageRow {
            chat_id: ONE.into(),
            id: id.into(),
            message_type: "message".into(),
            sender: Sender::User {
                id: Some("u2".into()),
                name: Some("Robin Kline".into()),
            },
            created_at: 1,
            modified_at: 1,
            edited_at: None,
            deleted_at: None,
            reply_to_id: None,
            body_html: html.into(),
            body_text: text.into(),
            attachments: Vec::new(),
            event_detail: None,
            mentions: Vec::new(),
            importance: Default::default(),
            reactions: Vec::new(),
        };
        let quote = store::AttachmentRow {
            kind: store::AttachmentKind::Quote,
            name: None,
            url: None,
            quote: None,
        };
        let original = row(
            "1",
            "<p>the plan</p><p>for today</p>",
            "the plan\nfor today",
        );
        store::upsert_messages(&mut c, &[original]).unwrap();
        let mut reply = row("2", r#"<attachment id="1"></attachment><p>yes</p>"#, "yes");
        reply.attachments = vec![quote.clone()];
        assert_eq!(
            to_message(&c, reply.clone(), ME).quote,
            Some(Quoted {
                message_id: Some("1".into()),
                sender: Some("Robin Kline".into()),
                mine: false,
                preview: "the plan for today".into(),
            })
        );
        // Not cached: no quote.
        reply.body_html = r#"<attachment id="9"></attachment><p>yes</p>"#.into();
        assert_eq!(to_message(&c, reply, ME).quote, None);
        // Kept with the reply: as Teams kept it.
        let mut reply = row("3", r#"<attachment id="1"></attachment><p>ok</p>"#, "ok");
        reply.attachments = vec![store::AttachmentRow {
            quote: Some(store::Quote {
                message_id: Some("1".into()),
                sender_id: Some(ME.into()),
                sender: Some("Megan Bowen".into()),
                preview: "the plan".into(),
            }),
            ..quote
        }];
        let quoted = to_message(&c, reply, ME).quote.unwrap();
        assert_eq!((quoted.preview.as_str(), quoted.mine), ("the plan", true));
    }

    #[test]
    fn notification_text() {
        use crate::graph::models::Sender;
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        store::prepare(&mut c).unwrap();
        store::upsert_chat(
            &c,
            &store::ChatRow {
                id: ONE.into(),
                chat_type: crate::graph::models::ChatType::OneOnOne,
                topic: None,
                last_message_at: None,
                last_read_at: None,
            },
        )
        .unwrap();
        let row = |id: &str, from: &str, name: &str, text: &str| MessageRow {
            chat_id: ONE.into(),
            id: id.into(),
            message_type: "message".into(),
            sender: Sender::User {
                id: Some(from.into()),
                name: Some(name.into()),
            },
            created_at: 1,
            modified_at: 1,
            edited_at: None,
            deleted_at: None,
            reply_to_id: None,
            body_html: String::new(),
            body_text: text.into(),
            attachments: Vec::new(),
            importance: Default::default(),
            reactions: Vec::new(),
            event_detail: None,
            mentions: Vec::new(),
        };
        // Only yours: nothing.
        let mine = [row("1", ME, "Megan Bowen", "hi")];
        assert_eq!(notification(&c, ONE, &mine, ME).unwrap(), None);
        // A 1:1 chat: the sender's name; whitespace collapsed; the last three.
        let new = [
            row("1", "u2", "Robin Kline", "one"),
            row("2", "u2", "Robin Kline", "two\n\nlines"),
            row("3", "u2", "Robin Kline", "three"),
            row("4", "u2", "Robin Kline", "four"),
        ];
        let n = notification(&c, ONE, &new, ME).unwrap().unwrap();
        assert_eq!(n.summary, "Robin Kline");
        assert_eq!(n.body, "two lines\nthree\nfour");
        // Several people: first names on each line; long text cut.
        let long = "x".repeat(400);
        let new = [
            row("1", "u3", "Adele Vance", "hi"),
            row("2", "u2", "Robin Kline", &long),
        ];
        let n = notification(&c, ONE, &new, ME).unwrap().unwrap();
        assert!(n.body.starts_with("Adele: hi\nRobin: xxx"));
        assert_eq!(n.body.chars().count(), NOTIFICATION_TEXT);
        assert!(n.body.ends_with('…'));
        // A mention names who mentioned you, even if someone wrote after.
        let mut mention = row("1", "u3", "Adele Vance", "@Megan look");
        mention.mentions = vec![store::MentionRow {
            id: 0,
            user_id: Some(ME.into()),
            everyone: false,
        }];
        let new = [mention, row("2", "u2", "Robin Kline", "+1")];
        let n = notification(&c, ONE, &new, ME).unwrap().unwrap();
        assert_eq!(n.summary, "Adele Vance mentioned you");
        // Urgent says so first.
        let mut urgent = row("1", "u2", "Robin Kline", "the build is down");
        urgent.importance = store::Importance::Urgent;
        let n = notification(&c, ONE, &[urgent], ME).unwrap().unwrap();
        assert_eq!(n.summary, "Urgent: Robin Kline");
    }

    #[test]
    fn reactions_by_emoji_with_names() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        store::prepare(&mut c).unwrap();
        let member = |id: &str, name: &str| store::MemberRow {
            user_id: id.into(),
            display_name: Some(name.into()),
            email: None,
        };
        store::set_members(
            &mut c,
            ONE,
            &[member("u2", "Robin Kline"), member(ME, "Megan Bowen")],
        )
        .unwrap();
        let reaction = |emoji: &str, user: Option<&str>| store::ReactionRow {
            emoji: emoji.into(),
            user_id: user.map(str::to_owned),
        };
        let row = MessageRow {
            chat_id: ONE.into(),
            id: "1".into(),
            message_type: "message".into(),
            sender: crate::graph::models::Sender::User {
                id: Some("u2".into()),
                name: Some("Robin Kline".into()),
            },
            created_at: 1,
            modified_at: 1,
            edited_at: None,
            deleted_at: None,
            reply_to_id: None,
            body_html: "<p>ship it?</p>".into(),
            body_text: "ship it?".into(),
            attachments: Vec::new(),
            event_detail: None,
            mentions: Vec::new(),
            importance: Default::default(),
            reactions: vec![
                reaction("👍", Some("u2")),
                reaction("🎉", Some("u9")),
                reaction("👍", Some(ME)),
                reaction("🎉", None),
            ],
        };
        let summary = |emoji: &str, names: &[&str], mine| Reactions {
            emoji: emoji.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
            mine,
        };
        assert_eq!(
            to_message(&c, row, ME).reactions,
            [
                summary("👍", &["Robin Kline", "You"], true),
                summary("🎉", &["Someone", "Someone"], false),
            ]
        );
    }

    #[tokio::test]
    async fn reacts_at_once_and_takes_it_back_if_teams_refuses() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            let Some(action) = path.strip_prefix(&format!("/v1.0/chats/{GROUP}/messages/1/"))
            else {
                return Reply::json(200, r#"{"value":[]}"#);
            };
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
            let emoji = body["reactionType"].as_str().unwrap().to_owned();
            seen.lock().unwrap().push(format!("{action} {emoji}"));
            match (action, emoji.as_str()) {
                ("setReaction", "🎉") => Reply::status(403),
                // As Graph might know one an old client made.
                ("unsetReaction", "❤️") => Reply::status(404),
                _ => Reply::status(204),
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        store
            .call(|c| {
                store::upsert_chat(
                    c,
                    &store::ChatRow {
                        id: GROUP.into(),
                        chat_type: crate::graph::models::ChatType::Group,
                        topic: Some("Release planning".into()),
                        last_message_at: None,
                        last_read_at: None,
                    },
                )?;
                store::upsert_messages(
                    c,
                    &[MessageRow {
                        chat_id: GROUP.into(),
                        id: "1".into(),
                        message_type: "message".into(),
                        sender: crate::graph::models::Sender::User {
                            id: Some("u2".into()),
                            name: Some("Robin Kline".into()),
                        },
                        created_at: 1,
                        modified_at: 1,
                        edited_at: None,
                        deleted_at: None,
                        reply_to_id: None,
                        body_html: "<p>ship it?</p>".into(),
                        body_text: "ship it?".into(),
                        attachments: Vec::new(),
                        event_detail: None,
                        mentions: Vec::new(),
                        importance: Default::default(),
                        reactions: vec![store::ReactionRow {
                            emoji: "❤️".into(),
                            user_id: Some(ME.into()),
                        }],
                    }],
                )
            })
            .await
            .unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        api.send(Command::OpenChat {
            chat_id: GROUP.into(),
        });
        // Each time the messages show, the reactions you've made.
        let mine = |e: &Event| match e {
            Event::Messages(m) => m.messages.first().map(|m| {
                m.reactions
                    .iter()
                    .filter(|r| r.mine)
                    .map(|r| r.emoji.clone())
                    .collect::<Vec<_>>()
            }),
            _ => None,
        };
        next(&mut events, "messages", |e| mine(e).is_some()).await;
        let react = |emoji: &str, on| Command::React {
            chat_id: GROUP.into(),
            message_id: "1".into(),
            emoji: emoji.into(),
            on,
        };

        api.send(react("👍", true));
        next(&mut events, "👍 shown", |e| {
            mine(e) == Some(vec!["❤️".into(), "👍".into()])
        })
        .await;

        // Refused: shown, then taken back, and said so.
        api.send(react("🎉", true));
        next(&mut events, "🎉 shown", |e| {
            mine(e).is_some_and(|m| m.contains(&"🎉".to_owned()))
        })
        .await;
        // The messages change back first, then the error comes.
        let (mut error, mut shown) = (None, None);
        next(&mut events, "🎉 gone", |e| {
            if let Event::Error(text) = e {
                error = Some(text.clone());
            }
            if let Some(now) = mine(e) {
                shown = Some(now);
            }
            error.is_some() && shown == Some(vec!["❤️".into(), "👍".into()])
        })
        .await;
        assert!(error.unwrap().starts_with("Couldn't react"));

        // An old client's ❤️ is "heart" to Graph, maybe.
        api.send(react("❤️", false));
        next(&mut events, "❤️ gone", |e| {
            mine(e) == Some(vec!["👍".into()])
        })
        .await;
        api.send(react("👍", false));
        next(&mut events, "👍 gone", |e| mine(e) == Some(vec![])).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, Event::Error(_))),
            "only 🎉 failed"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "setReaction 👍",
                "setReaction 🎉",
                "unsetReaction ❤️",
                "unsetReaction heart",
                "unsetReaction 👍",
            ]
        );
    }

    #[test]
    fn what_you_can_react_with() {
        assert!(QUICK_REACTIONS.iter().all(|(e, _)| can_react_with(e)));
        assert!(can_react_with("🎉"));
        assert!(can_react_with("👍🏽"));
        assert!(!can_react_with("custom"));
        assert!(!can_react_with("パーティー"));
        assert!(!can_react_with(""));
    }

    #[tokio::test]
    async fn sends_in_order_and_reports_failures() {
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            if path.starts_with("/v1.0/me/chats?") {
                Reply::json(200, r#"{"value":[]}"#)
            } else if req.method == "POST" && path == format!("/v1.0/chats/{GROUP}/messages") {
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                let html = body["body"]["content"].as_str().unwrap().to_owned();
                if html.contains("fail") {
                    return Reply::status(504);
                }
                let message = serde_json::json!({
                    "id": "1765000000001", "messageType": "message",
                    "createdDateTime": "2025-12-06T05:46:40Z",
                    "lastModifiedDateTime": "2025-12-06T05:46:40Z",
                    "from": {"user": {"id": ME, "displayName": "Megan Bowen"}},
                    "body": {"contentType": "html", "content": html},
                });
                Reply::json(201, &message.to_string())
            } else if req.method == "POST"
                && path == format!("/v1.0/chats/{GROUP}/messages/replyWithQuote")
            {
                // As Graph answers: the quote's place in the body, and what
                // it quotes as an attachment.
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                let quoted = body["messageIds"][0].as_str().unwrap();
                let html = body["replyMessage"]["body"]["content"].as_str().unwrap();
                let reference = serde_json::json!({
                    "messageId": quoted,
                    "messagePreview": "first <b>&",
                    "messageSender": {"application": null, "device": null,
                        "user": {"userIdentityType": "aadUser", "id": ME, "displayName": "Megan Bowen"}},
                });
                let message = serde_json::json!({
                    "id": "1765000000002", "messageType": "message",
                    "createdDateTime": "2025-12-06T05:46:41Z",
                    "lastModifiedDateTime": "2025-12-06T05:46:41Z",
                    "from": {"user": {"id": ME, "displayName": "Megan Bowen"}},
                    "body": {"contentType": "html",
                        "content": format!("<attachment id=\"{quoted}\"></attachment>{html}")},
                    "attachments": [{"id": quoted, "contentType": "messageReference",
                        "contentUrl": null, "name": null, "thumbnailUrl": null,
                        "content": reference.to_string()}],
                });
                Reply::json(201, &message.to_string())
            } else {
                Reply::json(200, r#"{"value":[]}"#)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        store
            .call(|c| {
                store::upsert_chat(
                    c,
                    &store::ChatRow {
                        id: GROUP.into(),
                        chat_type: crate::graph::models::ChatType::Group,
                        topic: Some("Release planning".into()),
                        last_message_at: None,
                        last_read_at: None,
                    },
                )
            })
            .await
            .unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        api.send(Command::OpenChat {
            chat_id: GROUP.into(),
        });
        let quote = Some("1765000000001".to_owned());
        for (local_id, text, quote) in [
            (1, "first <b>&", None),
            (2, "second\nline", quote),
            (3, "fail", None),
        ] {
            api.send(Command::Send {
                chat_id: GROUP.into(),
                text: text.into(),
                local_id,
                quote,
                mentions: Vec::new(),
                pictures: Vec::new(),
            });
        }
        let mut sent = Vec::new();
        let mut shown = Vec::new();
        let mut quotes = Vec::new();
        next(&mut events, "third result", |e| {
            match e {
                Event::Sent {
                    local_id, error, ..
                } => sent.push((*local_id, error.is_some())),
                Event::Messages(m) => {
                    shown = m.messages.iter().map(|m| m.row.body_text.clone()).collect();
                    quotes = m.messages.iter().map(|m| m.quote.clone()).collect();
                }
                _ => {}
            }
            sent.len() == 3
        })
        .await;
        assert_eq!(sent, [(1, false), (2, false), (3, true)]);
        assert_eq!(shown, ["first <b>&", "second\nline"]);
        assert_eq!(
            quotes,
            [
                None,
                Some(Quoted {
                    message_id: Some("1765000000001".into()),
                    sender: Some("Megan Bowen".into()),
                    mine: true,
                    preview: "first <b>&".into(),
                })
            ]
        );

        let posts: Vec<String> = server
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .map(|r| {
                let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                match body.get("replyMessage") {
                    Some(reply) => format!(
                        "{} quoting {}",
                        reply["body"]["content"].as_str().unwrap(),
                        body["messageIds"]
                    ),
                    None => body["body"]["content"].as_str().unwrap().to_owned(),
                }
            })
            .collect();
        assert_eq!(
            posts,
            [
                "first &lt;b&gt;&amp;",
                "second<br>line quoting [\"1765000000001\"]",
                "fail"
            ]
        );
        api.shutdown().await;
    }

    fn group_chat_row() -> store::ChatRow {
        store::ChatRow {
            id: GROUP.into(),
            chat_type: crate::graph::models::ChatType::Group,
            topic: Some("Release planning".into()),
            last_message_at: None,
            last_read_at: None,
        }
    }

    fn graph_message(id: &str, from: &str, html: &str, modified: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "messageType": "message",
            "createdDateTime": "2025-12-06T05:46:40Z",
            "lastModifiedDateTime": modified,
            "from": {"user": {"id": from, "displayName": "Someone"}},
            "body": {"contentType": "html", "content": html},
            "mentions": [{"id": 0, "mentionText": "Robin",
                "mentioned": {"user": {"id": "u-robin", "displayName": "Robin Kline"}}}],
        })
    }

    #[tokio::test]
    async fn edits_deletes_and_brings_back_your_messages() {
        const MINE: &str = "1765000000001";
        let edited = Arc::new(std::sync::Mutex::new(None::<String>));
        let current = edited.clone();
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            let me_path = format!("/v1.0/chats/{GROUP}/messages/{MINE}");
            if path.starts_with("/v1.0/me/chats?") {
                Reply::json(200, r#"{"value":[]}"#)
            } else if req.method == "PATCH" && path == me_path {
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                *current.lock().unwrap() =
                    Some(body["body"]["content"].as_str().unwrap().to_owned());
                Reply::status(204)
            } else if req.method == "GET" && path == me_path {
                let html = current.lock().unwrap().clone().unwrap();
                let message = graph_message(MINE, ME, &html, "2025-12-06T06:00:00Z");
                Reply::json(200, &message.to_string())
            } else if req.method == "POST"
                && (path == format!("/v1.0/users/{ME}/chats/{GROUP}/messages/{MINE}/softDelete")
                    || path
                        == format!("/v1.0/users/{ME}/chats/{GROUP}/messages/{MINE}/undoSoftDelete"))
            {
                assert!(req.body.is_empty(), "no body: {}", req.body);
                Reply::status(204)
            } else if path.contains("/messages?") || path.ends_with("/members") {
                Reply::json(200, r#"{"value":[]}"#)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        let rows = [
            graph_message(
                MINE,
                ME,
                "<attachment id=\"9\"></attachment><p>old <at id=\"0\">Robin</at></p>",
                "2025-12-06T05:46:40Z",
            ),
            graph_message(
                "1765000000002",
                "u-robin",
                "<p>theirs</p>",
                "2025-12-06T05:46:40Z",
            ),
            graph_message(
                "1765000000003",
                ME,
                "<p><img src=\"https://example.com/a.png\"></p>",
                "2025-12-06T05:46:40Z",
            ),
        ]
        .map(|m| {
            let m: crate::graph::models::ChatMessage = serde_json::from_value(m).unwrap();
            MessageRow::from_graph(GROUP, &m).unwrap()
        });
        store
            .call(move |c| {
                store::upsert_chat(c, &group_chat_row())?;
                store::upsert_messages(c, &rows)
            })
            .await
            .unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        api.send(Command::OpenChat {
            chat_id: GROUP.into(),
        });
        let Event::Messages(shown) =
            next(&mut events, "messages", |e| matches!(e, Event::Messages(_))).await
        else {
            unreachable!()
        };
        let flags: Vec<(bool, bool)> = shown
            .messages
            .iter()
            .map(|m| (m.can_edit, m.can_delete))
            .collect();
        // Yours; someone else's; yours with an image, which an edit loses.
        assert_eq!(flags, [(true, true), (false, false), (false, true)]);
        let draft = edit_draft(&shown.messages[0].row);
        assert_eq!(draft.text, "old @Robin");
        assert_eq!(draft.mentions[0].user_id, "u-robin");

        // Edited: the quote's place kept, the mention sent again.
        api.send(Command::Edit {
            chat_id: GROUP.into(),
            message_id: MINE.into(),
            text: "new @Robin Kline".into(),
            local_id: 7,
            mentions: vec![Person {
                user_id: "u-robin".into(),
                name: "Robin Kline".into(),
                email: None,
            }],
        });
        let Event::Sent {
            local_id, error, ..
        } = next(&mut events, "edited", |e| matches!(e, Event::Sent { .. })).await
        else {
            unreachable!()
        };
        assert_eq!((local_id, error), (7, None));
        let patch = server
            .requests()
            .into_iter()
            .find(|r| r.method == "PATCH")
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&patch.body).unwrap();
        assert_eq!(
            body["body"]["content"],
            "<attachment id=\"9\"></attachment>new <at id=\"0\">Robin Kline</at>"
        );
        assert_eq!(body["mentions"][0]["mentioned"]["user"]["id"], "u-robin");
        let text_of_mine = |m: &ChatMessages| {
            let mine = m.messages.iter().find(|m| m.row.id == MINE).unwrap();
            (mine.row.body_text.clone(), mine.row.deleted_at.is_some())
        };
        let mut seen = (String::new(), false);
        next(&mut events, "edit shown", |e| {
            if let Event::Messages(m) = e {
                seen = text_of_mine(m);
            }
            seen.0 == "new Robin Kline"
        })
        .await;

        // Deleted at once, and back.
        api.send(Command::Delete {
            chat_id: GROUP.into(),
            message_id: MINE.into(),
        });
        next(
            &mut events,
            "deleted",
            |e| matches!(e, Event::Messages(m) if text_of_mine(m) == (String::new(), true)),
        )
        .await;
        api.send(Command::Undelete {
            chat_id: GROUP.into(),
            message_id: MINE.into(),
        });
        next(&mut events, "back", |e| {
            matches!(e, Event::Messages(m) if text_of_mine(m) == ("new Robin Kline".into(), false))
        })
        .await;
        api.shutdown().await;
    }

    #[tokio::test]
    async fn finds_people_and_starts_chats() {
        const NEW: &str = "19:new_chat@unq.gbl.spaces";
        let server = TestServer::start(move |req| {
            let path = percent_encoding::percent_decode_str(&req.path)
                .decode_utf8()
                .unwrap()
                .into_owned();
            if path.starts_with("/v1.0/me/chats?") {
                Reply::json(200, r#"{"value":[]}"#)
            } else if path.starts_with("/v1.0/users?") {
                assert_eq!(req.header("ConsistencyLevel"), Some("eventual"));
                Reply::json(
                    200,
                    &serde_json::json!({"value": [
                        {"id": "u-robin", "displayName": "Robin Kline"},
                        {"id": "u-robert", "displayName": "Robert Directory", "mail": "robert@example.com"},
                        {"id": ME, "displayName": "Megan Bowen"},
                        {"id": "u-noname", "displayName": null},
                    ]})
                    .to_string(),
                )
            } else if req.method == "POST" && path == "/v1.0/chats" {
                Reply::json(201, &format!(r#"{{"id":"{NEW}","chatType":"oneOnOne"}}"#))
            } else if path == format!("/v1.0/chats/{NEW}/members") {
                Reply::json(
                    200,
                    &serde_json::json!({"value": [
                        {"id": "m1", "displayName": "Megan Bowen", "userId": ME},
                        {"id": "m2", "displayName": "Robert Directory", "userId": "u-robert"},
                    ]})
                    .to_string(),
                )
            } else if path.contains("/messages?") {
                Reply::json(200, r#"{"value":[]}"#)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let store = Store::open_in_memory().unwrap();
        store
            .call(|c| {
                store::upsert_chat(c, &group_chat_row())?;
                store::set_members(
                    c,
                    GROUP,
                    &[
                        store::MemberRow {
                            user_id: ME.into(),
                            display_name: Some("Megan Bowen".into()),
                            email: None,
                        },
                        store::MemberRow {
                            user_id: "u-robin".into(),
                            display_name: Some("Robin Kline".into()),
                            email: Some("robin@example.com".into()),
                        },
                    ],
                )
            })
            .await
            .unwrap();
        let (api, mut events) = Api::start(
            graph,
            store,
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        let names =
            |people: &[Person]| -> Vec<String> { people.iter().map(|p| p.name.clone()).collect() };
        api.send(Command::FindPeople {
            query: "rob".into(),
        });
        let Event::People {
            people, complete, ..
        } = next(&mut events, "known", |e| matches!(e, Event::People { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(
            (names(&people), complete),
            (vec!["Robin Kline".to_owned()], false)
        );
        let Event::People {
            people,
            complete,
            error,
            ..
        } = next(&mut events, "found", |e| matches!(e, Event::People { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(
            (names(&people), complete, error),
            (
                vec!["Robin Kline".to_owned(), "Robert Directory".to_owned()],
                true,
                None
            )
        );
        // Typing on: the old query's answer is dropped, and one letter
        // isn't enough for Graph.
        let before = server.requests().len();
        api.send(Command::FindPeople { query: "m".into() });
        let Event::People {
            people, complete, ..
        } = next(&mut events, "one letter", |e| {
            matches!(e, Event::People { .. })
        })
        .await
        else {
            unreachable!()
        };
        assert!(people.is_empty() && complete, "not you: {people:?}");
        tokio::time::sleep(PEOPLE_PAUSE * 2).await;
        assert!(
            !server.requests()[before..]
                .iter()
                .any(|r| r.path.starts_with("/v1.0/users")),
        );

        api.send(Command::StartChat {
            people: vec![Person {
                user_id: "u-robert".into(),
                name: "Robert Directory".into(),
                email: None,
            }],
            topic: Some("ignored for two".into()),
        });
        let Event::ChatStarted(started) = next(&mut events, "started", |e| {
            matches!(e, Event::ChatStarted(_))
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(started.as_deref(), Ok(NEW));
        let post = server
            .requests()
            .into_iter()
            .find(|r| r.method == "POST" && r.path == "/v1.0/chats")
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
        assert_eq!(body["chatType"], "oneOnOne");
        assert!(body.get("topic").is_none());
        let binds: Vec<&str> = body["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["user@odata.bind"].as_str().unwrap())
            .collect();
        assert_eq!(
            binds,
            [
                format!("https://graph.microsoft.com/v1.0/users('{ME}')"),
                "https://graph.microsoft.com/v1.0/users('u-robert')".to_owned()
            ]
        );
        assert_eq!(body["members"][0]["roles"][0], "owner");
        next(&mut events, "chat listed", |e| {
            matches!(e, Event::Chats(chats)
                if chats.iter().any(|c| c.id == NEW && c.title == "Robert Directory"))
        })
        .await;
        api.shutdown().await;
    }

    #[tokio::test]
    async fn sets_your_presence_and_status() {
        let server = TestServer::start(move |req| {
            if req.path.starts_with("/v1.0/me/chats") {
                Reply::json(200, r#"{"value":[]}"#)
            } else if req.path.starts_with(&format!("/v1.0/users/{ME}/presence/")) {
                Reply::status(200)
            } else {
                Reply::status(404)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = crate::test_server::test_graph_granted(
            &server,
            &dir,
            "User.Read Chat.ReadWrite Presence.ReadWrite",
        )
        .await;
        let (api, mut events) = Api::start(
            graph,
            Store::open_in_memory().unwrap(),
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: true,
            },
        );
        let presence_posts = |server: &TestServer| -> Vec<(String, serde_json::Value)> {
            server
                .requests()
                .into_iter()
                .filter(|r| r.path.contains("/presence/"))
                .map(|r| {
                    let action = r.path.rsplit('/').next().unwrap().to_owned();
                    let body = serde_json::from_str(&r.body).unwrap_or_default();
                    (action, body)
                })
                .collect()
        };
        next(&mut events, "presence", |e| {
            matches!(e, Event::Presence(PresenceStatus::Set { chosen: None, .. }))
        })
        .await;
        // The session is set as soon as comrade starts.
        let wait = async {
            while presence_posts(&server).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap();
        let (action, body) = presence_posts(&server).remove(0);
        assert_eq!(action, "setPresence");
        assert_eq!(body["sessionId"], "client");
        assert_eq!(body["expirationDuration"], "PT1H");
        assert!(
            ["Available", "Away"].contains(&body["availability"].as_str().unwrap()),
            "{body}"
        );

        api.send(Command::SetStatus(Some(Status::DoNotDisturb)));
        next(&mut events, "chosen", |e| {
            matches!(
                e,
                Event::Presence(PresenceStatus::Set {
                    chosen: Some(Status::DoNotDisturb),
                    ..
                })
            )
        })
        .await;
        api.send(Command::SetStatus(None));
        next(&mut events, "automatic", |e| {
            matches!(e, Event::Presence(PresenceStatus::Set { chosen: None, .. }))
        })
        .await;
        api.shutdown().await;
        let actions: Vec<(String, serde_json::Value)> = presence_posts(&server)
            .into_iter()
            .filter(|(action, _)| action != "setPresence")
            .collect();
        assert_eq!(
            actions,
            [
                (
                    "setUserPreferredPresence".to_owned(),
                    serde_json::json!({"availability": "DoNotDisturb", "activity": "DoNotDisturb"})
                ),
                (
                    "clearUserPreferredPresence".to_owned(),
                    serde_json::Value::Null
                ),
                (
                    "clearPresence".to_owned(),
                    serde_json::json!({"sessionId": "client"})
                ),
            ]
        );
    }

    #[tokio::test]
    async fn presence_waits_for_a_new_sign_in() {
        let server = TestServer::start(|req| {
            assert!(!req.path.contains("/presence/"), "{}", req.path);
            Reply::json(200, r#"{"value":[]}"#)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = test_graph(&server, &dir).await;
        let (api, mut events) = Api::start(
            graph,
            Store::open_in_memory().unwrap(),
            ApiOptions {
                user_id: ME.into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: true,
            },
        );
        next(&mut events, "needs sign-in", |e| {
            matches!(e, Event::Presence(PresenceStatus::NeedsSignIn))
        })
        .await;
        api.send(Command::SetStatus(Some(Status::Busy)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        api.shutdown().await;
    }
}
