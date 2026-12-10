//! The window: the chat list on the left, with how live updates and syncing
//! are going at its foot; the open chat's messages and the compose box on
//! the right, in a column. While the core starts, or if it can't, the window
//! says what's happening instead.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use comrade_core::api::{
    Api, Command, Draft, Event, Person, PresenceStatus, QUICK_REACTIONS, Reactions, Status,
    SyncStatus, can_react_with,
};
use comrade_core::notify::DesktopNotifier;
use comrade_core::push::PushStatus;
use comrade_core::store::Importance;
use gpui::{
    Anchor, AnyElement, App, ClickEvent, ClipboardEntry, ClipboardItem, Context, Div, ElementId,
    Entity, ExternalPaths, FocusHandle, Focusable, Font, FontFallbacks, FontStyle, FontWeight,
    Hsla, ImageSource, Interactivity, KeyDownEvent, Keystroke, ListAlignment, MouseButton,
    ObjectFit, PathPromptOptions, ScrollStrategy, SharedString, Stateful, StrikethroughStyle,
    StyleRefinement, StyledImage, StyledText, Subscription, Task, TextRun, UnderlineStyle,
    UniformListScrollHandle, Window, div, font, img, prelude::*, px, relative, uniform_list,
};
use gpui_base::{Selectable, TextSelection};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_component::tooltip::Tooltip;

use crate::backend::{self, Source, Update};
use crate::images::{self, Attached, Images, Look};
use crate::keys::{Action, Keymap};
use crate::model::{
    Block, ChatItem, MessageItem, Messages, Piece, Quote, Rgb, clock, colors, mention_at,
    mention_matches, mention_text, mentioned, presence_line,
};
use crate::text::MessageText;

/// How tall a message counts as until it has been on screen, for the
/// scroll bar.
const ESTIMATED_MESSAGE: f32 = 48.0;
/// The box an image of unknown size gets until it's here.
const PLACEHOLDER: (f32, f32) = (240.0, 160.0);
const SIDEBAR_WIDTH: f32 = 300.0;
/// The chat list's heading and the chat's title line.
const HEADER_HEIGHT: f32 = 56.0;
/// The open chat is a column this wide at most, padding included,
/// centred in its pane, so lines stay short enough to read.
const COLUMN_WIDTH: f32 = 820.0;
/// The column's padding on each side.
const COLUMN_PADDING: f32 = 28.0;
/// The hover group of a message's text, for its Reply button.
const MESSAGE_GROUP: &str = "message";
/// How long a message a quote led to stays lit up.
const FLASH: std::time::Duration = std::time::Duration::from_millis(1200);
/// A picture waiting to be sent, over the compose box.
const THUMBNAIL: f32 = 72.0;

/// The desktop's fonts, by name: GPUI resolves families by name only.
#[derive(Debug, Clone)]
pub struct Fonts {
    pub sans: SharedString,
    pub mono: SharedString,
    /// For emoji on their own (reactions), in colour.
    pub emoji: Font,
}

impl Fonts {
    /// Ask fontconfig, as GPUI's own default on Linux is Zed's font.
    pub fn from_fontconfig() -> Self {
        let family = |pattern: &str| -> Option<SharedString> {
            let output = std::process::Command::new("fc-match")
                .args(["-f", "%{family[0]}", pattern])
                .output()
                .ok()?;
            let name = String::from_utf8(output.stdout).ok()?;
            (output.status.success() && !name.is_empty()).then(|| name.into())
        };
        let sans = family("sans-serif").unwrap_or_else(|| ".SystemUIFont".into());
        // GPUI takes each character from the first font that has it, and
        // an emoji font can't come first (it has no letters): so a font
        // without emoji, then the emoji font.
        let mut emoji = font(emoji_free(&sans).unwrap_or_else(|| sans.clone()));
        if let Some(colour) = family("emoji") {
            emoji.fallbacks = Some(FontFallbacks::from_fonts(vec![colour.to_string()]));
        }
        Self {
            mono: family("monospace").unwrap_or_else(|| ".ZedMono".into()),
            emoji,
            sans,
        }
    }
}

/// `sans`, or the first font after it in fontconfig's order, that has
/// letters but no emoji of its own: DejaVu Sans, say, has black and white
/// faces and hearts.
fn emoji_free(sans: &str) -> Option<SharedString> {
    let covers = |family: &str, char: &str| {
        std::process::Command::new("fc-list")
            .args([&format!(":family={family}:charset={char}"), "family"])
            .output()
            .is_ok_and(|output| !output.stdout.is_empty())
    };
    let plain =
        |family: &str| covers(family, "6d") && !covers(family, "1f606") && !covers(family, "2764");
    if plain(sans) {
        return Some(sans.to_owned().into());
    }
    let output = std::process::Command::new("fc-match")
        .args(["-s", "-f", "%{family[0]}\n", "sans-serif"])
        .output()
        .ok()?;
    let families = String::from_utf8(output.stdout).ok()?;
    families
        .lines()
        .take(16)
        .find(|family| plain(family))
        .map(|family| family.to_owned().into())
}

enum Phase {
    /// Starting the core: what it's doing.
    Starting(String),
    /// Waiting for you to sign in in the browser.
    SignIn {
        text: String,
        url: String,
    },
    /// The core couldn't start, and why.
    Failed(String),
    Running,
}

struct OpenChat {
    id: String,
    /// Oldest first; shared with the list's row renderer.
    messages: Arc<Vec<MessageItem>>,
    at_start: bool,
    loading_older: bool,
    /// Asked for older messages, and they haven't come yet.
    older_requested: bool,
    /// Asked the core to mark the chat read since it was last unread.
    mark_read_sent: bool,
    /// You marked it unread: it stays so while you look at it, until you
    /// open it again or write in it.
    held_unread: bool,
    /// Its members but you: who you can mention.
    members: Vec<Person>,
}

impl OpenChat {
    fn new(id: String) -> Self {
        Self {
            id,
            messages: Arc::default(),
            at_start: false,
            loading_older: false,
            older_requested: false,
            mark_read_sent: false,
            held_unread: false,
            members: Vec::new(),
        }
    }
}

/// A message on its way to Graph.
struct Pending {
    local_id: u64,
    chat_id: String,
    text: String,
    /// The message it replies to.
    quote: Option<Quote>,
    mentions: Vec<Person>,
    pictures: Vec<Attached>,
    /// An edit of one of your messages: its ID, and its text before on
    /// one line.
    edit: Option<(String, String)>,
}

/// One of your messages, being edited in the compose box.
struct Editing {
    message_id: String,
    /// Its text before, on one line, for the bar over the box.
    preview: String,
    /// What the box held before, back when you're done.
    saved: String,
    saved_mentions: Vec<Person>,
}

/// The chat's members over the compose box, while you type `@` and a name.
struct MentionList {
    /// Where the `@` is in the box.
    at: usize,
    people: Vec<Person>,
    /// The one Enter or Tab picks.
    selected: usize,
}

/// Picking people to start a chat with, in place of the open chat.
struct NewChat {
    query: Entity<InputState>,
    /// A group chat's name.
    topic: Entity<InputState>,
    /// What was searched for, trimmed: the results are for it.
    searched: String,
    /// The results, less the people picked.
    found: Vec<Person>,
    /// Still searching your organization.
    searching: bool,
    /// Why your organization couldn't be searched.
    error: Option<String>,
    picked: Vec<Person>,
    /// The result Enter picks.
    selected: usize,
    /// Asked Teams to start the chat.
    starting: bool,
    /// Why it couldn't.
    failed: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// Signing in again, at the foot of the chat list.
enum SignInLine {
    /// Signed out, and why: nothing reaches Teams until you sign in.
    Needed(String),
    /// Asked to sign in; the address comes next.
    Waiting,
    /// Sign in at `url`.
    Prompt {
        text: String,
        url: String,
    },
    Done(Result<(), String>),
}

pub struct Comrade {
    source: Source,
    runtime: tokio::runtime::Handle,
    fonts: Fonts,
    phase: Phase,
    api: Option<Api>,
    notifier: Option<Arc<DesktopNotifier>>,
    chats: Arc<Vec<ChatItem>>,
    open: Option<OpenChat>,
    /// The window's own focus, so its keys work before anything in it
    /// has focus.
    focus: FocusHandle,
    scroller: Entity<MessageScrollerState>,
    /// The chat list's, to keep the open chat in view.
    chat_list: UniformListScrollHandle,
    keys: Keymap,
    compose: Entity<TextareaState>,
    /// The images in messages, decoded.
    images: Entity<Images>,
    /// Unsent text in chats other than the open one.
    drafts: HashMap<String, String>,
    /// The message you're replying to in each chat, quoted above the
    /// compose box.
    replies: HashMap<String, Quote>,
    /// Your message being edited in each chat.
    editing: HashMap<String, Editing>,
    /// The people picked from the mention list for what you're writing,
    /// in each chat.
    picked: HashMap<String, Vec<Person>>,
    /// Pictures to send with the next message in each chat.
    attached: HashMap<String, Vec<Attached>>,
    mention_list: Option<MentionList>,
    /// Picking people for a new chat, in place of the open one.
    new_chat: Option<NewChat>,
    /// Your presence in Teams, if comrade sets it.
    presence: Option<PresenceStatus>,
    sign_in: Option<SignInLine>,
    /// The message a click on a quote scrolled to, lit up for a moment.
    flash: Option<String>,
    pending: Vec<Pending>,
    last_local_id: u64,
    push: Option<PushStatus>,
    sync: Option<SyncStatus>,
    /// The last thing that went wrong; clicking it dismisses it.
    error: Option<String>,
    /// Being opened, for the status line: its URL and what it is.
    opening: Option<(String, String)>,
    /// Chats with a desktop notification showing.
    notified: HashSet<String>,
    /// The window has focus.
    active: bool,
    title: String,
    /// Reads the backend's updates.
    _updates: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Comrade {
    pub fn new(
        source: Source,
        runtime: tokio::runtime::Handle,
        fonts: Fonts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let scroller = cx.new(|cx| {
            MessageScrollerState::new(0, cx)
                .with_alignment(ListAlignment::Bottom)
                .with_uniform_item_height(px(ESTIMATED_MESSAGE))
        });
        let compose = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .placeholder("Write a message")
                .submit_on_enter(true)
        });
        let images = cx.new(|_| Images::default());
        let view = cx.weak_entity();
        let subscriptions = vec![
            cx.subscribe_in(&compose, window, Self::on_compose),
            // Before the boxes have them: the mention list's keys, and ↑ to
            // edit.
            cx.intercept_keystrokes(move |event, window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this.intercept(&event.keystroke, window, cx) {
                        cx.stop_propagation();
                    }
                });
            }),
            // An image arrived: draw it.
            cx.observe(&images, |_, _, cx| cx.notify()),
            // The scroller notifies when it scrolls.
            cx.observe(&scroller, |this, _, cx| this.scrolled(cx)),
            cx.observe_window_activation(window, |this, window, cx| {
                this.active = window.is_window_active();
                this.mark_read_if_looking(cx);
            }),
            // Delete the subscription and stop Funnel on the way out.
            cx.on_app_quit(|this, _| {
                if let Some(api) = this.api.take() {
                    this.runtime.block_on(api.shutdown());
                }
                async {}
            }),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            source,
            runtime,
            fonts,
            phase: Phase::Starting("Starting…".into()),
            api: None,
            notifier: None,
            chats: Arc::default(),
            open: None,
            focus,
            scroller,
            chat_list: UniformListScrollHandle::new(),
            keys: Keymap::default(),
            compose,
            images,
            drafts: HashMap::new(),
            replies: HashMap::new(),
            editing: HashMap::new(),
            picked: HashMap::new(),
            attached: HashMap::new(),
            mention_list: None,
            new_chat: None,
            presence: None,
            sign_in: None,
            flash: None,
            pending: Vec::new(),
            last_local_id: 0,
            push: None,
            sync: None,
            error: None,
            opening: None,
            notified: HashSet::new(),
            active: window.is_window_active(),
            title: String::new(),
            _updates: None,
            _subscriptions: subscriptions,
        };
        this.start(window, cx);
        this
    }

    /// Start the core, and apply what it sends as it comes.
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.phase = Phase::Starting("Starting…".into());
        let mut updates = backend::start(self.source.clone(), &self.runtime);
        self._updates = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(first) = updates.recv().await {
                // Whatever else has arrived too, so a burst is drawn once.
                let mut batch = vec![first];
                while let Ok(next) = updates.try_recv() {
                    batch.push(next);
                }
                let applied = this.update_in(cx, |view, window, cx| {
                    for update in latest(batch) {
                        view.apply(update, window, cx);
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
            }
        }));
    }

    fn apply(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        match update {
            Update::Starting(text) => self.phase = Phase::Starting(text),
            Update::SignIn { text, url } => self.phase = Phase::SignIn { text, url },
            Update::Keys(keys) => self.keys = keys,
            Update::Failed(text) => {
                self.phase = Phase::Failed(text);
                self.api = None;
            }
            Update::Ready { api, notifier } => {
                let sender = api.sender();
                self.images.update(cx, |images, _| images.connect(sender));
                self.api = Some(api);
                self.notifier = notifier;
                self.phase = Phase::Running;
            }
            Update::Chats(chats) => {
                self.chats = Arc::new(chats);
                // Read now (here or elsewhere): mark it read again when
                // something new arrives.
                let read = self
                    .open
                    .as_ref()
                    .is_some_and(|o| self.chat(&o.id).is_some_and(|c| !c.unread));
                if read && let Some(open) = &mut self.open {
                    open.mark_read_sent = false;
                }
                self.mark_read_if_looking(cx);
            }
            Update::Messages(messages) => self.show_messages(messages, cx),
            Update::Core(event) => self.on_event(event, window, cx),
            Update::Quit => cx.quit(),
        }
    }

    fn on_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Sent {
                local_id,
                chat_id,
                error,
            } => {
                let Some(at) = self.pending.iter().position(|p| p.local_id == local_id) else {
                    return;
                };
                let pending = self.pending.remove(at);
                debug_assert_eq!(pending.chat_id, chat_id);
                match error {
                    Some(error) => {
                        self.error = Some(self.restore_failed(pending, &error, window, cx))
                    }
                    None => {
                        for picture in &pending.pictures {
                            forget(picture, cx);
                        }
                    }
                }
            }
            Event::ImageFetched { url, result } => {
                self.images
                    .update(cx, |images, cx| images.fetched(url, result, cx));
            }
            Event::Opened { url, error } => {
                let what = match self.opening.take() {
                    Some((opening, what)) if opening == url => what,
                    other => {
                        self.opening = other;
                        url
                    }
                };
                if let Some(error) = error {
                    self.error = Some(format!("Couldn't open {what}: {error}"));
                }
            }
            Event::Notify(notification) => {
                if self.looking_at() == Some(notification.chat_id.as_str()) {
                    return;
                }
                if let Some(notifier) = self.notifier.clone() {
                    self.notified.insert(notification.chat_id.clone());
                    self.runtime
                        .spawn(async move { notifier.show(&notification).await });
                }
            }
            Event::Push(status) => self.push = Some(status),
            Event::Sync(status) => self.sync = Some(status),
            Event::People {
                query,
                people,
                complete,
                error,
            } => {
                let Some(picker) = self.new_chat.as_mut().filter(|p| p.searched == query) else {
                    return;
                };
                picker.found = people
                    .into_iter()
                    .filter(|p| !picker.picked.iter().any(|q| q.user_id == p.user_id))
                    .collect();
                picker.searching = !complete;
                picker.error = error;
                picker.selected = picker.selected.min(picker.found.len().saturating_sub(1));
            }
            Event::ChatStarted(result) => {
                let Some(picker) = self.new_chat.as_mut().filter(|p| p.starting) else {
                    return;
                };
                match result {
                    Ok(chat_id) => {
                        self.close_new_chat(cx);
                        self.open_chat(chat_id, window, cx);
                    }
                    Err(why) => {
                        picker.starting = false;
                        picker.failed = Some(why);
                    }
                }
            }
            Event::Presence(status) => self.presence = Some(status),
            Event::SignInPrompt { text, url } => {
                self.sign_in = Some(SignInLine::Prompt { text, url })
            }
            Event::SignedIn(result) => self.sign_in = Some(SignInLine::Done(result)),
            // It signs in by itself at start; after, you sign in again from
            // the foot of the chat list.
            Event::SignedOut(why) => self.sign_in = Some(SignInLine::Needed(why)),
            Event::Error(message) => self.error = Some(message),
            // The backend turns these into their own updates; search comes
            // later.
            Event::Chats(_) | Event::Messages(_) | Event::SearchResults { .. } => {}
        }
    }

    /// The open chat's messages changed: tell the list which rows did, so it
    /// keeps the heights it measured and its place.
    fn show_messages(&mut self, messages: Messages, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut().filter(|o| o.id == messages.chat_id) else {
            return;
        };
        let oldest = |items: &[MessageItem]| items.first().map(|m| m.id.clone());
        // Ask again at the top only once older messages arrived; after a
        // failure, wait until you scroll up again.
        if !messages.loading_older && oldest(&open.messages) != oldest(&messages.items) {
            open.older_requested = false;
        }
        let first = open.messages.is_empty();
        let (range, count) = changed(&open.messages, &messages.items);
        let total = messages.items.len();
        open.messages = Arc::new(messages.items);
        open.at_start = messages.at_start;
        open.loading_older = messages.loading_older;
        open.members = messages.members;
        self.scroller.update(cx, |scroller, cx| {
            if first {
                scroller.reset(total, cx);
            } else if !range.is_empty() || count > 0 {
                scroller.splice(range, count, cx);
            }
        });
        self.mark_read_if_looking(cx);
    }

    /// The list scrolled: load older messages at the top, mark the chat
    /// read at the bottom.
    fn scrolled(&mut self, cx: &mut Context<Self>) {
        let top = self.scroller.read(cx).logical_scroll_top().item_ix;
        if let Some(open) = &mut self.open
            && top == 0
            && !open.messages.is_empty()
            && !open.at_start
            && !open.loading_older
            && !open.older_requested
        {
            open.older_requested = true;
            let chat_id = open.id.clone();
            self.command(Command::LoadOlder { chat_id });
        }
        self.mark_read_if_looking(cx);
    }

    fn on_compose(
        &mut self,
        _: &Entity<TextareaState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            // Shift+Enter is a new line.
            InputEvent::PressEnter { shift: false, .. } => self.send(window, cx),
            InputEvent::Focus => self.mark_read_if_looking(cx),
            InputEvent::Blur => {
                if self.mention_list.take().is_some() {
                    cx.notify();
                }
            }
            InputEvent::Change => {
                // Writing in a chat you marked unread reads it.
                self.stop_holding_unread(cx);
                self.update_mention_list(cx);
            }
            _ => {}
        }
    }

    fn command(&self, command: Command) {
        if let Some(api) = &self.api {
            api.send(command);
        }
    }

    fn chat(&self, id: &str) -> Option<&ChatItem> {
        self.chats.iter().find(|c| c.id == id)
    }

    /// Show a chat, with what you were writing in it.
    fn open_chat(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.close_new_chat(cx);
        if self.open.as_ref().is_none_or(|o| o.id != id) {
            self.mention_list = None;
            // Keep what you were writing in the chat you leave.
            let text = self.compose.read(cx).value().to_string();
            if let Some(old) = &self.open
                && !text.trim().is_empty()
            {
                self.drafts.insert(old.id.clone(), text);
            }
            let draft = self.drafts.remove(&id).unwrap_or_default();
            let placeholder = match self.chat(&id) {
                Some(chat) => format!("Message {}", chat.title),
                None => "Write a message".to_owned(),
            };
            self.compose.update(cx, |compose, cx| {
                compose.set_value(draft, window, cx);
                compose.set_placeholder(placeholder, window, cx);
            });
            self.open = Some(OpenChat::new(id.clone()));
            TextSelection::clear(window, cx);
            self.scroller
                .update(cx, |scroller, cx| scroller.reset(0, cx));
            self.command(Command::OpenChat {
                chat_id: id.clone(),
            });
        }
        if let Some(ix) = self.chats.iter().position(|c| c.id == id) {
            self.chat_list.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        self.compose
            .update(cx, |compose, cx| compose.focus(window, cx));
        self.stop_holding_unread(cx);
        cx.notify();
    }

    /// Open the chat `by` rows down the list from the open one (up, if
    /// negative); the first, if none is open.
    fn step_chat(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Running) || self.chats.is_empty() {
            return;
        }
        let at = self
            .open
            .as_ref()
            .and_then(|o| self.chats.iter().position(|c| c.id == o.id));
        let ix = match at {
            Some(at) => at.saturating_add_signed(by).min(self.chats.len() - 1),
            None => 0,
        };
        self.open_chat(self.chats[ix].id.clone(), window, cx);
    }

    /// Mark a chat unread, or read if it is, as Teams' "Mark as unread" and
    /// "Mark as read" do. The open chat stays unread while you look at it.
    fn toggle_read(&mut self, id: String, cx: &mut Context<Self>) {
        let unread = self.chat(&id).is_some_and(|c| c.unread);
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id) {
            open.held_unread = !unread;
        }
        self.command(if unread {
            Command::MarkRead { chat_id: id }
        } else {
            Command::MarkUnread { chat_id: id }
        });
        cx.notify();
    }

    /// You came back to the chat you marked unread: it's read again.
    fn stop_holding_unread(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.held_unread = false;
        }
        self.mark_read_if_looking(cx);
    }

    fn act(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Action::Quit => cx.quit(),
            Action::Refresh => {
                self.images.update(cx, |images, _| images.retry());
                self.command(Command::Refresh);
            }
            Action::NextChat => self.step_chat(1, window, cx),
            Action::PreviousChat => self.step_chat(-1, window, cx),
            Action::MarkUnread => {
                if let Some(open) = &self.open {
                    self.toggle_read(open.id.clone(), cx);
                }
            }
            Action::NewChat => self.open_new_chat(window, cx),
        }
    }

    /// Send what's in the compose box, with the pictures attached; or, if
    /// you're editing, save the edit.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        if self.api.is_none() {
            return;
        }
        let chat_id = open.id.clone();
        let value = self.compose.read(cx).value().to_string();
        let text = value.trim_end().trim_start_matches('\n').to_owned();
        let mentions = mentioned(&text, self.picked.get(&chat_id).map_or(&[], Vec::as_slice));
        let local_id = self.last_local_id + 1;
        // And what the box holds next, with whom it mentions.
        let (pending, (next, next_mentions)) = if let Some(editing) = self.editing.remove(&chat_id)
        {
            if text.trim().is_empty() {
                self.editing.insert(chat_id, editing);
                self.error =
                    Some("An edited message needs some text; to take it away, delete it.".into());
                cx.notify();
                return;
            }
            self.command(Command::Edit {
                chat_id: chat_id.clone(),
                message_id: editing.message_id.clone(),
                text: text.clone(),
                local_id,
                mentions: mentions.clone(),
            });
            let pending = Pending {
                local_id,
                chat_id,
                text,
                quote: None,
                mentions,
                pictures: Vec::new(),
                edit: Some((editing.message_id, editing.preview)),
            };
            // What you were writing before comes back.
            (pending, (editing.saved, editing.saved_mentions))
        } else {
            let pictures = self.attached.remove(&chat_id).unwrap_or_default();
            if text.trim().is_empty() && pictures.is_empty() {
                return;
            }
            let quote = self.replies.remove(&chat_id);
            self.command(Command::Send {
                chat_id: chat_id.clone(),
                text: text.clone(),
                local_id,
                quote: quote.as_ref().and_then(|q| q.message_id.clone()),
                mentions: mentions.clone(),
                pictures: pictures.iter().map(|a| a.picture.clone()).collect(),
            });
            let pending = Pending {
                local_id,
                chat_id,
                text,
                quote,
                mentions,
                pictures,
                edit: None,
            };
            (pending, (String::new(), Vec::new()))
        };
        self.last_local_id = local_id;
        let new = pending.edit.is_none();
        self.picked.insert(pending.chat_id.clone(), next_mentions);
        self.pending.push(pending);
        self.error = None;
        self.mention_list = None;
        self.set_compose(next, window, cx);
        if new {
            self.scroller
                .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
        }
        cx.notify();
    }

    /// Put `text` in the compose box, with the cursor at its end.
    fn set_compose(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let end = text.len();
        self.compose.update(cx, |compose, cx| {
            compose.set_value(text, window, cx);
            compose.set_selected_range(end..end, cx);
        });
    }

    /// Put a message that failed to send back where it was written, and an
    /// edit back to being edited. What to tell you.
    fn restore_failed(
        &mut self,
        pending: Pending,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let Pending {
            chat_id,
            text,
            quote,
            mentions,
            pictures,
            edit,
            ..
        } = pending;
        if let Some((message_id, preview)) = edit {
            // You're editing another one there now.
            if self.editing.contains_key(&chat_id) {
                return format!("Couldn't save your edit ({error}). It said: {text}");
            }
            let open = self.open.as_ref().is_some_and(|o| o.id == chat_id);
            let saved = if open {
                self.compose.read(cx).value().to_string()
            } else {
                self.drafts.remove(&chat_id).unwrap_or_default()
            };
            let saved_mentions = self
                .picked
                .insert(chat_id.clone(), mentions)
                .unwrap_or_default();
            self.editing.insert(
                chat_id.clone(),
                Editing {
                    message_id,
                    preview,
                    saved,
                    saved_mentions,
                },
            );
            if open {
                self.set_compose(text, window, cx);
            } else {
                self.drafts.insert(chat_id, text);
            }
            return format!("Couldn't save your edit: {error}. It's back in its compose box.");
        }
        self.restore_unsent(&chat_id, &text, window, cx);
        if let Some(quote) = quote {
            self.replies.entry(chat_id.clone()).or_insert(quote);
        }
        self.picked
            .entry(chat_id.clone())
            .or_default()
            .extend(mentions);
        if !pictures.is_empty() {
            let since = self.attached.remove(&chat_id).unwrap_or_default();
            self.attached
                .insert(chat_id, pictures.into_iter().chain(since).collect());
        }
        format!("Couldn't send: {error}. The message is back in its compose box.")
    }

    /// Put a message that failed to send back where it was written, above
    /// anything written since.
    fn restore_unsent(
        &mut self,
        chat_id: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let join = |failed: &str, since: &str| match (failed.trim(), since.trim()) {
            (_, "") => failed.to_owned(),
            ("", _) => since.to_owned(),
            _ => format!("{failed}\n{since}"),
        };
        if let Some(editing) = self.editing.get_mut(chat_id) {
            // Back once you're done editing.
            editing.saved = join(text, &editing.saved);
        } else if self.open.as_ref().is_some_and(|o| o.id == chat_id) {
            let since = self.compose.read(cx).value().to_string();
            self.set_compose(join(text, &since), window, cx);
        } else {
            let since = self.drafts.remove(chat_id).unwrap_or_default();
            self.drafts.insert(chat_id.to_owned(), join(text, &since));
        }
    }

    /// Reply to a message in the open chat: it's quoted above the compose
    /// box until you send or cancel.
    fn start_reply(&mut self, quote: Quote, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        self.replies.insert(open.id.clone(), quote);
        self.compose
            .update(cx, |compose, cx| compose.focus(window, cx));
        cx.notify();
    }

    /// Add your reaction to a message in the open chat, or take it away.
    fn react(&mut self, message_id: &str, emoji: &str, on: bool) {
        let Some(open) = &self.open else { return };
        self.command(Command::React {
            chat_id: open.id.clone(),
            message_id: message_id.to_owned(),
            emoji: emoji.to_owned(),
            on,
        });
    }

    /// Stop replying in the open chat; whether you were.
    fn cancel_reply(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.open else { return false };
        let was = self.replies.remove(&open.id).is_some();
        cx.notify();
        was
    }

    /// Scroll to a quoted message and light it up for a moment, if it's
    /// loaded.
    fn show_quoted(&mut self, message_id: &str, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let Some(ix) = open.messages.iter().position(|m| m.id == message_id) else {
            self.error = Some("The quoted message isn't loaded: scroll up to find it.".into());
            cx.notify();
            return;
        };
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
        let id = message_id.to_owned();
        self.flash = Some(id.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FLASH).await;
            let _ = this.update(cx, |this, cx| {
                if this.flash.as_ref() == Some(&id) {
                    this.flash = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_link(&mut self, url: String, label: String) {
        self.command(Command::Open { url: url.clone() });
        self.opening = Some((url, label));
        self.error = None;
    }

    /// The chat on screen while the window has focus: not while the new
    /// chat picker covers it.
    fn looking_at(&self) -> Option<&str> {
        if !self.active || !matches!(self.phase, Phase::Running) || self.new_chat.is_some() {
            return None;
        }
        self.open.as_ref().map(|o| o.id.as_str())
    }

    /// Mark the open chat read in Teams once you're looking at its newest
    /// messages, and close its desktop notification.
    fn mark_read_if_looking(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.looking_at().map(str::to_owned) else {
            return;
        };
        if self.notified.remove(&id)
            && let Some(notifier) = self.notifier.clone()
        {
            let chat_id = id.clone();
            self.runtime
                .spawn(async move { notifier.close(&chat_id).await });
        }
        let unread = self.chat(&id).is_some_and(|c| c.unread);
        let at_bottom = !self.scroller.read(cx).is_scrolled_up();
        let Some(open) = &mut self.open else { return };
        if unread
            && at_bottom
            && !open.mark_read_sent
            && !open.held_unread
            && !open.messages.is_empty()
        {
            open.mark_read_sent = true;
            if let Some(api) = &self.api {
                api.send(Command::MarkRead { chat_id: id });
            }
        }
    }

    /// "(3) comrade" while three chats have unread messages.
    fn window_title(&self) -> String {
        match self.chats.iter().filter(|c| c.unread).count() {
            0 => "comrade".to_owned(),
            n => format!("({n}) comrade"),
        }
    }
}

// ------------------------------------------- editing, mentions, pictures

impl Comrade {
    /// Keys taken before the box with the focus has them: the mention
    /// list's, ↑ in an empty compose box to edit your last message, and the
    /// new chat picker's. Whether this one was.
    fn intercept(&mut self, key: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if key.modifiers.modified() {
            return false;
        }
        if self.compose.focus_handle(cx).is_focused(window) {
            if let Some(list) = &mut self.mention_list {
                let count = list.people.len().max(1);
                match key.key.as_str() {
                    "up" => list.selected = (list.selected + count - 1) % count,
                    "down" => list.selected = (list.selected + 1) % count,
                    "enter" | "tab" => {
                        let ix = list.selected;
                        self.pick_mention(ix, window, cx);
                    }
                    "escape" => self.mention_list = None,
                    _ => return false,
                }
                cx.notify();
                return true;
            }
            return key.key == "up"
                && self.compose.read(cx).value().is_empty()
                && self.edit_last(window, cx);
        }
        let Some(picker) = &mut self.new_chat else {
            return false;
        };
        if !picker.query.focus_handle(cx).is_focused(window) {
            return false;
        }
        let count = picker.found.len();
        match key.key.as_str() {
            "up" if count > 0 => picker.selected = (picker.selected + count - 1) % count,
            "down" if count > 0 => picker.selected = (picker.selected + 1) % count,
            // Takes back the last person picked.
            "backspace"
                if picker.query.read(cx).value().is_empty() && !picker.picked.is_empty() =>
            {
                picker.picked.pop();
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// Escape closes the new chat picker, or stops an edit or a reply:
    /// whether it did.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.close_new_chat(cx) {
            self.focus_compose(window, cx);
            return true;
        }
        self.cancel_edit(window, cx) || self.cancel_reply(cx)
    }

    /// The compose box, if a chat is open; the window, if not.
    fn focus_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.is_some() {
            self.compose
                .update(cx, |compose, cx| compose.focus(window, cx));
        } else {
            window.focus(&self.focus, cx);
        }
    }

    /// Edit your newest message in the open chat that you can: whether
    /// there was one.
    fn edit_last(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.open else { return false };
        if self.editing.contains_key(&open.id) {
            return false;
        }
        let Some((item, draft)) = open
            .messages
            .iter()
            .rev()
            .find_map(|m| Some((m, m.edit.clone()?)))
        else {
            return false;
        };
        let preview = item.reply.as_ref().map(|q| q.preview.clone());
        self.start_edit(
            item.id.clone(),
            draft,
            preview.unwrap_or_default(),
            window,
            cx,
        );
        true
    }

    /// Edit one of your messages in the open chat: its text goes in the
    /// compose box, and what you were writing waits until you're done.
    fn start_edit(
        &mut self,
        message_id: String,
        draft: Arc<Draft>,
        preview: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = &self.open else { return };
        let chat_id = open.id.clone();
        self.cancel_edit(window, cx);
        let saved = self.compose.read(cx).value().to_string();
        let saved_mentions = self
            .picked
            .insert(chat_id.clone(), draft.mentions.clone())
            .unwrap_or_default();
        self.editing.insert(
            chat_id,
            Editing {
                message_id,
                preview,
                saved,
                saved_mentions,
            },
        );
        self.mention_list = None;
        self.set_compose(draft.text.clone(), window, cx);
        self.compose
            .update(cx, |compose, cx| compose.focus(window, cx));
        cx.notify();
    }

    /// Stop editing in the open chat, and put back what you were writing:
    /// whether you were editing.
    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.open else { return false };
        let Some(editing) = self.editing.remove(&open.id) else {
            return false;
        };
        self.picked.insert(open.id.clone(), editing.saved_mentions);
        self.mention_list = None;
        self.set_compose(editing.saved, window, cx);
        cx.notify();
        true
    }

    /// Delete one of your messages in the open chat, or bring it back.
    fn delete(
        &mut self,
        message_id: String,
        undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = &self.open else { return };
        let chat_id = open.id.clone();
        if !undo
            && self
                .editing
                .get(&chat_id)
                .is_some_and(|e| e.message_id == message_id)
        {
            self.cancel_edit(window, cx);
        }
        self.command(if undo {
            Command::Undelete {
                chat_id,
                message_id,
            }
        } else {
            Command::Delete {
                chat_id,
                message_id,
            }
        });
    }

    /// Show the members whose name you're typing after `@`, or stop.
    fn update_mention_list(&mut self, cx: &mut Context<Self>) {
        let compose = self.compose.read(cx);
        let (text, cursor) = (compose.value(), compose.cursor());
        let members = self.open.as_ref().map_or(&[][..], |o| o.members.as_slice());
        let list = mention_at(&text, cursor).and_then(|(at, typed)| {
            let people = mention_matches(members, typed);
            // Whoever was picked out stays so as you type on.
            let selected = self
                .mention_list
                .as_ref()
                .filter(|old| old.at == at)
                .and_then(|old| old.people.get(old.selected))
                .and_then(|was| people.iter().position(|p| p.user_id == was.user_id))
                .unwrap_or(0);
            (!people.is_empty()).then_some(MentionList {
                at,
                people,
                selected,
            })
        });
        if list.is_some() || self.mention_list.is_some() {
            self.mention_list = list;
            cx.notify();
        }
    }

    /// Write the `ix`th person in the mention list in place of the `@` and
    /// what you typed after it.
    fn pick_mention(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(list) = self.mention_list.take() else {
            return;
        };
        let (Some(person), Some(open)) = (list.people.get(ix), &self.open) else {
            return;
        };
        let compose = self.compose.read(cx);
        let cursor = compose.cursor();
        if mention_at(&compose.value(), cursor).map(|(at, _)| at) != Some(list.at) {
            return;
        }
        self.picked
            .entry(open.id.clone())
            .or_default()
            .push(person.clone());
        let text = mention_text(person);
        self.compose.update(cx, |compose, cx| {
            compose.set_selected_range(list.at..cursor, cx);
            compose.replace(text, window, cx);
            compose.focus(window, cx);
        });
        cx.notify();
    }

    /// Attach pictures to the next message in a chat, and say why any
    /// can't be.
    fn add_pictures(
        &mut self,
        chat_id: &str,
        found: Vec<Result<Attached, String>>,
        cx: &mut Context<Self>,
    ) {
        if found.is_empty() {
            return;
        }
        if self.editing.contains_key(chat_id) {
            self.error =
                Some("An edit can't add pictures; send them in a message of their own.".into());
            cx.notify();
            return;
        }
        let attached = self.attached.entry(chat_id.to_owned()).or_default();
        let mut errors = Vec::new();
        for picture in found {
            match picture {
                Ok(picture) => attached.push(picture),
                Err(why) => errors.push(why),
            }
        }
        self.error = (!errors.is_empty()).then(|| errors.join(" "));
        cx.notify();
    }

    /// Attach the pictures in these files, read off the UI thread.
    fn attach_files(
        &mut self,
        chat_id: String,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let read = cx.background_executor().spawn(async move {
            paths
                .iter()
                .map(|path| images::attach_file(path))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let found = read.await;
            let _ = this.update(cx, |this, cx| this.add_pictures(&chat_id, found, cx));
        })
        .detach();
    }

    /// Choose pictures to attach in the desktop's file picker.
    fn pick_pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let chat_id = open.id.clone();
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match chosen.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(format!("Couldn't open the file picker: {e}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.attach_files(chat_id, paths, window, cx)
            });
        })
        .detach();
    }

    /// Ctrl+V in the compose box: pictures are attached, text goes in as
    /// usual. Whether it was pictures.
    fn paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.open else { return false };
        let chat_id = open.id.clone();
        let mut pasted = Vec::new();
        let mut files = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    pasted.push(images::attach(image.bytes.clone(), "The pasted picture"))
                }
                ClipboardEntry::ExternalPaths(paths) => files.extend_from_slice(paths.paths()),
                ClipboardEntry::String(_) => {}
            }
        }
        if pasted.is_empty() && files.is_empty() {
            return false;
        }
        self.add_pictures(&chat_id, pasted, cx);
        if !files.is_empty() {
            self.attach_files(chat_id, files, window, cx);
        }
        true
    }

    fn remove_picture(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        if let Some(attached) = self.attached.get_mut(&open.id)
            && ix < attached.len()
        {
            forget(&attached.remove(ix), cx);
        }
        cx.notify();
    }
}

/// Let go of a picture's thumbnail, decoded by GPUI.
fn forget(picture: &Attached, cx: &mut App) {
    ImageSource::from(picture.thumbnail.clone()).remove_asset(cx);
}

// ---------------------------------------------------------------- new chat

impl Comrade {
    /// Pick people to start a chat with, in place of the open chat.
    fn open_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Running) {
            return;
        }
        if self.new_chat.is_none() {
            let query = cx
                .new(|cx| InputState::new(window, cx).placeholder("Type a name or email address"));
            let topic =
                cx.new(|cx| InputState::new(window, cx).placeholder("Group name (optional)"));
            let subscriptions = vec![
                cx.subscribe_in(&query, window, Self::on_people_query),
                cx.subscribe_in(&topic, window, |this, _, event, _, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.start_chat(cx);
                    }
                }),
            ];
            self.mention_list = None;
            self.new_chat = Some(NewChat {
                query,
                topic,
                searched: String::new(),
                found: Vec::new(),
                searching: false,
                error: None,
                picked: Vec::new(),
                selected: 0,
                starting: false,
                failed: None,
                _subscriptions: subscriptions,
            });
        }
        if let Some(picker) = &self.new_chat {
            picker.query.update(cx, |query, cx| query.focus(window, cx));
        }
        cx.notify();
    }

    /// Close the new chat picker: whether it was open.
    fn close_new_chat(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(picker) = self.new_chat.take() else {
            return false;
        };
        if !picker.searched.is_empty() {
            self.command(Command::FindPeople {
                query: String::new(),
            });
        }
        // The open chat is in sight again.
        self.mark_read_if_looking(cx);
        cx.notify();
        true
    }

    fn on_people_query(
        &mut self,
        query: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.new_chat else {
            return;
        };
        match event {
            // Search as you type.
            InputEvent::Change => {
                let text = query.read(cx).value().trim().to_owned();
                if text == picker.searched {
                    return;
                }
                picker.searched = text.clone();
                picker.found.clear();
                picker.selected = 0;
                picker.error = None;
                picker.searching = !text.is_empty();
                self.command(Command::FindPeople { query: text });
                cx.notify();
            }
            // Picks the one chosen; with nothing typed, starts the chat.
            InputEvent::PressEnter { .. } => {
                if picker.searched.is_empty() {
                    self.start_chat(cx);
                } else if let Some(person) = picker.found.get(picker.selected).cloned() {
                    self.add_person(person, window, cx);
                }
            }
            _ => {}
        }
    }

    fn add_person(&mut self, person: Person, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.new_chat else {
            return;
        };
        if !picker.picked.iter().any(|p| p.user_id == person.user_id) {
            picker.picked.push(person);
        }
        picker.failed = None;
        // The search is done with: clear it for the next person.
        picker.query.update(cx, |query, cx| {
            query.set_value("", window, cx);
            query.focus(window, cx);
        });
        let searched = !std::mem::take(&mut picker.searched).is_empty();
        picker.found.clear();
        picker.searching = false;
        picker.error = None;
        picker.selected = 0;
        if searched {
            self.command(Command::FindPeople {
                query: String::new(),
            });
        }
        cx.notify();
    }

    fn remove_person(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(picker) = &mut self.new_chat
            && ix < picker.picked.len()
        {
            picker.picked.remove(ix);
            cx.notify();
        }
    }

    /// Start a chat with the people picked; it opens once Teams has it.
    fn start_chat(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.new_chat else {
            return;
        };
        if picker.picked.is_empty() || picker.starting {
            return;
        }
        let topic = picker.topic.read(cx).value().trim().to_owned();
        let topic = (picker.picked.len() > 1 && !topic.is_empty()).then_some(topic);
        picker.starting = true;
        picker.failed = None;
        let people = picker.picked.clone();
        self.command(Command::StartChat { people, topic });
        cx.notify();
    }
}

// ------------------------------------------------- presence and signing in

impl Comrade {
    fn set_status(&mut self, status: Option<Status>) {
        self.command(Command::SetStatus(status));
    }

    fn sign_in_again(&mut self, cx: &mut Context<Self>) {
        self.sign_in = Some(SignInLine::Waiting);
        self.command(Command::SignIn);
        cx.notify();
    }
}

/// An element that opens a menu when clicked, as a button does.
#[derive(IntoElement)]
struct MenuTrigger {
    base: Stateful<Div>,
    open: bool,
}

impl MenuTrigger {
    fn new(base: Stateful<Div>) -> Self {
        Self { base, open: false }
    }
}

impl Selectable for MenuTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.open = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.open
    }
}

impl Styled for MenuTrigger {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for MenuTrigger {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl RenderOnce for MenuTrigger {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.base
            .when(self.open, |base| base.bg(color(colors::HOVER)))
    }
}

impl DropdownMenu for MenuTrigger {}

/// Of a batch of updates, every chat list but the last and every message
/// list but the last are already out of date.
fn latest(batch: Vec<Update>) -> impl Iterator<Item = Update> {
    let last_chats = batch.iter().rposition(|u| matches!(u, Update::Chats(_)));
    let last_messages = batch.iter().rposition(|u| matches!(u, Update::Messages(_)));
    batch
        .into_iter()
        .enumerate()
        .filter(move |(i, update)| match update {
            Update::Chats(_) => Some(*i) == last_chats,
            Update::Messages(_) => Some(*i) == last_messages,
            _ => true,
        })
        .map(|(_, update)| update)
}

/// Which rows changed from `old` to `new`: the range of old rows replaced,
/// and how many new rows replace them.
fn changed<T: PartialEq>(old: &[T], new: &[T]) -> (Range<usize>, usize) {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let room = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    (prefix..old.len() - suffix, new.len() - prefix - suffix)
}

// ---------------------------------------------------------------- drawing

impl Render for Comrade {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.window_title();
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let body = match &self.phase {
            Phase::Running => self.chat_view(window, cx).into_any_element(),
            Phase::Starting(text) => notice(text, None, None),
            Phase::SignIn { text, url } => notice(text, Some(url.clone()), None),
            Phase::Failed(text) => notice(
                text,
                None,
                Some(Box::new(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.start(window, cx)
                }))),
            ),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(color(colors::BACKGROUND))
            .text_color(color(colors::TEXT))
            .font_family(self.fonts.sans.clone())
            .text_size(px(14.0))
            .line_height(px(20.0))
            // After the compose box, which keeps the keys it uses.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                // Escape closes the new chat picker, or stops an edit or a
                // reply, wherever the focus is.
                let key = &event.keystroke;
                if key.key == "escape" && !key.modifiers.modified() && this.escape(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if let Some(action) = this.keys.action(&event.keystroke) {
                    cx.stop_propagation();
                    this.act(action, window, cx);
                }
            }))
            // What you select in the messages is there for a middle click
            // elsewhere, as Linux apps do; Ctrl+C copies it.
            .on_mouse_up(MouseButton::Left, |_, window, cx| {
                if !TextSelection::has_selection(window, cx) {
                    return;
                }
                // Read two frames on: the selection reaches the paragraphs
                // at the end of one, and they work out their selected text
                // as they're drawn in the next. Until then a paragraph newly
                // selected gives all of its text.
                window.refresh();
                window.on_next_frame(|window, _| {
                    window.refresh();
                    window.on_next_frame(|window, cx| {
                        let text = TextSelection::selected_text(window, cx);
                        if !text.trim().is_empty() {
                            cx.write_to_primary(ClipboardItem::new_string(text.trim().to_owned()));
                        }
                    });
                });
            })
            .track_focus(&self.focus)
            .child(div().flex_1().min_h_0().child(body))
    }
}

impl Comrade {
    fn chat_view(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = match &self.new_chat {
            Some(picker) => self.new_chat_pane(picker, cx),
            None => self.chat_pane(window, cx),
        };
        div().size_full().flex().child(self.sidebar(cx)).child(pane)
    }

    /// The chat list under its heading, and how things are going at its
    /// foot.
    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = match &self.sync {
            _ if !self.chats.is_empty() => None,
            Some(SyncStatus::Failed { .. }) => Some("No chats yet. Press Ctrl+R to try again."),
            _ => Some("Loading chats…"),
        };
        let list = div()
            .flex_1()
            .min_h_0()
            .when_some(empty, |list, text| {
                list.child(
                    div()
                        .px(px(20.0))
                        .whitespace_normal()
                        .text_color(color(colors::DIM))
                        .child(text),
                )
            })
            .when(empty.is_none(), |list| {
                list.child(
                    uniform_list(
                        "chats",
                        self.chats.len(),
                        cx.processor(|this, range: Range<usize>, _window, cx| {
                            range.map(|ix| this.chat_row(ix, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.chat_list)
                    .size_full(),
                )
            });
        div()
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .bg(color(colors::SIDEBAR))
            .child(
                div()
                    .flex_none()
                    .h(px(HEADER_HEIGHT))
                    .pl(px(20.0))
                    .pr(px(12.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(colors::DIM))
                            .child("Chats"),
                    )
                    .child(
                        small_button("new-chat", "New chat")
                            .when(self.new_chat.is_some(), |button| {
                                button
                                    .bg(color(colors::SELECTED))
                                    .text_color(color(colors::TEXT))
                            })
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_new_chat(window, cx)
                            })),
                    ),
            )
            .child(list)
            .child(
                div()
                    .flex_none()
                    // A faint edge, so a chat half scrolled away doesn't run
                    // into it.
                    .border_t_1()
                    .border_color(color(colors::HOVER))
                    .flex()
                    .flex_col()
                    .children(self.sign_in_line(cx))
                    .children(self.presence_row(cx))
                    .child(self.status(cx)),
            )
    }

    /// Signing in again: why you need to, where, or how it went.
    fn sign_in_line(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let line = self.sign_in.as_ref()?;
        let text = |text: String, rgb: Rgb| div().text_color(color(rgb)).child(text);
        let link = |id: &'static str, label: String| {
            div()
                .id(id)
                .self_start()
                .max_w_full()
                .truncate()
                .cursor_pointer()
                .text_color(color(colors::ACCENT))
                .hover(|style| style.underline())
                .child(label)
        };
        let again = |label: &'static str| {
            link("sign-in-again", label.into())
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sign_in_again(cx)))
        };
        let dismiss = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.sign_in = None;
            cx.notify();
        });
        let body = div()
            .id("sign-in")
            .px(px(20.0))
            .pt(px(10.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .text_size(px(12.0))
            .line_height(px(18.0))
            .whitespace_normal();
        Some(match line {
            SignInLine::Needed(why) => body
                .child(text(format!("Signed out: {why}"), colors::BAD))
                .child(again("Sign in again")),
            SignInLine::Waiting => {
                body.child(text("Opening the sign-in page…".into(), colors::DIM))
            }
            SignInLine::Prompt { text: words, url } => {
                let open = url.clone();
                body.child(text(words.clone(), colors::DIM)).child(
                    link("sign-in-url", url.clone()).on_click(move |_, _, cx| cx.open_url(&open)),
                )
            }
            SignInLine::Done(Ok(())) => body
                .cursor_pointer()
                .child(text("Signed in.".into(), colors::DIM))
                .on_click(dismiss),
            SignInLine::Done(Err(why)) => body
                .child(text(format!("Couldn't sign in: {why}"), colors::BAD))
                .child(again("Try again")),
        })
    }

    /// Your presence in Teams: a dot and a word, and a menu to choose it.
    fn presence_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let status = self.presence.as_ref()?;
        let (dot, text, rgb) = presence_line(status);
        let chosen = match status {
            PresenceStatus::Set { chosen, .. } => Some(*chosen),
            _ => None,
        };
        let sign_in_first = matches!(status, PresenceStatus::NeedsSignIn);
        let view = cx.weak_entity();
        let row = div()
            .id("presence")
            .px(px(12.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .text_size(px(13.0))
            .hover(|style| style.bg(color(colors::HOVER)))
            .child(
                div()
                    .flex_none()
                    .size(px(8.0))
                    .rounded_full()
                    .bg(color(dot)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color(rgb))
                    .child(text),
            );
        let menu = MenuTrigger::new(row).dropdown_menu_with_anchor(
            Anchor::BottomLeft,
            move |menu, _, _| {
                let sign_in = || {
                    let view = view.clone();
                    PopupMenuItem::new("Sign in again…").on_click(move |_, _, cx| {
                        let _ = view.update(cx, |view, cx| view.sign_in_again(cx));
                    })
                };
                let choose = |label: &'static str, status: Option<Status>| {
                    let view = view.clone();
                    PopupMenuItem::new(label)
                        .checked(chosen == Some(status))
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |view, _| view.set_status(status));
                        })
                };
                let mut menu = menu;
                if sign_in_first {
                    menu = menu.item(sign_in()).separator();
                }
                menu = menu.item(choose("Automatic", None));
                for status in Status::ALL {
                    menu = menu.item(choose(status.label(), Some(status)));
                }
                if !sign_in_first {
                    menu = menu.separator().item(sign_in());
                }
                menu
            },
        );
        Some(div().px(px(8.0)).pt(px(8.0)).child(menu))
    }

    fn chat_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let chat = &self.chats[ix];
        let selected = self.open.as_ref().is_some_and(|o| o.id == chat.id);
        let small = |text: &str, rgb: Rgb| {
            div()
                .flex_none()
                .text_size(px(12.0))
                .text_color(color(rgb))
                .child(SharedString::from(text.to_owned()))
        };
        let title = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(chat.unread, |title| title.font_weight(FontWeight::SEMIBOLD))
                    .child(chat.title.clone()),
            )
            .child(small(&chat.time, colors::DIM));
        let preview = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .text_color(color(colors::DIM))
                    .child(chat.preview.clone()),
            )
            .when(!chat.badge.is_empty(), |line| {
                line.child(small(&chat.badge, colors::ACCENT).font_weight(FontWeight::SEMIBOLD))
            });
        let id = chat.id.clone();
        div()
            .id(ix)
            .w_full()
            .px(px(8.0))
            .py(px(1.0))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.open_chat(id.clone(), window, cx);
            }))
            .child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(color(colors::SELECTED)))
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(color(colors::HOVER)))
                    })
                    .child(title)
                    .child(preview),
            )
            .context_menu({
                let view = cx.weak_entity();
                let id = chat.id.clone();
                move |menu, _, cx| {
                    let unread = view
                        .upgrade()
                        .is_some_and(|view| view.read(cx).chat(&id).is_some_and(|c| c.unread));
                    let (view, id) = (view.clone(), id.clone());
                    menu.item(
                        PopupMenuItem::new(if unread {
                            "Mark as read"
                        } else {
                            "Mark as unread"
                        })
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |view, cx| view.toggle_read(id.clone(), cx));
                        }),
                    )
                }
            })
            .into_any_element()
    }

    fn chat_pane(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let _ = window;
        let pane = div()
            .id("chat")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col();
        let Some(open) = &self.open else {
            return pane
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(color(colors::DIM))
                        .child("Pick a chat on the left."),
                )
                .children(self.error_line(cx).map(|line| line.pb(px(12.0))))
                .into_any_element();
        };
        let title = self
            .chat(&open.id)
            .map_or(SharedString::default(), |c| c.title.clone().into());
        let header = column()
            .flex_none()
            .h(px(HEADER_HEIGHT))
            .flex()
            .items_center()
            .text_size(px(15.0))
            .font_weight(FontWeight::SEMIBOLD)
            .child(div().min_w_0().truncate().child(title));

        let messages = {
            let items = open.messages.clone();
            let fonts = self.fonts.clone();
            let view = cx.weak_entity();
            let images = self.images.clone();
            let flash = self.flash.clone();
            MessageScroller::new("messages", self.scroller.clone(), move |ix, window, cx| {
                match items.get(ix) {
                    Some(item) => {
                        let row = Row {
                            ix,
                            id: &item.id,
                            fonts: &fonts,
                            view: &view,
                            images: &images,
                            flash: flash.as_deref() == Some(item.id.as_str()),
                        };
                        message(item, &row, window, cx)
                    }
                    None => div().into_any_element(),
                }
            })
            .with_jump_button_label("Newest messages")
            .with_row_style(rows_unpadded())
            .size_full()
        };
        let loading = open.loading_older.then(|| {
            div()
                .absolute()
                .top(px(8.0))
                .w_full()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(12.0))
                        .rounded_full()
                        .bg(color(colors::SURFACE))
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child("Loading older messages…"),
                )
        });

        let sending: Vec<AnyElement> = self
            .pending
            .iter()
            .filter(|p| p.chat_id == open.id)
            .map(|p| {
                let first = p.text.lines().next().unwrap_or("");
                let pictures = match p.pictures.len() {
                    0 => String::new(),
                    1 => "a picture".into(),
                    n => format!("{n} pictures"),
                };
                let line = match (&p.edit, first.is_empty(), pictures.is_empty()) {
                    (Some(_), ..) => format!("Saving your edit: {first}"),
                    (None, _, true) => format!("Sending: {first}"),
                    (None, true, false) => format!("Sending {pictures}"),
                    (None, false, false) => format!("Sending: {first} (and {pictures})"),
                };
                column()
                    .truncate()
                    .text_size(px(12.0))
                    .text_color(color(colors::DIM))
                    .child(line)
                    .into_any_element()
            })
            .collect();
        let editing = self.editing.get(&open.id);
        // Editing, or replying: what the box is for, over it.
        let bar = match (editing, self.replies.get(&open.id)) {
            (Some(editing), _) => Some(compose_bar(
                "cancel-edit",
                "Editing your message".into(),
                editing.preview.clone(),
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.cancel_edit(window, cx);
                    this.focus_compose(window, cx);
                }),
            )),
            (None, Some(quote)) => Some(compose_bar(
                "cancel-reply",
                if quote.sender == "You" {
                    "Replying to yourself".to_owned()
                } else {
                    format!("Replying to {}", quote.sender)
                },
                quote.preview.clone(),
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.cancel_reply(cx);
                    this.focus_compose(window, cx);
                }),
            )),
            (None, None) => None,
        };
        let attached = self
            .attached
            .get(&open.id)
            .filter(|a| editing.is_none() && !a.is_empty())
            .map(|attached| thumbnails(attached, cx));
        let mentions = self
            .mention_list
            .as_ref()
            .map(|list| mention_list(list, cx));
        let paste = {
            let view = cx.weak_entity();
            move |item: &ClipboardItem, window: &mut Window, cx: &mut App| {
                view.update(cx, |view, cx| view.paste(item, window, cx))
                    .unwrap_or(false)
            }
        };
        let attach = div()
            .id("attach")
            .flex_none()
            .mr(px(8.0))
            .mb(px(7.0))
            .size(px(28.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(18.0))
            .text_color(color(colors::DIM))
            .hover(|style| {
                style
                    .bg(color(colors::SELECTED))
                    .text_color(color(colors::TEXT))
            })
            .child("+")
            .tooltip(|window, cx| {
                Tooltip::new("Attach pictures (or paste or drop them)").build(window, cx)
            })
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.pick_pictures(window, cx)),
            );
        let compose = column().flex_none().pt(px(8.0)).pb(px(20.0)).child(
            div()
                .relative()
                .flex()
                .flex_col()
                .bg(color(colors::SURFACE))
                .rounded(px(10.0))
                .children(bar)
                .children(attached)
                .child(
                    div()
                        .flex()
                        .items_end()
                        .child(
                            div().flex_1().min_w_0().child(
                                Textarea::new(&self.compose)
                                    .bordered(false)
                                    .bg(color(colors::SURFACE))
                                    .rounded(px(10.0))
                                    .px(px(14.0))
                                    .py(px(10.0))
                                    .text_size(px(14.0))
                                    .on_paste(paste),
                            ),
                        )
                        .when(editing.is_none(), |row| row.child(attach)),
                )
                .children(mentions),
        );

        pane.child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(messages)
                    .children(loading),
            )
            .children(sending)
            .children(self.error_line(cx))
            .child(compose)
            // Pictures dropped on the chat go with the next message.
            .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(color(colors::HOVER)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(open) = &this.open {
                    let chat_id = open.id.clone();
                    this.attach_files(chat_id, paths.paths().to_vec(), window, cx);
                }
            }))
            .into_any_element()
    }

    /// Picking people for a new chat: who's picked, a search for more, and
    /// a group name once there are two.
    fn new_chat_pane(&self, picker: &NewChat, cx: &mut Context<Self>) -> AnyElement {
        let header = column()
            .flex_none()
            .h(px(HEADER_HEIGHT))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("New chat"),
            )
            .child(
                small_button("cancel-new-chat", "Cancel").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.close_new_chat(cx);
                        this.focus_compose(window, cx);
                    },
                )),
            );
        let chips = picker.picked.iter().enumerate().map(|(ix, person)| {
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .pl(px(10.0))
                .pr(px(4.0))
                .rounded_full()
                .bg(color(colors::SELECTED))
                .text_size(px(13.0))
                .child(person.name.clone())
                .child(
                    div()
                        .id(ElementId::NamedInteger("unpick".into(), ix as u64))
                        .px(px(5.0))
                        .rounded_full()
                        .cursor_pointer()
                        .text_color(color(colors::DIM))
                        .hover(|style| style.text_color(color(colors::TEXT)))
                        .child("×")
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.remove_person(ix, cx)
                        })),
                )
        });
        let to = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .px(px(14.0))
            .py(px(6.0))
            .rounded(px(10.0))
            .bg(color(colors::SURFACE))
            .child(div().text_color(color(colors::DIM)).child("To:"))
            .children(chips)
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .child(Input::new(&picker.query).appearance(false)),
            );
        let group = (picker.picked.len() > 1).then(|| {
            div()
                // The input pads itself: its words line up with "To:".
                .px(px(4.0))
                .py(px(6.0))
                .rounded(px(10.0))
                .bg(color(colors::SURFACE))
                .child(Input::new(&picker.topic).appearance(false))
        });
        let results = picker.found.iter().enumerate().map(|(ix, person)| {
            let pick = person.clone();
            div()
                .id(ElementId::NamedInteger("person".into(), ix as u64))
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .flex()
                .items_baseline()
                .gap(px(10.0))
                .cursor_pointer()
                .when(ix == picker.selected, |row| row.bg(color(colors::SELECTED)))
                .when(ix != picker.selected, |row| {
                    row.hover(|style| style.bg(color(colors::HOVER)))
                })
                .child(div().flex_none().child(person.name.clone()))
                .children(person.email.clone().map(|email| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child(email)
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.add_person(pick.clone(), window, cx)
                }))
        });
        let note = if let Some(failed) = &picker.failed {
            Some((format!("Couldn't start the chat: {failed}"), colors::BAD))
        } else if picker.starting {
            Some(("Starting the chat…".to_owned(), colors::DIM))
        } else if picker.searched.is_empty() {
            None
        } else if picker.searching {
            Some(("Searching…".to_owned(), colors::DIM))
        } else if let Some(error) = &picker.error {
            Some((
                format!("Couldn't search your organization: {error}"),
                colors::WARN,
            ))
        } else if picker.found.is_empty() {
            Some(("No one found.".to_owned(), colors::DIM))
        } else {
            None
        };
        let hint = match picker.picked.len() {
            0 => "Pick the people to chat with.",
            1 => "Press Enter with nothing typed, or Start, to chat with them.",
            _ => "Press Enter with nothing typed, or Start, to start the group chat.",
        };
        let ready = !picker.picked.is_empty() && !picker.starting;
        let start = div()
            .id("start-chat")
            .flex_none()
            .px(px(14.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(color(colors::SURFACE))
            .text_color(color(if ready { colors::TEXT } else { colors::DIM }))
            .child("Start")
            .when(ready, |button| {
                button
                    .cursor_pointer()
                    .hover(|style| style.bg(color(colors::SELECTED)))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_chat(cx)))
            });
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                column()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(to)
                    .children(group)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .px(px(2.0))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(12.0))
                                    .text_color(color(colors::DIM))
                                    .child(hint),
                            )
                            .child(start),
                    )
                    .children(note.map(|(text, rgb)| {
                        div()
                            .px(px(12.0))
                            .whitespace_normal()
                            .text_size(px(12.0))
                            .text_color(color(rgb))
                            .child(text)
                    }))
                    .child(
                        div()
                            .id("people")
                            .flex_1()
                            .min_h_0()
                            .pb(px(20.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .children(results),
                    ),
            )
            .into_any_element()
    }

    /// The last thing that went wrong; clicking it dismisses it.
    fn error_line(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let error = self.error.clone()?;
        Some(
            column().child(
                div()
                    .id("error")
                    .pt(px(8.0))
                    .whitespace_normal()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(color(colors::BAD))
                    .child(error)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.error = None;
                        cx.notify();
                    })),
            ),
        )
    }

    /// Live updates, syncing and a link being opened, in a line or two at
    /// the foot of the chat list: a dot for live updates, and colour only
    /// for what needs you.
    fn status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut dot = None;
        let mut parts: Vec<(String, Rgb)> = Vec::new();
        if let Some(push) = &self.push {
            let (rgb, part) = match push {
                PushStatus::Connecting => (colors::WARN, ("Connecting".into(), colors::DIM)),
                PushStatus::ApproveFunnel { .. } => (
                    colors::WARN,
                    ("Click to approve Funnel".into(), colors::WARN),
                ),
                PushStatus::Live { .. } => (colors::GOOD, ("Live".into(), colors::DIM)),
                PushStatus::Down { reason } => (
                    colors::BAD,
                    (format!("No live updates: {reason}"), colors::BAD),
                ),
                PushStatus::Sleeping => (colors::DIM, ("Sleeping".into(), colors::DIM)),
            };
            dot = Some(rgb);
            parts.push(part);
        }
        match &self.sync {
            Some(SyncStatus::Running { total: 0, .. }) => {
                parts.push(("Syncing…".into(), colors::DIM))
            }
            Some(SyncStatus::Running { done, total }) => {
                parts.push((format!("Syncing {done}/{total}"), colors::DIM))
            }
            Some(SyncStatus::Done { at, failed: 0 }) => {
                parts.push((format!("Synced {}", clock(*at)), colors::DIM))
            }
            Some(SyncStatus::Done { at, failed }) => parts.push((
                format!(
                    "Synced {}, {failed} chat{} failed",
                    clock(*at),
                    if *failed == 1 { "" } else { "s" }
                ),
                colors::WARN,
            )),
            Some(SyncStatus::Failed { reason }) => {
                parts.push((format!("Sync failed: {reason}"), colors::BAD))
            }
            None => {}
        }
        if let Some((_, what)) = &self.opening {
            parts.push((format!("Opening {what}…"), colors::DIM));
        }
        // One text, so a long reason wraps.
        let separator = " · ";
        let mut text = String::new();
        let mut runs = Vec::with_capacity(parts.len() * 2);
        for (i, (part, rgb)) in parts.iter().enumerate() {
            if i > 0 {
                text.push_str(separator);
                runs.push(plain_run(separator.len(), &self.fonts, colors::DIM));
            }
            text.push_str(part);
            runs.push(plain_run(part.len(), &self.fonts, *rgb));
        }
        let approve = match &self.push {
            Some(PushStatus::ApproveFunnel { url }) => Some(url.clone()),
            _ => None,
        };
        let _ = cx;
        div()
            .id("status")
            .flex_none()
            .min_h(px(40.0))
            .px(px(20.0))
            .py(px(11.0))
            .flex()
            .gap(px(8.0))
            .text_size(px(12.0))
            .line_height(px(18.0))
            .when_some(dot, |status, rgb| {
                status.child(
                    div()
                        .flex_none()
                        .mt(px(6.0))
                        .size(px(6.0))
                        .rounded_full()
                        .bg(color(rgb)),
                )
            })
            .when(!text.is_empty(), |status| {
                status.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(StyledText::new(text).with_runs(runs)),
                )
            })
            .when_some(approve, |status, url| {
                status
                    .cursor_pointer()
                    .on_click(move |_, _, cx| cx.open_url(&url))
            })
    }
}

/// The open chat's column: centred, at most [`COLUMN_WIDTH`] wide.
fn column() -> gpui::Div {
    div()
        .w_full()
        .max_w(px(COLUMN_WIDTH))
        .mx_auto()
        .px(px(COLUMN_PADDING))
}

/// Text in the window's font and `rgb`, unstyled.
fn plain_run(len: usize, fonts: &Fonts, rgb: Rgb) -> TextRun {
    TextRun {
        len,
        font: font(fonts.sans.clone()),
        color: color(rgb),
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The whole window while the core isn't running: what's happening, the
/// sign-in address to open, or a way to try again.
fn notice(text: &str, url: Option<String>, retry: Option<ClickHandler>) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(14.0))
        .p(px(40.0))
        .child(
            div()
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child("comrade"),
        )
        .child(
            div()
                .max_w(px(640.0))
                .text_center()
                .whitespace_normal()
                .child(text.to_owned()),
        )
        .when_some(url, |notice, url| {
            let (open, copy) = (url.clone(), url.clone());
            notice
                .child(
                    div()
                        .max_w(px(640.0))
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child(url),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.0))
                        .child(button("open-url", "Open in browser", move |_, _, cx| {
                            cx.open_url(&open)
                        }))
                        .child(button("copy-url", "Copy address", move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        })),
                )
        })
        .when_some(retry, |notice, retry| {
            notice.child(button("retry", "Try again", retry))
        })
        .into_any_element()
}

/// A quiet button in a header: dim words that light up under the pointer.
fn small_button(id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(px(12.0))
        .text_color(color(colors::DIM))
        .hover(|style| {
            style
                .bg(color(colors::SELECTED))
                .text_color(color(colors::TEXT))
        })
        .child(label)
}

fn button(
    id: &'static str,
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px(px(14.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(color(colors::SURFACE))
        .cursor_pointer()
        .hover(|style| style.bg(color(colors::SELECTED)))
        .child(label)
        .on_click(on_click)
}

/// What the compose box is for, over it: replying to or editing a message,
/// with its start; × stops.
fn compose_bar(
    id: &'static str,
    heading: String,
    preview: String,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.0))
        // In line with the text in the box.
        .pl(px(24.0))
        .pr(px(14.0))
        .pt(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child(heading),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.0))
                        .text_color(color(colors::DIM))
                        .child(preview),
                ),
        )
        .child(
            div()
                .id(id)
                .flex_none()
                .px(px(6.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .text_size(px(16.0))
                .text_color(color(colors::DIM))
                .hover(|style| style.text_color(color(colors::TEXT)))
                .child("×")
                .on_click(on_cancel),
        )
}

/// The pictures to go with the next message, small, each with × to take
/// it away.
fn thumbnails(attached: &[Attached], cx: &mut Context<Comrade>) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.0))
        .px(px(14.0))
        .pt(px(12.0))
        .children(attached.iter().enumerate().map(|(ix, picture)| {
            let about = match picture.picture.size {
                Some((width, height)) => format!(
                    "{width} × {height}, {} kB",
                    picture.picture.bytes.len().div_ceil(1024)
                ),
                None => format!("{} kB", picture.picture.bytes.len().div_ceil(1024)),
            };
            div()
                .id(ElementId::NamedInteger("attached".into(), ix as u64))
                .relative()
                .size(px(THUMBNAIL))
                .rounded(px(8.0))
                .overflow_hidden()
                .bg(color(colors::BACKGROUND))
                .tooltip(move |window, cx| Tooltip::new(about.clone()).build(window, cx))
                .child(
                    img(picture.thumbnail.clone())
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    div()
                        .id(ElementId::NamedInteger("unattach".into(), ix as u64))
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .size(px(20.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .bg(color(colors::SIDEBAR).opacity(0.85))
                        .text_size(px(14.0))
                        .text_color(color(colors::DIM))
                        .hover(|style| style.text_color(color(colors::TEXT)))
                        .child("×")
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.remove_picture(ix, cx);
                            this.focus_compose(window, cx);
                        })),
                )
        }))
}

/// The members you may be naming, over the compose box. A click picks one
/// as it's pressed, before the box would lose the focus.
fn mention_list(list: &MentionList, cx: &mut Context<Comrade>) -> Div {
    div()
        .absolute()
        .bottom(relative(1.0))
        .left(px(0.0))
        .mb(px(6.0))
        .w(px(340.0))
        .p(px(4.0))
        .rounded(px(8.0))
        .bg(color(colors::SURFACE))
        .border_1()
        .border_color(color(colors::BORDER))
        .flex()
        .flex_col()
        .children(list.people.iter().enumerate().map(|(ix, person)| {
            div()
                .id(ElementId::NamedInteger("mention".into(), ix as u64))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .flex()
                .items_baseline()
                .gap(px(8.0))
                .cursor_pointer()
                // On the box's own colour, as your reactions are.
                .when(ix == list.selected, |row| {
                    row.bg(color(colors::ACCENT).opacity(0.16))
                })
                .when(ix != list.selected, |row| {
                    row.hover(|style| style.bg(color(colors::SELECTED)))
                })
                .child(div().flex_none().child(person.name.clone()))
                .children(person.email.clone().map(|email| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child(email)
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.pick_mention(ix, window, cx);
                    }),
                )
        }))
}

/// The scroller pads its rows apart and from the sides; the messages space
/// themselves.
fn rows_unpadded() -> StyleRefinement {
    let mut style = StyleRefinement::default();
    style.padding.left = Some(px(0.0).into());
    style.padding.right = Some(px(0.0).into());
    style.padding.bottom = Some(px(0.0).into());
    style
}

/// What drawing a message row needs.
struct Row<'a> {
    ix: usize,
    /// The message's.
    id: &'a str,
    fonts: &'a Fonts,
    view: &'a gpui::WeakEntity<Comrade>,
    images: &'a Entity<Images>,
    /// Lit up: a quote led here.
    flash: bool,
}

/// One message: a day separator, the header line, then its paragraphs.
fn message(item: &MessageItem, row: &Row, window: &mut Window, cx: &mut App) -> AnyElement {
    let small = |text: &str| {
        div()
            .flex_none()
            .text_size(px(12.0))
            .text_color(color(colors::DIM))
            .child(SharedString::from(text.to_owned()))
    };
    let mut element = column().flex().flex_col();
    if let Some(day) = &item.day {
        element = element.child(
            div()
                .w_full()
                .pt(px(24.0))
                .pb(px(4.0))
                .flex()
                .justify_center()
                .child(small(day).font_weight(FontWeight::MEDIUM)),
        );
    }
    let body = div()
        .w_full()
        // A gap above each sender's run of messages.
        .pt(px(if item.header.is_some() {
            16.0
        } else if item.event.is_some() {
            10.0
        } else {
            2.0
        }))
        .flex()
        .flex_col();
    if let Some(event) = &item.event {
        let line = div()
            .flex()
            .items_baseline()
            .gap(px(8.0))
            .text_size(px(13.0))
            .text_color(color(colors::DIM))
            .child(small(&event.time))
            .child(div().child(event.text.clone()));
        return element.child(body.child(line)).into_any_element();
    }
    // Reaching a little into the column's padding, for the light behind
    // it when a quote leads here.
    let mut content = div()
        .relative()
        .group(MESSAGE_GROUP)
        .mx(px(-8.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .flex()
        .flex_col()
        .when(row.flash, |content| content.bg(color(colors::SELECTED)));
    let label = match item.importance {
        Importance::Normal => None,
        Importance::High => Some("IMPORTANT!"),
        Importance::Urgent => Some("URGENT!"),
    }
    .map(|label| {
        div()
            .text_size(px(11.0))
            .font_weight(FontWeight::BOLD)
            .text_color(color(colors::BAD))
            .child(label)
    });
    if let Some(header) = &item.header {
        content = content.child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.0))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(header.name.clone()),
                )
                .when(header.app, |line| line.child(small("app")))
                .child(small(&header.time))
                .children(label),
        );
    } else if let Some(label) = label {
        content = content.child(label);
    }
    if let Some(quote) = &item.quote {
        content = content.child(quote_block(quote, row));
    }
    if item.undelete {
        // "You deleted this message", and a way back.
        let (view, id) = (row.view.clone(), item.id.clone());
        content = content.child(
            div()
                .flex()
                .items_baseline()
                .gap(px(10.0))
                .child(
                    div()
                        .italic()
                        .text_color(color(colors::DIM))
                        .child("You deleted this message"),
                )
                .child(
                    div()
                        .id(ElementId::NamedInteger("undelete".into(), row.ix as u64))
                        .text_size(px(13.0))
                        .cursor_pointer()
                        .text_color(color(colors::ACCENT))
                        .hover(|style| style.underline())
                        .child("Undo")
                        .on_click(move |_, window, cx| {
                            let _ = view
                                .update(cx, |view, cx| view.delete(id.clone(), true, window, cx));
                        }),
                ),
        );
        return element.child(body.child(content)).into_any_element();
    }
    for (b, block) in item.blocks.iter().enumerate() {
        content = content.child(match block {
            Block::Text(pieces) => paragraph(row, b, pieces),
            Block::Image(image) => picture(row, b, image, window, cx),
        });
    }
    // Messages you can reply to you can react to.
    let react = item.reply.as_ref().map(|_| {
        let (view, id) = (row.view.clone(), row.id.to_owned());
        move |emoji: &str, on: bool, cx: &mut App| {
            let _ = view.update(cx, |view, _| view.react(&id, emoji, on));
        }
    });
    if !item.reactions.is_empty() {
        content = content.child(reactions(&item.reactions, row, react.clone()));
    }
    let (Some(reply), Some(react)) = (&item.reply, react) else {
        return element.child(body.child(content)).into_any_element();
    };
    let mine = |emoji: &str| item.reactions.iter().any(|r| r.mine && r.emoji == emoji);
    // Reply and the quick reactions: buttons that show while the pointer
    // is over the message, and in its right-click menu.
    let start_reply = {
        let (view, reply) = (row.view.clone(), reply.clone());
        move |window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |view, cx| view.start_reply(reply.clone(), window, cx));
        }
    };
    // And Edit and Delete, on yours.
    let start_edit = item.edit.clone().map(|draft| {
        let (view, id, preview) = (row.view.clone(), item.id.clone(), reply.preview.clone());
        move |window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |view, cx| {
                view.start_edit(id.clone(), draft.clone(), preview.clone(), window, cx)
            });
        }
    });
    let delete = item.can_delete.then(|| {
        let (view, id) = (row.view.clone(), item.id.clone());
        move |window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |view, cx| view.delete(id.clone(), false, window, cx));
        }
    });
    let quick: Vec<(&'static str, &'static str, bool)> = QUICK_REACTIONS
        .iter()
        .map(|&(emoji, name)| (emoji, name, mine(emoji)))
        .collect();
    let bar_button = |name: &'static str, label: &'static str| {
        div()
            .id(ElementId::NamedInteger(name.into(), row.ix as u64))
            .px(px(6.0))
            .cursor_pointer()
            .hover(|style| style.text_color(color(colors::TEXT)))
            .child(label)
    };
    let bar = div()
        .absolute()
        .top(px(-2.0))
        .right(px(6.0))
        .invisible()
        .group_hover(MESSAGE_GROUP, |style| style.visible())
        .flex()
        .items_center()
        .gap(px(2.0))
        .px(px(3.0))
        .py(px(1.0))
        .rounded(px(6.0))
        .bg(color(colors::SURFACE))
        .border_1()
        .border_color(color(colors::BORDER))
        .text_size(px(12.0))
        .text_color(color(colors::DIM))
        .children(quick.iter().enumerate().map(|(k, &(emoji, name, on))| {
            let react = react.clone();
            div()
                .id(ElementId::NamedInteger(
                    "react".into(),
                    ((row.ix as u64) << 8) | k as u64,
                ))
                .px(px(4.0))
                .rounded(px(4.0))
                .text_size(px(14.0))
                .font(row.fonts.emoji.clone())
                .cursor_pointer()
                .when(on, |button| button.bg(color(colors::ACCENT).opacity(0.16)))
                .hover(|style| style.bg(color(colors::SELECTED)))
                .child(emoji)
                .tooltip(move |window, cx| Tooltip::new(name).build(window, cx))
                .on_click(move |_, _, cx| react(emoji, !on, cx))
        }))
        .child(bar_button("reply", "Reply").ml(px(2.0)).on_click({
            let start_reply = start_reply.clone();
            move |_, window, cx| start_reply(window, cx)
        }))
        .when_some(start_edit.clone(), |bar, start_edit| {
            bar.child(
                bar_button("edit", "Edit").on_click(move |_, window, cx| start_edit(window, cx)),
            )
        })
        .when_some(delete.clone(), |bar, delete| {
            bar.child(
                bar_button("delete", "Delete").on_click(move |_, window, cx| delete(window, cx)),
            )
        });
    let emoji_font = row.fonts.emoji.clone();
    let content = content.child(bar).context_menu(move |menu, _, _| {
        let start_reply = start_reply.clone();
        let mut menu = menu.item(
            PopupMenuItem::new("Reply").on_click(move |_, window, cx| start_reply(window, cx)),
        );
        if let Some(start_edit) = start_edit.clone() {
            menu = menu.item(
                PopupMenuItem::new("Edit").on_click(move |_, window, cx| start_edit(window, cx)),
            );
        }
        if let Some(delete) = delete.clone() {
            menu = menu.item(
                PopupMenuItem::new("Delete").on_click(move |_, window, cx| delete(window, cx)),
            );
        }
        let mut menu = menu.separator();
        for &(emoji, name, on) in &quick {
            let (react, font) = (react.clone(), emoji_font.clone());
            menu = menu.item(
                PopupMenuItem::element(move |_, _| {
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(div().font(font.clone()).child(emoji))
                        .child(name)
                })
                .accessibility_label(name)
                .checked(on)
                .on_click(move |_, _, cx| react(emoji, !on, cx)),
            );
        }
        menu
    });
    element.child(body.child(content)).into_any_element()
}

/// A message's reactions, under it: each emoji with how many used it, and
/// who on hover; yours on a wash of the accent. With `react`, clicking one
/// adds yours, or takes it away.
fn reactions(
    reactions: &[Reactions],
    row: &Row,
    react: Option<impl Fn(&str, bool, &mut App) + Clone + 'static>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_wrap()
        .gap(px(6.0))
        .pt(px(4.0))
        .pb(px(2.0))
        .children(reactions.iter().enumerate().map(|(k, r)| {
            let names = SharedString::from(r.names.join(", "));
            div()
                .id(ElementId::NamedInteger(
                    "reaction".into(),
                    ((row.ix as u64) << 8) | k as u64,
                ))
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(8.0))
                .rounded_full()
                .text_size(px(12.0))
                .map(|pill| {
                    if r.mine {
                        pill.bg(color(colors::ACCENT).opacity(0.16))
                            .text_color(color(colors::TEXT))
                    } else {
                        pill.bg(color(colors::SURFACE))
                            .text_color(color(colors::DIM))
                    }
                })
                .child(div().font(row.fonts.emoji.clone()).child(r.emoji.clone()))
                .child(r.names.len().to_string())
                .tooltip(move |window, cx| Tooltip::new(names.clone()).build(window, cx))
                .when_some(
                    react.clone().filter(|_| can_react_with(&r.emoji)),
                    |pill, react| {
                        let (emoji, on) = (r.emoji.clone(), !r.mine);
                        pill.cursor_pointer()
                            .hover(|style| style.text_color(color(colors::TEXT)))
                            .on_click(move |_, _, cx| react(&emoji, on, cx))
                    },
                )
        }))
}

/// What a reply quotes, above its text: who and the start of what they
/// wrote. Clicking it goes to that message.
fn quote_block(quote: &Quote, row: &Row) -> AnyElement {
    let block = div()
        .id(ElementId::NamedInteger("quote".into(), row.ix as u64))
        .mt(px(4.0))
        .mb(px(4.0))
        // As wide as it needs, up to the column.
        .self_start()
        .max_w_full()
        .px(px(12.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .bg(color(colors::SURFACE))
        .flex()
        .flex_col()
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color(colors::DIM))
                .child(quote.sender.clone()),
        )
        .child(
            div()
                .truncate()
                .text_size(px(13.0))
                .text_color(color(colors::DIM))
                .child(quote.preview.clone()),
        );
    match quote.message_id.clone() {
        Some(id) => {
            let view = row.view.clone();
            block
                .cursor_pointer()
                .hover(|style| style.bg(color(colors::SELECTED)))
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |view, cx| view.show_quoted(&id, cx));
                })
                .into_any_element()
        }
        None => block.into_any_element(),
    }
}

/// An image in a message, at the size Teams showed it (or its own, scaled
/// down to fit); a box that size until it's here. Clicking opens it in the
/// image viewer.
fn picture(
    row: &Row,
    b: usize,
    image: &comrade_core::html::InlineImage,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let scale = window.scale_factor();
    let given = image.size.map(images::shown_size);
    let fit = given.unwrap_or(images::MAX_SIZE);
    let fit = ((fit.0 * scale).ceil() as u32, (fit.1 * scale).ceil() as u32);
    let look = row
        .images
        .update(cx, |images, cx| images.get(&image.url, fit, cx));
    let natural = match &look {
        Look::Ready { natural, .. }
        | Look::Loading {
            natural: Some(natural),
        } => Some(images::shown_size(*natural)),
        _ => None,
    };
    let url = image.url.clone();
    let view = row.view.clone();
    let open = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
        let _ = view.update(cx, |view, cx| {
            view.open_link(url.clone(), "the image".into());
            cx.notify();
        });
    };
    let key = ((row.ix as u64) << 16) | b as u64;
    let frame = div()
        .id(ElementId::NamedInteger("image".into(), key))
        .my(px(6.0))
        .rounded(px(8.0))
        .overflow_hidden()
        .cursor_pointer()
        .on_click(open);
    if let Look::Failed(why) = look {
        return frame
            .px(px(10.0))
            .py(px(6.0))
            .max_w(px(images::MAX_SIZE.0))
            .bg(color(colors::SURFACE))
            .text_size(px(12.0))
            .text_color(color(colors::DIM))
            .child(format!(
                "Couldn't show the image ({why}). Click to open it."
            ))
            .into_any_element();
    }
    let (width, height) = given.or(natural).unwrap_or(PLACEHOLDER);
    let frame = frame
        .w(px(width))
        .h(px(height))
        .max_w_full()
        .bg(color(colors::SURFACE));
    match look {
        Look::Ready { image, .. } => frame
            // With an ID, GPUI animates GIFs: the frame shown is kept in
            // its element state.
            .child(
                img(image)
                    .id(ElementId::NamedInteger("picture".into(), key))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element(),
        _ => frame
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(color(colors::DIM))
            .child("Loading image…")
            .into_any_element(),
    }
}

/// A paragraph is one [`MessageText`], wrapped to the width, with a run per
/// piece; it can be selected and copied, and its links clicked. An empty
/// one is a blank line.
fn paragraph(row: &Row, p: usize, pieces: &[Piece]) -> AnyElement {
    let mut text = String::new();
    let mut runs = Vec::with_capacity(pieces.len());
    let mut links: Vec<(Range<usize>, String, String)> = Vec::new();
    for piece in pieces.iter().filter(|piece| !piece.text.is_empty()) {
        let start = text.len();
        text.push_str(&piece.text);
        runs.push(run(piece, row.fonts));
        if let Some(url) = &piece.style.link {
            links.push((start..text.len(), url.clone(), piece.text.trim().to_owned()));
        }
    }
    if text.is_empty() {
        return div().h(px(20.0)).into_any_element();
    }
    let text = MessageText::new(
        ElementId::NamedInteger("text".into(), paragraph_key(row.id, p)),
        text,
        runs,
        color(colors::ACCENT).opacity(0.3),
    )
    .order(((row.ix as u64) << 16) | p as u64);
    if links.is_empty() {
        return text.into_any_element();
    }
    let ranges = links.iter().map(|(range, _, _)| range.clone()).collect();
    let view = row.view.clone();
    text.links(ranges, move |i, _window, cx| {
        let (_, url, label) = links[i].clone();
        let _ = view.update(cx, |view, cx| {
            view.open_link(url, label);
            cx.notify();
        });
    })
    .into_any_element()
}

/// Paragraph `p` of message `id`: unique within the list, which gives its
/// rows no IDs of their own, and still the paragraph's when older messages
/// come in above it, as its part of a selection is kept under it.
fn paragraph_key(id: &str, p: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    (id, p).hash(&mut hasher);
    hasher.finish()
}

fn run(piece: &Piece, fonts: &Fonts) -> TextRun {
    let style = &piece.style;
    let mut font = font(if style.code {
        fonts.mono.clone()
    } else {
        fonts.sans.clone()
    });
    if style.bold {
        font.weight = FontWeight::BOLD;
    } else if style.mention || style.mention_you {
        font.weight = FontWeight::SEMIBOLD;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }
    let text = if style.mention || style.mention_you || style.link.is_some() {
        colors::ACCENT
    } else if style.dim {
        colors::DIM
    } else {
        colors::TEXT
    };
    let background = if style.mention_you {
        Some(color(colors::ACCENT).opacity(0.18))
    } else if style.code {
        Some(color(colors::SURFACE))
    } else {
        None
    };
    TextRun {
        len: piece.text.len(),
        font,
        color: color(text),
        background_color: background,
        underline: style.link.is_some().then_some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(color(colors::ACCENT).opacity(0.4)),
            wavy: false,
        }),
        strikethrough: style.strike.then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: None,
        }),
    }
}

pub fn color(Rgb(r, g, b): Rgb) -> Hsla {
    gpui::rgb(u32::from_be_bytes([0, r, g, b])).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_rows_that_changed() {
        let ids = |s: &str| s.chars().collect::<Vec<_>>();
        // A new message at the end.
        assert_eq!(changed(&ids("abc"), &ids("abcd")), (3..3, 1));
        // Older ones above.
        assert_eq!(changed(&ids("cd"), &ids("abcd")), (0..0, 2));
        // One edited in the middle.
        assert_eq!(changed(&ids("abcd"), &ids("abxd")), (2..3, 1));
        // Nothing.
        assert_eq!(changed(&ids("ab"), &ids("ab")), (2..2, 0));
        // All new.
        assert_eq!(changed(&ids("ab"), &ids("xyz")), (0..2, 3));
        // Repeated rows don't count twice.
        assert_eq!(changed(&ids("aa"), &ids("aaa")), (2..2, 1));
    }

    #[test]
    fn keeps_only_the_latest_lists() {
        let batch = vec![
            Update::Chats(Vec::new()),
            Update::Starting("a".into()),
            Update::Chats(Vec::new()),
            Update::Quit,
        ];
        let kinds: Vec<&str> = latest(batch)
            .map(|u| match u {
                Update::Chats(_) => "chats",
                Update::Starting(_) => "starting",
                Update::Quit => "quit",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["starting", "chats", "quit"]);
    }
}
