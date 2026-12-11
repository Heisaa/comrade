//! The chat view: chat list on the left, messages and the compose box on
//! the right, status bar at the bottom. State and keys live here; drawing
//! is in `draw`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use comrade_core::api::{
    Api, ApiOptions, ChatMessages, Command, Event, Message, Person, Picture, PresenceStatus,
    QUICK_REACTIONS, Quoted, SearchResult, Status, SyncStatus, edit_draft,
};
use comrade_core::html::{self, TargetKind};
use comrade_core::notify::DesktopNotifier;
use comrade_core::open::{self as opener, web_url};
use comrade_core::paths::Paths;
use comrade_core::push::{PushOptions, PushStatus, Tailscale};
use comrade_core::store::{self, AttachmentKind, ChatSummary, Store};
use comrade_core::{Error, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event as Input, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use futures_util::StreamExt;
use ratatui::layout::Position;
use ratatui::style::Style;
use ratatui::widgets::ListState;
use ratatui_image::picker::Picker;
use ratatui_textarea::{TextArea, WrapMode};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::App;
use crate::clipboard::{self, Copied, Pasted};
use crate::draw::{self, Areas, Rendered, Selection, Spot, Target};
use crate::images::{Encoded, Images};
use crate::keys::{Action, Context, Keymap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Chats,
    Messages,
    Compose,
    Search,
    /// The list of links, files and images, over the messages.
    Links,
    /// Picking a message to react to, reply to, edit or delete.
    React,
    /// Finding people for a new chat, in the chat list's place.
    People,
    /// The list of statuses, over the messages.
    Status,
}

pub struct Ui {
    pub chats: Vec<ChatSummary>,
    pub list: ListState,
    pub focus: Focus,
    pub open: Option<OpenChat>,
    /// The search pane, shown instead of the chat list while open.
    pub search: Option<Search>,
    /// The list of links, files and images in the open chat.
    pub links: Option<Links>,
    /// Being opened, for the status bar: its URL and what it is.
    pub opening: Option<(String, String)>,
    /// Send links to the terminal as OSC 8 hyperlinks, so they can be
    /// clicked (or picked with the terminal's own link keys).
    pub hyperlinks: bool,
    pub compose: TextArea<'static>,
    /// What goes with the compose box's text.
    pub writing: Writing,
    /// People whose names start with the `@name` you're typing.
    pub mention: Option<Mentioning>,
    /// Esc hid the list of people for the `@` here (row, column).
    mention_hidden: Option<(usize, usize)>,
    /// Starting a new chat: finding the people.
    pub new_chat: Option<NewChat>,
    /// Choosing your status.
    pub statuses: Option<Statuses>,
    /// Your presence in Teams, as comrade sets it.
    pub presence: Option<PresenceStatus>,
    /// Sign in at this address: what to do, and the address.
    pub sign_in: Option<(String, String)>,
    /// Worth saying, but not an error: gone with the next key.
    pub notice: Option<String>,
    /// Messages on their way to Graph.
    pub pending: Vec<Pending>,
    pub push: Option<PushStatus>,
    pub sync: Option<SyncStatus>,
    pub error: Option<String>,
    /// The terminal window has focus (as far as the terminal reports it).
    pub window_focused: bool,
    /// Rows the message pane showed last time, for paging.
    pub page_height: usize,
    pub keys: Keymap,
    /// Images in messages, when the terminal can draw them and the config
    /// doesn't turn them off.
    pub images: Option<Images>,
    /// Where the last draw put things, for the mouse.
    pub areas: Areas,
    /// The message you're picking to react to.
    pub picking: Option<Picking>,
    /// Unsent text in chats other than the open one.
    drafts: HashMap<String, Saved>,
    /// Images read from the clipboard come back here, for a chat.
    clipboard: Option<UnboundedSender<(String, Pasted)>>,
    /// The left button went down on the messages, here and on this spot:
    /// a click there acts when it comes up, unless it dragged a selection.
    pressed: Option<(Position, Spot)>,
    /// Text selected in the messages, for the event loop to copy.
    to_copy: Option<String>,
    notifier: Option<Arc<DesktopNotifier>>,
    /// Chats with a desktop notification showing.
    notified: HashSet<String>,
    last_local_id: u64,
    quit: bool,
    /// Clear and redraw the whole screen.
    redraw: bool,
}

pub struct OpenChat {
    pub id: String,
    pub messages: Vec<Message>,
    pub at_start: bool,
    pub loading_older: bool,
    /// Lines scrolled up from the newest message.
    pub scroll: usize,
    /// Bumped whenever `messages` changes, so drawing knows to re-render.
    pub version: u64,
    pub rendered: Option<Rendered>,
    /// The draw reached the top and wants older messages.
    pub wants_older: bool,
    /// Scroll to this message once it's drawn (a search hit).
    pub jump_to: Option<String>,
    /// Mark this message (a search hit).
    pub highlight: Option<String>,
    /// Text selected with the mouse.
    pub selection: Option<Selection>,
    /// Its members but you: who you can mention.
    pub members: Vec<Person>,
    older_requested: bool,
    mark_read_sent: bool,
}

#[derive(Default)]
pub struct Search {
    pub query: String,
    pub results: Vec<SearchResult>,
    pub list: ListState,
}

pub struct Links {
    /// Newest first.
    pub items: Vec<LinkItem>,
    pub list: ListState,
    /// Where you were.
    back: Focus,
}

impl Links {
    /// The list with its first item picked; `back` is where closing it goes.
    pub fn new(items: Vec<LinkItem>, back: Focus) -> Self {
        let mut list = ListState::default();
        list.select((!items.is_empty()).then_some(0));
        Self { items, list, back }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkItem {
    pub kind: LinkKind,
    /// The link's text, the file's name, or "Image".
    pub label: String,
    /// The site, "email", "file" or "image".
    pub detail: String,
    pub url: String,
    /// Who sent it: a name, or "You".
    pub from: String,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Link,
    Image,
    File,
}

/// What you can open in `messages`, newest first, each address once.
pub fn link_items(messages: &[Message]) -> Vec<LinkItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for m in messages.iter().rev() {
        let row = &m.row;
        if row.deleted_at.is_some() {
            continue;
        }
        let from = if m.mine {
            "You".to_owned()
        } else {
            row.sender.name().unwrap_or("Unknown").to_owned()
        };
        let mut add = |kind, label: String, detail: String, url: String| {
            if seen.insert(url.clone()) {
                items.push(LinkItem {
                    kind,
                    label,
                    detail,
                    url,
                    from: from.clone(),
                    at: row.created_at,
                });
            }
        };
        for target in html::targets(&row.body_html) {
            let Some(url) = web_url(&target.url) else {
                continue;
            };
            match target.kind {
                TargetKind::Link => {
                    let detail = opener::site(&url).unwrap_or_else(|| "email".into());
                    add(LinkKind::Link, target.text, detail, url);
                }
                // As written: the core recognizes images on Graph by it.
                TargetKind::Image => {
                    add(LinkKind::Image, "Image".into(), "image".into(), target.url)
                }
            }
        }
        for attachment in &row.attachments {
            if attachment.kind != AttachmentKind::File {
                continue;
            }
            if let Some(url) = attachment.url.as_deref().and_then(web_url) {
                let name = attachment.name.clone().unwrap_or_else(|| "File".into());
                add(LinkKind::File, name, "file".into(), url);
            }
        }
    }
    items
}

/// A message picked to react to (or reply to, edit or delete), marked in
/// the messages, with the quick reactions under them.
pub struct Picking {
    pub message_id: String,
    /// `d` was pressed: delete it if you say yes.
    pub confirm_delete: bool,
    /// Where you were.
    back: Focus,
}

/// Messages you can react to (and reply to): not system events or
/// deleted ones.
fn reactable(m: &Message) -> bool {
    m.row.message_type == "message"
        && m.row.deleted_at.is_none()
        && m.row.sender != comrade_core::graph::models::Sender::System
}

/// Messages you can pick: those you can react to, and yours you deleted
/// (to bring them back).
fn pickable(m: &Message) -> bool {
    reactable(m) || (m.mine && m.row.deleted_at.is_some())
}

pub struct Pending {
    pub local_id: u64,
    pub chat_id: String,
    pub text: String,
    /// What went with it, back in the compose box if it fails. An edit
    /// has `editing`.
    pub writing: Writing,
}

/// What goes with the compose box's text.
#[derive(Debug, Default)]
pub struct Writing {
    /// People picked from the list for `@`; those whose `@Name` is still
    /// in the text are mentioned.
    pub mentions: Vec<Person>,
    /// Images to send under the text.
    pub pictures: Vec<Picture>,
    /// The message this replies to, quoted above it.
    pub reply: Option<Quoted>,
    /// This is a change to one of your messages.
    pub editing: Option<Editing>,
}

impl Writing {
    /// Nothing but (maybe) the text.
    pub fn is_empty(&self) -> bool {
        self.pictures.is_empty() && self.reply.is_none() && self.editing.is_none()
    }

    /// The people `text` still mentions, each once.
    fn mentioned(&self, text: &str) -> Vec<Person> {
        let mut people: Vec<Person> = Vec::new();
        for person in &self.mentions {
            if text.contains(&format!("@{}", person.name))
                && !people.iter().any(|p| p.user_id == person.user_id)
            {
                people.push(person.clone());
            }
        }
        people
    }
}

/// Editing one of your messages.
#[derive(Debug)]
pub struct Editing {
    pub message_id: String,
    /// What the compose box held before: back once the edit is sent or
    /// cancelled.
    before: Box<Saved>,
}

/// The compose box's text and what goes with it, put aside.
#[derive(Debug, Default)]
pub struct Saved {
    lines: Vec<String>,
    writing: Writing,
}

impl Saved {
    fn is_empty(&self) -> bool {
        self.lines.iter().all(String::is_empty) && self.writing.is_empty()
    }

    /// Put a message that failed back: above the text, or (an edit) in
    /// the box with this waiting until it's done.
    fn put_back(self, text: &str, mut failed: Writing) -> Saved {
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if let Some(editing) = &mut failed.editing {
            *editing.before = self;
            return Saved {
                lines,
                writing: failed,
            };
        }
        let Saved {
            lines: now,
            writing,
        } = self;
        if let Some(mut editing) = writing.editing {
            // A send that failed while you edit: back in what waits.
            let before = std::mem::take(&mut *editing.before);
            editing.before = Box::new(before.put_back(text, failed));
            return Saved {
                lines: now,
                writing: Writing {
                    editing: Some(editing),
                    ..writing
                },
            };
        }
        lines.extend(now);
        let mut mentions = failed.mentions;
        mentions.extend(writing.mentions);
        let mut pictures = failed.pictures;
        pictures.extend(writing.pictures);
        Saved {
            lines,
            writing: Writing {
                mentions,
                pictures,
                reply: failed.reply.or(writing.reply),
                editing: None,
            },
        }
    }
}

/// The list of people for the `@name` being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mentioning {
    /// Where the `@` is: row, and column in characters.
    at: (usize, usize),
    /// What follows it, up to the cursor.
    pub query: String,
    pub people: Vec<Person>,
    pub selected: usize,
}

/// Finding people to start a chat with.
#[derive(Debug, Default)]
pub struct NewChat {
    pub query: String,
    pub people: Vec<Person>,
    pub list: ListState,
    /// Your organization was searched too.
    pub complete: bool,
    pub error: Option<String>,
    /// Added with Tab: the chat is with them, and whoever is chosen.
    pub to: Vec<Person>,
    /// Asked the core to start it.
    pub starting: bool,
}

impl NewChat {
    /// Everyone the chat would be with: those added, and the one chosen.
    pub fn people(&self) -> Vec<Person> {
        let mut people = self.to.clone();
        if let Some(chosen) = self.list.selected().and_then(|i| self.people.get(i))
            && !people.iter().any(|p| p.user_id == chosen.user_id)
        {
            people.push(chosen.clone());
        }
        people
    }
}

/// What the list of statuses offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusItem {
    /// Available while comrade runs, Away while you're idle.
    Automatic,
    Status(Status),
    SignIn,
}

impl StatusItem {
    pub fn label(self) -> &'static str {
        match self {
            StatusItem::Automatic => "Automatic",
            StatusItem::Status(status) => status.label(),
            StatusItem::SignIn => "Sign in again",
        }
    }
}

pub struct Statuses {
    pub items: Vec<StatusItem>,
    pub list: ListState,
    /// The status chosen now, marked in the list.
    pub current: Option<StatusItem>,
    /// Where you were.
    back: Focus,
}

impl Statuses {
    fn new(presence: Option<&PresenceStatus>, back: Focus) -> Self {
        let mut items = vec![StatusItem::Automatic];
        items.extend(Status::ALL.map(StatusItem::Status));
        let current = match presence {
            Some(PresenceStatus::Set {
                chosen: Some(status),
                ..
            }) => Some(StatusItem::Status(*status)),
            Some(PresenceStatus::Set { chosen: None, .. }) => Some(StatusItem::Automatic),
            _ => None,
        };
        if matches!(presence, Some(PresenceStatus::NeedsSignIn)) {
            items.insert(0, StatusItem::SignIn);
        } else {
            items.push(StatusItem::SignIn);
        }
        let mut list = ListState::default();
        let at = current.and_then(|c| items.iter().position(|i| *i == c));
        list.select(Some(at.unwrap_or(0)));
        Self {
            items,
            list,
            current,
            back,
        }
    }
}

impl OpenChat {
    pub fn new(id: String) -> Self {
        Self {
            id,
            messages: Vec::new(),
            at_start: false,
            loading_older: false,
            scroll: 0,
            version: 0,
            rendered: None,
            wants_older: false,
            jump_to: None,
            highlight: None,
            selection: None,
            members: Vec::new(),
            older_requested: false,
            mark_read_sent: false,
        }
    }
}

pub async fn run(app: App, paths: &Paths) -> Result<()> {
    let keys = Keymap::new(&app.config.keys)
        .map_err(|e| Error::Config(format!("{}: {e}", paths.config_file().display())))?;
    let store = Store::open(&paths.database())?;
    let me = my_user_id(&app, &store).await?;
    let push = PushOptions {
        user_id: me.clone(),
        listen_port: app.config.listen_port,
        funnel_port: app.config.funnel_port,
        tailscale: Tailscale::default(),
    };
    let notifier = if app.config.notifications {
        DesktopNotifier::connect().await.map(Arc::new)
    } else {
        None
    };
    let (api, mut events) = Api::start(
        app.graph.clone(),
        store,
        ApiOptions {
            user_id: me,
            push: Some(push),
            images_dir: paths.images_dir(),
            presence: app.config.presence,
        },
    );

    let mut terminal = ratatui::try_init()?;
    // Which image protocol the terminal speaks and its font's size in
    // pixels, asked before anything else can answer on stdin. Not the
    // Linux console's: its colours are too few for images.
    let console = matches!(std::env::var("TERM").as_deref(), Ok("linux" | "dumb"));
    let images = if app.config.terminal_images && !console {
        match Picker::from_query_stdio() {
            Ok(picker) => {
                tracing::info!(
                    "images: {:?}, font {:?}",
                    picker.protocol_type(),
                    picker.font_size()
                );
                Some(Images::new(picker))
            }
            Err(e) => {
                tracing::warn!("no images: the terminal didn't say how ({e})");
                None
            }
        }
    } else {
        None
    };
    let mut stdout = std::io::stdout();
    // Pasted text arrives as one event, so its newlines don't send it.
    let _ = crossterm::execute!(stdout, EnableFocusChange, EnableBracketedPaste);
    // Lets terminals that support it (kitty, foot, WezTerm, Ghostty…) report
    // Shift+Enter, which then adds a line like Alt+Enter.
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        && crossterm::execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok();
    let mouse = app.config.mouse;
    if mouse {
        let _ = write!(stdout, "{MOUSE_ON}").and_then(|()| stdout.flush());
        // A panic restores the terminal (ratatui's hook); the mouse too, or
        // the shell would get the clicks.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = write!(std::io::stdout(), "{MOUSE_OFF}");
            hook(info);
        }));
    }
    // Save the window title, to put it back on exit (xterm's title stack;
    // terminals without one ignore this).
    let _ = write!(stdout, "{SAVE_TITLE}").and_then(|()| stdout.flush());
    let result = event_loop(&mut terminal, &api, &mut events, notifier, keys, images).await;
    let _ = write!(stdout, "{RESTORE_TITLE}").and_then(|()| stdout.flush());
    if mouse {
        let _ = write!(stdout, "{MOUSE_OFF}").and_then(|()| stdout.flush());
    }
    if enhanced {
        let _ = crossterm::execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = crossterm::execute!(stdout, DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();

    print!("Stopping live updates…");
    let _ = std::io::stdout().flush();
    api.shutdown().await;
    println!(" done.");
    result
}

/// Lines the wheel scrolls the messages by, per step.
const WHEEL_LINES: usize = 3;

/// Report clicks, the wheel and moves while a button is down (1002, for
/// selecting), in SGR form (1006), but not every move of the mouse.
const MOUSE_ON: &str = "\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l";

/// Push and pop the window title (XTWINOPS 22 and 23).
const SAVE_TITLE: &str = "\x1b[22;0t";
const RESTORE_TITLE: &str = "\x1b[23;0t";

/// Your user ID: from Graph, or from the cache when offline.
async fn my_user_id(app: &App, store: &Store) -> Result<String> {
    match app.graph.me().await {
        Ok(me) => {
            let id = me.id.clone();
            store.call(move |c| store::kv_set(c, "me", &id)).await?;
            Ok(me.id)
        }
        Err(e @ Error::Http(_)) => store.call(|c| store::kv_get(c, "me")).await?.ok_or(e),
        Err(e) => Err(e),
    }
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    api: &Api,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    notifier: Option<Arc<DesktopNotifier>>,
    keys: Keymap,
    images: Option<(Images, UnboundedReceiver<Encoded>)>,
) -> Result<()> {
    let mut ui = Ui::new();
    ui.notifier = notifier;
    ui.keys = keys;
    let (pasted_tx, mut pasted) = tokio::sync::mpsc::unbounded_channel();
    ui.clipboard = Some(pasted_tx);
    let (copied_tx, mut copied) = tokio::sync::mpsc::unbounded_channel();
    let mut encoded = None;
    if let Some((images, done)) = images {
        ui.images = Some(images);
        encoded = Some(done);
    }
    // The Linux console would print the link codes.
    ui.hyperlinks = !matches!(std::env::var("TERM").as_deref(), Ok("linux" | "dumb"));
    let mut input = EventStream::new();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut title = String::new();
    loop {
        terminal.draw(|frame| draw::draw(frame, &mut ui))?;
        ui.after_draw(api);
        if ui.window_title() != title {
            title = ui.window_title();
            let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(&title));
        }
        tokio::select! {
            key = input.next() => match key {
                Some(Ok(event)) => ui.on_input(event, api, terminal)?,
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
            event = events.recv() => match event {
                Some(event) => ui.on_event(event, api),
                None => return Err(Error::Push("the core stopped".into())),
            },
            Some((chat_id, result)) = pasted.recv() => ui.on_pasted(&chat_id, result),
            Some(result) = copied.recv() => {
                if let Copied::ToTerminal(text) = &result {
                    let mut stdout = std::io::stdout();
                    let _ = write!(stdout, "{}", clipboard::osc52(text)).and_then(|()| stdout.flush());
                }
                ui.on_copied(result);
            },
            Some(done) = async {
                match &mut encoded {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(images) = &mut ui.images {
                    images.encoded(done);
                }
            },
            _ = terminate.recv() => return Ok(()),
            _ = hangup.recv() => return Ok(()),
        }
        if let Some(text) = ui.to_copy.take() {
            let done = copied_tx.clone();
            tokio::spawn(async move {
                let _ = done.send(clipboard::copy(text).await);
            });
        }
        if ui.quit {
            return Ok(());
        }
    }
}

/// Editing a one-line query: letters, Backspace, Ctrl+U (clear) and
/// Ctrl+W (delete a word). Whether it changed.
fn edit_query(query: &mut String, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Backspace => {
            query.pop();
        }
        KeyCode::Char('u') if ctrl => query.clear(),
        KeyCode::Char('w') if ctrl => {
            let kept = query.trim_end().rfind(' ').map_or(0, |i| i + 1);
            query.truncate(kept);
        }
        KeyCode::Char(c) if !ctrl && !alt => query.push(c),
        _ => return false,
    }
    true
}

/// The most people the list for `@` shows.
pub const MENTION_ROWS: usize = 5;

/// Members with a word of their name starting with `query`, any case.
fn mention_matches(members: &[Person], query: &str) -> Vec<Person> {
    let query = query.to_lowercase();
    members
        .iter()
        .filter(|p| {
            p.name
                .to_lowercase()
                .split_whitespace()
                .any(|word| word.starts_with(&query))
        })
        .take(MENTION_ROWS)
        .cloned()
        .collect()
}

/// An empty compose box, or one holding `lines`.
fn compose_box(lines: Vec<String>) -> TextArea<'static> {
    let mut textarea = if lines.is_empty() {
        TextArea::default()
    } else {
        TextArea::new(lines)
    };
    textarea.set_wrap_mode(WrapMode::WordOrGlyph);
    textarea.set_cursor_line_style(Style::default());
    textarea.set_placeholder_text("Write a message");
    textarea.move_cursor(ratatui_textarea::CursorMove::Bottom);
    textarea.move_cursor(ratatui_textarea::CursorMove::End);
    textarea
}

impl Ui {
    pub fn new() -> Self {
        Self {
            chats: Vec::new(),
            list: ListState::default(),
            focus: Focus::Chats,
            open: None,
            search: None,
            links: None,
            opening: None,
            hyperlinks: false,
            compose: compose_box(Vec::new()),
            writing: Writing::default(),
            mention: None,
            mention_hidden: None,
            new_chat: None,
            statuses: None,
            presence: None,
            sign_in: None,
            notice: None,
            clipboard: None,
            pressed: None,
            to_copy: None,
            pending: Vec::new(),
            push: None,
            sync: None,
            error: None,
            window_focused: true,
            page_height: 20,
            keys: Keymap::default(),
            drafts: HashMap::new(),
            notifier: None,
            notified: HashSet::new(),
            last_local_id: 0,
            quit: false,
            redraw: false,
            images: None,
            areas: Areas::default(),
            picking: None,
        }
    }

    fn on_event(&mut self, event: Event, api: &Api) {
        match event {
            Event::Chats(chats) => {
                let selected = self.selected_id();
                self.chats = chats;
                let index = selected
                    .and_then(|id| self.chats.iter().position(|c| c.id == id))
                    .or((!self.chats.is_empty()).then_some(0));
                self.list.select(index);
                if let Some(open) = &mut self.open {
                    let read = self
                        .chats
                        .iter()
                        .find(|c| c.id == open.id)
                        .is_some_and(|c| c.unread == 0 && !c.unread_more);
                    if read {
                        open.mark_read_sent = false;
                    }
                }
                self.mark_read_if_looking(api);
            }
            Event::Messages(ChatMessages {
                chat_id,
                messages,
                at_start,
                loading_older,
                members,
            }) => {
                if let Some(open) = self.open.as_mut().filter(|o| o.id == chat_id) {
                    // Ask again at the top only after older messages
                    // arrived; after a failure, wait until you scroll up.
                    let oldest = |m: &[Message]| m.first().map(|m| m.row.id.clone());
                    if !loading_older && oldest(&open.messages) != oldest(&messages) {
                        open.older_requested = false;
                    }
                    open.messages = messages;
                    open.at_start = at_start;
                    open.loading_older = loading_older;
                    open.members = members;
                    open.version += 1;
                    let gone = self
                        .picking
                        .as_ref()
                        .is_some_and(|p| !open.messages.iter().any(|m| m.row.id == p.message_id));
                    if gone {
                        self.close_picking();
                    }
                }
            }
            Event::Sent {
                local_id,
                chat_id,
                error,
            } => {
                let Some(at) = self.pending.iter().position(|p| p.local_id == local_id) else {
                    return;
                };
                let pending = self.pending.remove(at);
                if let Some(error) = error {
                    let edit = pending.writing.editing.is_some();
                    self.restore_unsent(&chat_id, &pending.text, pending.writing);
                    self.error = Some(if edit {
                        format!("Couldn't save the edit: {error}. It's back in its compose box.")
                    } else {
                        format!("Couldn't send: {error}. The message is back in its compose box.")
                    });
                }
            }
            Event::SearchResults { query, results } => {
                if let Some(search) = self.search.as_mut().filter(|s| s.query == query) {
                    search.list.select((!results.is_empty()).then_some(0));
                    search.results = results;
                }
            }
            Event::Notify(notification) => {
                if self.looking_at() == Some(notification.chat_id.as_str()) {
                    return;
                }
                if let Some(notifier) = &self.notifier {
                    self.notified.insert(notification.chat_id.clone());
                    let notifier = notifier.clone();
                    tokio::spawn(async move { notifier.show(&notification).await });
                }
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
            Event::Push(status) => self.push = Some(status),
            Event::Sync(status) => self.sync = Some(status),
            Event::ImageFetched { url, result } => {
                if let Some(images) = &mut self.images {
                    images.fetched(url, result);
                }
            }
            Event::SignedOut(why) => {
                self.error = Some(match self.keys.first(Context::Panes, Action::Status) {
                    Some(key) => format!("Signed out ({why}). Press {key} to sign in again."),
                    None => format!("Signed out ({why}). Quit and run `comrade login`."),
                })
            }
            Event::People {
                query,
                people,
                complete,
                error,
            } => {
                let Some(new_chat) = self.new_chat.as_mut().filter(|n| n.query == query) else {
                    return;
                };
                // The one chosen stays chosen as more people arrive.
                let chosen = new_chat
                    .list
                    .selected()
                    .and_then(|i| new_chat.people.get(i))
                    .map(|p| p.user_id.clone());
                let at = chosen.and_then(|id| people.iter().position(|p| p.user_id == id));
                new_chat
                    .list
                    .select((!people.is_empty()).then_some(at.unwrap_or(0)));
                new_chat.people = people;
                new_chat.complete = complete;
                new_chat.error = error;
            }
            Event::ChatStarted(Ok(chat_id)) => {
                if self.new_chat.take().is_some() {
                    api.send(Command::FindPeople {
                        query: String::new(),
                    });
                }
                self.open_chat(chat_id, None, api);
                self.focus = Focus::Compose;
            }
            Event::ChatStarted(Err(error)) => {
                if let Some(new_chat) = &mut self.new_chat {
                    new_chat.starting = false;
                }
                self.error = Some(format!("Couldn't start the chat: {error}"));
            }
            Event::Presence(presence) => {
                if let Some(statuses) = &mut self.statuses {
                    let back = statuses.back;
                    let selected = statuses.list.selected();
                    *statuses = Statuses::new(Some(&presence), back);
                    statuses.list.select(selected);
                }
                self.presence = Some(presence);
            }
            Event::SignInPrompt { text, url } => self.sign_in = Some((text, url)),
            Event::SignedIn(result) => {
                self.sign_in = None;
                match result {
                    Ok(()) => self.notice = Some("Signed in.".into()),
                    Err(why) => self.error = Some(format!("Couldn't sign in: {why}")),
                }
            }
            Event::Error(message) => self.error = Some(message),
        }
    }

    /// An image read from the clipboard, for the chat it was pasted in;
    /// or why there's none.
    pub fn on_pasted(&mut self, chat_id: &str, result: Pasted) {
        self.notice = None;
        let picture = match result {
            Ok(picture) => picture,
            Err(why) => {
                self.error = Some(why);
                return;
            }
        };
        if self.open.as_ref().is_some_and(|o| o.id == chat_id) {
            self.writing.pictures.push(picture);
        } else {
            let draft = self.drafts.entry(chat_id.to_owned()).or_default();
            draft.writing.pictures.push(picture);
        }
    }

    fn on_input(
        &mut self,
        event: Input,
        api: &Api,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> Result<()> {
        match event {
            Input::Key(key) if key.kind != KeyEventKind::Release => {
                self.on_key(key, api);
                if std::mem::take(&mut self.redraw) {
                    terminal.clear()?;
                }
            }
            Input::Paste(text) if self.focus == Focus::Compose => {
                self.compose
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
                self.update_mention();
            }
            Input::Paste(text) if self.focus == Focus::People => {
                let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some(new_chat) = &mut self.new_chat {
                    new_chat.query.push_str(&line);
                }
                self.people_changed(api);
            }
            Input::Paste(text) if self.focus == Focus::Search => {
                let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some(search) = &mut self.search {
                    search.query.push_str(&line);
                }
                self.search_changed(api);
            }
            Input::Mouse(mouse) => self.on_mouse(mouse, api),
            Input::FocusGained => {
                self.window_focused = true;
                self.mark_read_if_looking(api);
            }
            Input::FocusLost => self.window_focused = false,
            _ => {}
        }
        Ok(())
    }

    /// Clicks and the wheel, on what the last draw put there.
    pub fn on_mouse(&mut self, mouse: MouseEvent, api: &Api) {
        // The Funnel approval covers everything until it's dealt with.
        if matches!(self.push, Some(PushStatus::ApproveFunnel { .. })) {
            return;
        }
        let at = Position::new(mouse.column, mouse.row);
        // A click hides the address to sign in at, as a key does.
        if self.sign_in.is_some() {
            if let MouseEventKind::Down(_) = mouse.kind {
                self.sign_in = None;
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(at, true, api),
            MouseEventKind::ScrollDown => self.wheel(at, false, api),
            MouseEventKind::Down(MouseButton::Left) => {
                self.error = None;
                self.notice = None;
                if let Some(open) = &mut self.open {
                    open.selection = None;
                }
                // On the messages, a drag selects: wait and see.
                self.pressed = self.spot_at(at).map(|spot| (at, spot));
                if self.pressed.is_none() {
                    self.click(at, api);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag(at, api),
            MouseEventKind::Up(MouseButton::Left) => self.release(at, api),
            // On a message: pick it to react to.
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(id) = self.message_at(at) {
                    self.close_links();
                    self.close_statuses();
                    self.start_picking(Some(id));
                }
            }
            _ => {}
        }
    }

    /// The spot in the messages at `at`, where a selection can start:
    /// not while something is open over them.
    fn spot_at(&self, at: Position) -> Option<Spot> {
        if self.statuses.is_some() || self.picking.is_some() || self.links.is_some() {
            return None;
        }
        let lines = self.areas.message_lines?;
        let count = self.open.as_ref()?.rendered.as_ref()?.line_count();
        lines
            .area()
            .contains(at)
            .then(|| lines.spot_near(at, count))
            .flatten()
    }

    /// Dragging from the messages selects their text; past their top or
    /// bottom, it scrolls a line each move.
    fn drag(&mut self, at: Position, api: &Api) {
        let (Some((_, anchor)), Some(lines)) = (self.pressed, self.areas.message_lines) else {
            return;
        };
        let area = lines.area();
        if at.y < area.y {
            self.scroll(Action::Up, api);
        } else if at.y >= area.bottom() {
            self.scroll(Action::Down, api);
        }
        let Some(open) = &mut self.open else { return };
        let Some(rendered) = &open.rendered else {
            return;
        };
        if let Some(head) = lines.spot_near(at, rendered.line_count()) {
            let anchor = open.selection.map_or(anchor, |s| s.anchor);
            open.selection = Some(Selection { anchor, head });
        }
    }

    /// The button came up: copy what a drag selected, or click where it
    /// went down.
    fn release(&mut self, at: Position, api: &Api) {
        let Some((pressed, _)) = self.pressed.take() else {
            return;
        };
        let Some(open) = &mut self.open else { return };
        let Some(selection) = open.selection else {
            self.click(pressed, api);
            return;
        };
        let Some(rendered) = &open.rendered else {
            return;
        };
        let head = self
            .areas
            .message_lines
            .and_then(|lines| lines.spot_near(at, rendered.line_count()))
            .unwrap_or(selection.head);
        let selection = Selection { head, ..selection };
        let text = rendered.selected_text(&selection);
        if text.is_empty() {
            open.selection = None;
        } else {
            open.selection = Some(selection);
            self.to_copy = Some(text);
        }
    }

    /// Selected text was copied (or sent to the terminal to copy).
    pub fn on_copied(&mut self, _: Copied) {
        self.notice = Some("Copied.".into());
    }

    /// The message drawn at `at`.
    fn message_at(&self, at: Position) -> Option<String> {
        let (line, _) = self.areas.message_lines?.line_at(at)?;
        let rendered = self.open.as_ref()?.rendered.as_ref()?;
        rendered.message_at(line).map(str::to_owned)
    }

    /// The wheel scrolls the messages, or moves through the list it's over.
    fn wheel(&mut self, at: Position, up: bool, api: &Api) {
        let over = |area: Option<ratatui::layout::Rect>| area.is_some_and(|a| a.contains(at));
        let (link_up, link_down) = (Action::LinkUp, Action::LinkDown);
        if self.statuses.is_some() {
            if over(self.areas.statuses) {
                self.statuses_action(if up { link_up } else { link_down }, api);
            }
        } else if self.links.is_some() {
            if over(self.areas.links) {
                self.links_action(if up { link_up } else { link_down }, api);
            }
        } else if over(self.areas.people) {
            let action = if up {
                Action::ResultUp
            } else {
                Action::ResultDown
            };
            self.people_action(action, api);
        } else if over(self.areas.chats) {
            self.chat_list_action(if up { Action::Up } else { Action::Down }, api);
        } else if over(self.areas.search) {
            let action = if up {
                Action::ResultUp
            } else {
                Action::ResultDown
            };
            self.search_action(action, api);
        } else if over(self.areas.messages) {
            for _ in 0..WHEEL_LINES {
                self.scroll(if up { Action::Up } else { Action::Down }, api);
            }
        }
    }

    /// A click opens a chat, a search hit, a link or an image, or puts
    /// you where you clicked.
    fn click(&mut self, at: Position, api: &Api) {
        let areas = self.areas.clone();
        let over = |area: Option<ratatui::layout::Rect>| area.is_some_and(|a| a.contains(at));
        if let Some(statuses) = &mut self.statuses {
            match areas.status_list.and_then(|l| l.index_at(at)) {
                Some(index) => {
                    statuses.list.select(Some(index));
                    self.statuses_action(Action::Follow, api);
                }
                None if !over(areas.statuses) => self.close_statuses(),
                None => {}
            }
            return;
        }
        if self.picking.is_some() {
            // A reaction under the messages, another message, or away.
            if let Some(index) = areas.picker.as_ref().and_then(|p| p.index_at(at)) {
                self.react_with(index, api);
            } else if let Some(id) = self.message_at(at) {
                self.start_picking(Some(id));
            } else if !over(areas.picker.as_ref().map(|p| p.area)) {
                self.close_picking();
            }
            return;
        }
        if let Some(links) = &mut self.links {
            match areas.link_list.and_then(|l| l.index_at(at)) {
                Some(index) => {
                    links.list.select(Some(index));
                    self.links_action(Action::Follow, api);
                }
                None if !over(areas.links) => self.close_links(),
                None => {}
            }
            return;
        }
        if over(areas.people) {
            if let (Some(index), Some(new_chat)) = (
                areas.people_list.and_then(|l| l.index_at(at)),
                &mut self.new_chat,
            ) {
                new_chat.list.select(Some(index));
            }
            self.focus = Focus::People;
        } else if over(areas.chats) {
            match areas.chat_list.and_then(|l| l.index_at(at)) {
                Some(index) => {
                    self.list.select(Some(index));
                    self.open_selected(api);
                }
                None => self.focus = Focus::Chats,
            }
        } else if over(areas.search) {
            let hit = areas.search_list.and_then(|l| l.index_at(at));
            match (hit, &mut self.search) {
                (Some(index), Some(search)) => {
                    search.list.select(Some(index));
                    self.search_action(Action::Show, api);
                }
                _ => self.focus = Focus::Search,
            }
        } else if over(areas.compose) && self.open.is_some() {
            self.focus = Focus::Compose;
            self.mark_read_if_looking(api);
        } else if over(areas.messages) && self.open.is_some() {
            let target = areas
                .message_lines
                .and_then(|l| l.line_at(at))
                .and_then(|(line, col)| {
                    let rendered = self.open.as_ref()?.rendered.as_ref()?;
                    rendered.target_at(line, col)
                });
            match target {
                Some(Target::Reaction {
                    message_id,
                    emoji,
                    on,
                }) => self.react(message_id, emoji, on, api),
                // Opening something leaves you where you were (writing,
                // say).
                Some(Target::Link(url)) => {
                    let what = opener::site(&url).unwrap_or_else(|| "email".into());
                    api.send(Command::Open { url: url.clone() });
                    self.opening = Some((url, what));
                }
                Some(Target::Image(url)) if web_url(&url).is_some() => {
                    api.send(Command::Open { url: url.clone() });
                    self.opening = Some((url, "image".into()));
                }
                _ => self.focus = Focus::Messages,
            }
            self.mark_read_if_looking(api);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent, api: &Api) {
        // Any key dismisses the last error, and the address to sign in at
        // (signing in goes on).
        self.error = None;
        self.notice = None;
        if self.sign_in.take().is_some() || self.answer_delete(key, api) {
            return;
        }
        if self.focus == Focus::Compose && self.mention_key(key) {
            return;
        }
        let context = match self.focus {
            Focus::Compose => Context::Compose,
            Focus::Search | Focus::People => Context::Search,
            Focus::Links | Focus::Status => Context::Links,
            Focus::React => Context::React,
            Focus::Chats | Focus::Messages => Context::Panes,
        };
        let Some(action) = self.keys.action(context, &key) else {
            match self.focus {
                Focus::Compose => self.compose_typing(key),
                Focus::Search => self.search_typing(key, api),
                Focus::People => self.people_typing(key, api),
                // 1 to 6: the quick reactions.
                Focus::React => {
                    if let KeyCode::Char(digit @ '1'..='6') = key.code
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    {
                        self.react_with(usize::from(digit as u8 - b'1'), api);
                    }
                }
                Focus::Chats | Focus::Messages | Focus::Links | Focus::Status => {}
            }
            return;
        };
        match action {
            Action::Quit => self.quit = true,
            Action::Refresh => api.send(Command::Refresh),
            Action::Redraw => self.redraw = true,
            _ => match self.focus {
                Focus::Chats => self.chat_list_action(action, api),
                Focus::Messages => self.messages_action(action, api),
                Focus::Compose => self.compose_action(action, api),
                Focus::Search => self.search_action(action, api),
                Focus::Links => self.links_action(action, api),
                Focus::React => self.pick_action(action, api),
                Focus::People => self.people_action(action, api),
                Focus::Status => self.statuses_action(action, api),
            },
        }
    }

    /// "Delete this message?": y deletes it, any other key doesn't.
    fn answer_delete(&mut self, key: KeyEvent, api: &Api) -> bool {
        let Some(picking) = self.picking.as_mut().filter(|p| p.confirm_delete) else {
            return false;
        };
        picking.confirm_delete = false;
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if plain && matches!(key.code, KeyCode::Char('y' | 'Y')) {
            let message_id = picking.message_id.clone();
            self.close_picking();
            if let Some(open) = &self.open {
                api.send(Command::Delete {
                    chat_id: open.id.clone(),
                    message_id,
                });
            }
        }
        true
    }

    fn compose_action(&mut self, action: Action, api: &Api) {
        match action {
            // Esc cancels an edit or a reply before it leaves.
            Action::ComposeBack if self.writing.editing.is_some() => self.cancel_edit(),
            Action::ComposeBack if self.writing.reply.is_some() => self.writing.reply = None,
            Action::ComposeBack => self.focus = self.left_pane(),
            Action::ComposeToMessages => self.focus = Focus::Messages,
            Action::Newline => {
                self.compose.insert_newline();
                self.update_mention();
            }
            Action::Send => self.send(api),
            Action::ScrollUp => self.scroll(Action::PageUp, api),
            Action::ScrollDown => self.scroll(Action::PageDown, api),
            Action::PasteImage => self.paste_image(),
            _ => {}
        }
    }

    /// A key the compose box takes as it is. In an empty box, Backspace
    /// takes the last image away and Up edits your last message.
    fn compose_typing(&mut self, key: KeyEvent) {
        if key.modifiers.is_empty() && self.compose.is_empty() {
            match key.code {
                KeyCode::Backspace if !self.writing.pictures.is_empty() => {
                    self.writing.pictures.pop();
                    return;
                }
                KeyCode::Up if self.writing.is_empty() => {
                    let newest = self
                        .open
                        .as_ref()
                        .and_then(|o| o.messages.iter().rev().find(|m| m.can_edit))
                        .map(|m| m.row.id.clone());
                    if let Some(id) = newest {
                        self.start_editing(&id);
                        return;
                    }
                }
                _ => {}
            }
        }
        self.compose.input(key);
        self.update_mention();
    }

    /// The list of people for `@` takes ↑↓ to choose, Tab or Enter to
    /// write the name, and Esc to go away.
    fn mention_key(&mut self, key: KeyEvent) -> bool {
        let Some(mention) = &mut self.mention else {
            return false;
        };
        if !key.modifiers.is_empty() {
            return false;
        }
        match key.code {
            KeyCode::Up => mention.selected = mention.selected.saturating_sub(1),
            KeyCode::Down => {
                mention.selected = (mention.selected + 1).min(mention.people.len() - 1)
            }
            KeyCode::Tab | KeyCode::Enter => self.insert_mention(),
            KeyCode::Esc => {
                self.mention_hidden = Some(mention.at);
                self.mention = None;
            }
            _ => return false,
        }
        true
    }

    /// The `@name` before the cursor: where its `@` is, and what follows.
    /// The `@` starts a word (so an email address isn't one), and the
    /// name so far is one word.
    fn mention_query(&self) -> Option<((usize, usize), String)> {
        let ratatui_textarea::DataCursor(row, col) = self.compose.cursor();
        let line: Vec<char> = self.compose.lines().get(row)?.chars().collect();
        let before = &line[..col.min(line.len())];
        let at = before.iter().rposition(|c| *c == '@')?;
        if at > 0 && !matches!(before[at - 1], ' ' | '\t' | '(' | '[' | '"' | '\'') {
            return None;
        }
        let query: String = before[at + 1..].iter().collect();
        if !query
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '\'' | '.'))
        {
            return None;
        }
        Some(((row, at), query))
    }

    /// Show the members whose names match the `@name` being typed.
    fn update_mention(&mut self) {
        let Some((at, query)) = self.mention_query() else {
            self.mention = None;
            self.mention_hidden = None;
            return;
        };
        if self.mention_hidden == Some(at) {
            self.mention = None;
            return;
        }
        self.mention_hidden = None;
        let members = self.open.as_ref().map_or(&[][..], |o| &o.members);
        let people = mention_matches(members, &query);
        if people.is_empty() {
            self.mention = None;
            return;
        }
        let selected = match &self.mention {
            Some(m) if m.at == at && m.query == query => m.selected.min(people.len() - 1),
            _ => 0,
        };
        self.mention = Some(Mentioning {
            at,
            query,
            people,
            selected,
        });
    }

    /// Write `@Full Name ` in place of the `@name` typed.
    fn insert_mention(&mut self) {
        let Some(mention) = self.mention.take() else {
            return;
        };
        let Some(person) = mention.people.get(mention.selected).cloned() else {
            return;
        };
        for _ in 0..=mention.query.chars().count() {
            self.compose.delete_char();
        }
        self.compose.insert_str(format!("@{} ", person.name));
        if !self
            .writing
            .mentions
            .iter()
            .any(|p| p.user_id == person.user_id)
        {
            self.writing.mentions.push(person);
        }
    }

    /// Read an image from the clipboard, off this thread; it comes back
    /// to [`Ui::on_pasted`].
    fn paste_image(&mut self) {
        let Some(open) = &self.open else { return };
        if self.writing.editing.is_some() {
            self.error = Some("An edit can't add images. Send them in a new message.".into());
            return;
        }
        let Some(done) = self.clipboard.clone() else {
            return;
        };
        let chat_id = open.id.clone();
        self.notice = Some("Reading the clipboard…".into());
        tokio::spawn(async move {
            let _ = done.send((chat_id, clipboard::image().await));
        });
    }

    /// Edit one of your messages in the compose box. What was there waits
    /// until the edit is sent or cancelled.
    fn start_editing(&mut self, message_id: &str) {
        let Some(m) = self
            .open
            .as_ref()
            .and_then(|o| o.messages.iter().find(|m| m.row.id == message_id))
        else {
            return;
        };
        if !m.can_edit {
            if m.mine && m.row.deleted_at.is_none() {
                self.error =
                    Some("comrade can't edit a message with images: they'd be lost.".into());
            }
            return;
        }
        if self
            .writing
            .editing
            .as_ref()
            .is_some_and(|e| e.message_id == message_id)
        {
            self.focus = Focus::Compose;
            return;
        }
        let draft = edit_draft(&m.row);
        let before = self.take_compose();
        self.compose = compose_box(draft.text.lines().map(str::to_owned).collect());
        self.writing = Writing {
            mentions: draft.mentions,
            editing: Some(Editing {
                message_id: message_id.to_owned(),
                before: Box::new(before),
            }),
            ..Writing::default()
        };
        self.focus = Focus::Compose;
    }

    /// Put back what the compose box held before the edit.
    fn cancel_edit(&mut self) {
        let Some(editing) = self.writing.editing.take() else {
            return;
        };
        let Saved { lines, writing } = *editing.before;
        self.compose = compose_box(lines);
        self.writing = writing;
        self.mention = None;
    }

    /// Reply to a message: it's quoted above what you write.
    fn start_reply(&mut self, message_id: &str) {
        let Some(m) = self
            .open
            .as_ref()
            .and_then(|o| o.messages.iter().find(|m| m.row.id == message_id))
        else {
            return;
        };
        if self.writing.editing.is_some() {
            self.error = Some("You're editing a message: send the edit or cancel it first.".into());
            return;
        }
        let text = html::to_text(&m.row.body_html);
        let mut preview = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if preview.is_empty() && !m.row.attachments.is_empty() {
            preview = "File".into();
        }
        self.writing.reply = Some(Quoted {
            message_id: Some(message_id.to_owned()),
            sender: m.row.sender.name().map(str::to_owned),
            mine: m.mine,
            preview,
        });
        self.focus = Focus::Compose;
    }

    /// Take what's in the compose box, leaving it empty.
    fn take_compose(&mut self) -> Saved {
        let lines = if self.compose.is_empty() {
            Vec::new()
        } else {
            self.compose.lines().to_vec()
        };
        self.compose = compose_box(Vec::new());
        self.mention = None;
        Saved {
            lines,
            writing: std::mem::take(&mut self.writing),
        }
    }

    /// Actions that mean the same in the chat list and the messages.
    fn pane_action(&mut self, action: Action, api: &Api) -> bool {
        match action {
            Action::Search => {
                if self.new_chat.take().is_some() {
                    api.send(Command::FindPeople {
                        query: String::new(),
                    });
                }
                self.search.get_or_insert_default();
                self.focus = Focus::Search;
            }
            Action::Write => {
                if self.open.is_some() {
                    self.focus = Focus::Compose;
                }
                self.mark_read_if_looking(api);
            }
            Action::OpenLink => {
                if let Some(open) = &self.open {
                    self.links = Some(Links::new(link_items(&open.messages), self.focus));
                    self.focus = Focus::Links;
                }
            }
            Action::NewChat => {
                self.new_chat = Some(NewChat::default());
                self.focus = Focus::People;
            }
            Action::Status => {
                self.statuses = Some(Statuses::new(self.presence.as_ref(), self.focus));
                self.focus = Focus::Status;
            }
            _ => return false,
        }
        true
    }

    /// The list of statuses: choose one, or sign in again.
    fn statuses_action(&mut self, action: Action, api: &Api) {
        let Some(statuses) = &mut self.statuses else {
            return;
        };
        let count = statuses.items.len();
        let current = statuses.list.selected().unwrap_or(0);
        match action {
            Action::LinkUp => statuses.list.select(Some(current.saturating_sub(1))),
            Action::LinkDown => statuses.list.select(Some((current + 1).min(count - 1))),
            Action::Follow => {
                let Some(&item) = statuses.items.get(current) else {
                    return;
                };
                self.close_statuses();
                match item {
                    StatusItem::Automatic => api.send(Command::SetStatus(None)),
                    StatusItem::Status(status) => api.send(Command::SetStatus(Some(status))),
                    StatusItem::SignIn => {
                        self.notice = Some("Signing in…".into());
                        api.send(Command::SignIn);
                    }
                }
            }
            Action::CloseLinks => self.close_statuses(),
            _ => {}
        }
    }

    fn close_statuses(&mut self) {
        if let Some(statuses) = self.statuses.take() {
            self.focus = statuses.back;
        }
    }

    /// The people picker for a new chat.
    fn people_action(&mut self, action: Action, api: &Api) {
        let Some(new_chat) = &mut self.new_chat else {
            return;
        };
        let count = new_chat.people.len();
        let current = new_chat.list.selected().unwrap_or(0);
        match action {
            Action::ResultUp => new_chat.list.select(Some(current.saturating_sub(1))),
            Action::ResultDown if count > 0 => {
                new_chat.list.select(Some((current + 1).min(count - 1)))
            }
            // Tab: add the one chosen, and look for the next.
            Action::SearchToMessages => {
                let Some(person) = new_chat
                    .list
                    .selected()
                    .and_then(|i| new_chat.people.get(i))
                else {
                    return;
                };
                if !new_chat.to.iter().any(|p| p.user_id == person.user_id) {
                    new_chat.to.push(person.clone());
                }
                new_chat.query.clear();
                self.people_changed(api);
            }
            Action::Show => {
                let people = new_chat.people();
                if people.is_empty() || new_chat.starting {
                    return;
                }
                new_chat.starting = true;
                api.send(Command::StartChat {
                    people,
                    topic: None,
                });
            }
            Action::CloseSearch => {
                self.new_chat = None;
                self.focus = self.left_pane();
                api.send(Command::FindPeople {
                    query: String::new(),
                });
            }
            _ => {}
        }
    }

    /// Typing a name; Backspace with none takes the last person added
    /// away.
    fn people_typing(&mut self, key: KeyEvent, api: &Api) {
        let Some(new_chat) = &mut self.new_chat else {
            return;
        };
        if key.code == KeyCode::Backspace && new_chat.query.is_empty() {
            new_chat.to.pop();
            return;
        }
        if edit_query(&mut new_chat.query, key) {
            self.people_changed(api);
        }
    }

    /// Look for people again; they come back as events.
    fn people_changed(&mut self, api: &Api) {
        let Some(new_chat) = &mut self.new_chat else {
            return;
        };
        new_chat.people.clear();
        new_chat.list.select(None);
        new_chat.complete = false;
        new_chat.error = None;
        // An empty one stops the search.
        api.send(Command::FindPeople {
            query: new_chat.query.clone(),
        });
    }

    fn links_action(&mut self, action: Action, api: &Api) {
        let Some(links) = &mut self.links else {
            return;
        };
        let count = links.items.len();
        let current = links.list.selected().unwrap_or(0);
        match action {
            Action::LinkUp => links.list.select(Some(current.saturating_sub(1))),
            Action::LinkDown if count > 0 => links.list.select(Some((current + 1).min(count - 1))),
            Action::Follow => {
                let Some(item) = links.list.selected().and_then(|i| links.items.get(i)) else {
                    return;
                };
                api.send(Command::Open {
                    url: item.url.clone(),
                });
                self.opening = Some((item.url.clone(), item.label.clone()));
                self.close_links();
            }
            Action::CloseLinks => self.close_links(),
            _ => {}
        }
    }

    /// Pick a message to react to: this one, or the newest you can see.
    fn start_picking(&mut self, message_id: Option<String>) {
        let Some(open) = &self.open else { return };
        let can = |id: &str| open.messages.iter().any(|m| m.row.id == id && pickable(m));
        let id = match message_id {
            Some(id) => Some(id).filter(|id| can(id)),
            None => {
                // The last message starting on screen, else the newest.
                let bottom = self.areas.message_lines.and_then(|l| l.last_line());
                let rendered = open.rendered.as_ref();
                let on_screen = rendered.zip(bottom).and_then(|(rendered, bottom)| {
                    rendered
                        .starts()
                        .iter()
                        .rev()
                        .filter(|(_, first)| *first <= bottom)
                        .map(|(id, _)| id.clone())
                        .find(|id| can(id))
                });
                on_screen.or_else(|| {
                    let newest = open.messages.iter().rev().find(|m| pickable(m));
                    newest.map(|m| m.row.id.clone())
                })
            }
        };
        let Some(message_id) = id else { return };
        let back = match &self.picking {
            Some(picking) => picking.back,
            None => self.focus,
        };
        self.picking = Some(Picking {
            message_id,
            confirm_delete: false,
            back,
        });
        self.focus = Focus::React;
    }

    fn pick_action(&mut self, action: Action, api: &Api) {
        let (Some(open), Some(picking)) = (&self.open, &mut self.picking) else {
            return;
        };
        let id = picking.message_id.clone();
        let Some(m) = open.messages.iter().find(|m| m.row.id == id) else {
            return;
        };
        let deleted = m.row.deleted_at.is_some();
        match action {
            Action::CloseReact => self.close_picking(),
            Action::PickReply if !deleted => {
                self.close_picking();
                self.start_reply(&id);
            }
            Action::PickEdit if m.can_edit => {
                self.close_picking();
                self.start_editing(&id);
            }
            Action::PickEdit => self.start_editing(&id),
            Action::PickDelete if m.mine && deleted => {
                let chat_id = open.id.clone();
                self.close_picking();
                api.send(Command::Undelete {
                    chat_id,
                    message_id: id,
                });
            }
            Action::PickDelete if m.can_delete => picking.confirm_delete = true,
            Action::PickOlder | Action::PickNewer => {
                let pickable: Vec<&str> = open
                    .messages
                    .iter()
                    .filter(|m| pickable(m))
                    .map(|m| m.row.id.as_str())
                    .collect();
                let at = pickable.iter().position(|p| *p == id);
                let to = match (action, at) {
                    (Action::PickOlder, Some(at)) => at.checked_sub(1),
                    (_, Some(at)) => Some(at + 1),
                    _ => None,
                };
                if let Some(id) = to.and_then(|to| pickable.get(to)) {
                    picking.message_id = (*id).to_owned();
                }
            }
            _ => {}
        }
    }

    /// React to the picked message with the `index`th quick reaction, or
    /// take it away if you had.
    fn react_with(&mut self, index: usize, api: &Api) {
        let (Some(open), Some(picking)) = (&self.open, &self.picking) else {
            return;
        };
        let Some(&(emoji, _)) = QUICK_REACTIONS.get(index) else {
            return;
        };
        let Some(m) = open
            .messages
            .iter()
            .find(|m| m.row.id == picking.message_id)
        else {
            return;
        };
        if !reactable(m) {
            return;
        }
        let mine = m.reactions.iter().any(|r| r.mine && r.emoji == emoji);
        let message_id = picking.message_id.clone();
        self.close_picking();
        self.react(message_id, emoji.to_owned(), !mine, api);
    }

    /// Add your reaction to a message in the open chat, or take it away.
    fn react(&mut self, message_id: String, emoji: String, on: bool, api: &Api) {
        let Some(open) = &self.open else { return };
        api.send(Command::React {
            chat_id: open.id.clone(),
            message_id,
            emoji,
            on,
        });
    }

    fn close_picking(&mut self) {
        if let Some(picking) = self.picking.take() {
            self.focus = picking.back;
        }
    }

    fn close_links(&mut self) {
        if let Some(links) = self.links.take() {
            self.focus = links.back;
        }
    }

    fn chat_list_action(&mut self, action: Action, api: &Api) {
        if self.pane_action(action, api) {
            return;
        }
        let count = self.chats.len();
        if count == 0 {
            return;
        }
        let current = self.list.selected().unwrap_or(0);
        // Each chat takes two rows.
        let page = (self.page_height / 2).max(1);
        let half = (page / 2).max(1);
        let target = match action {
            Action::Up => current.saturating_sub(1),
            Action::Down => current + 1,
            Action::PageUp => current.saturating_sub(page),
            Action::HalfPageUp => current.saturating_sub(half),
            Action::PageDown => current + page,
            Action::HalfPageDown => current + half,
            Action::Top => 0,
            Action::Bottom => count - 1,
            Action::Open => {
                self.open_selected(api);
                return;
            }
            Action::MarkUnread => {
                // Toggle, as in Teams' "Mark as read" / "Mark as unread".
                if let Some(chat) = self.chats.get(current) {
                    let chat_id = chat.id.clone();
                    api.send(if chat.is_unread() {
                        Command::MarkRead { chat_id }
                    } else {
                        Command::MarkUnread { chat_id }
                    });
                }
                return;
            }
            _ => return,
        };
        self.list.select(Some(target.min(count - 1)));
    }

    fn messages_action(&mut self, action: Action, api: &Api) {
        if self.pane_action(action, api) {
            return;
        }
        match action {
            Action::Back => self.focus = self.left_pane(),
            Action::Open if self.open.is_some() => self.focus = Focus::Compose,
            Action::React => self.start_picking(None),
            // Mark unread and step away, or looking at the chat would
            // mark it read again.
            Action::MarkUnread => {
                if let Some(open) = &self.open {
                    api.send(Command::MarkUnread {
                        chat_id: open.id.clone(),
                    });
                    self.focus = self.left_pane();
                }
            }
            _ => self.scroll(action, api),
        }
    }

    /// Scroll the open chat's messages.
    fn scroll(&mut self, action: Action, api: &Api) {
        let page = self.page_height.saturating_sub(2).max(1);
        let half = (self.page_height / 2).max(1);
        let Some(open) = &mut self.open else { return };
        let up = matches!(
            action,
            Action::Up | Action::PageUp | Action::HalfPageUp | Action::Top
        );
        if up && !open.loading_older {
            // Scrolling up again retries a failed "load older".
            open.older_requested = false;
        }
        match action {
            Action::Up => open.scroll += 1,
            Action::Down => open.scroll = open.scroll.saturating_sub(1),
            Action::PageUp => open.scroll += page,
            Action::HalfPageUp => open.scroll += half,
            Action::PageDown => open.scroll = open.scroll.saturating_sub(page),
            Action::HalfPageDown => open.scroll = open.scroll.saturating_sub(half),
            Action::Top => open.scroll = usize::MAX,
            Action::Bottom => open.scroll = 0,
            _ => return,
        }
        self.mark_read_if_looking(api);
    }

    fn open_selected(&mut self, api: &Api) {
        let Some(id) = self.selected_id() else { return };
        self.open_chat(id, None, api);
        self.focus = Focus::Compose;
        self.mark_read_if_looking(api);
    }

    /// Show a chat, or a message in it.
    fn open_chat(&mut self, id: String, message: Option<String>, api: &Api) {
        let switching = self.open.as_ref().is_none_or(|o| o.id != id);
        if switching {
            self.picking = None;
            // Keep what you were writing in the chat you leave.
            if let Some(old) = self.open.as_ref().map(|o| o.id.clone()) {
                let saved = self.take_compose();
                if !saved.is_empty() {
                    self.drafts.insert(old, saved);
                }
            }
            let Saved { lines, writing } = self.drafts.remove(&id).unwrap_or_default();
            self.compose = compose_box(lines);
            self.writing = writing;
            self.mention = None;
        }
        if !switching
            && message.is_none()
            && let Some(open) = &mut self.open
        {
            // Back from a search hit to the chat itself: newest messages.
            if open.highlight.take().is_some() {
                open.jump_to = None;
                open.scroll = 0;
            }
        }
        if switching || message.is_some() {
            let mut open = OpenChat::new(id.clone());
            open.jump_to = message.clone();
            open.highlight = message.clone();
            self.open = Some(open);
            api.send(match message {
                Some(message_id) => Command::ShowMessage {
                    chat_id: id.clone(),
                    message_id,
                },
                None => Command::OpenChat {
                    chat_id: id.clone(),
                },
            });
        }
        if let Some(index) = self.chats.iter().position(|c| c.id == id) {
            self.list.select(Some(index));
        }
    }

    /// Where Esc goes from the right side: the people picker or the
    /// search results if open.
    fn left_pane(&self) -> Focus {
        if self.new_chat.is_some() {
            Focus::People
        } else if self.search.is_some() {
            Focus::Search
        } else {
            Focus::Chats
        }
    }

    fn search_action(&mut self, action: Action, api: &Api) {
        let Some(search) = &mut self.search else {
            return;
        };
        let count = search.results.len();
        let current = search.list.selected().unwrap_or(0);
        match action {
            Action::CloseSearch => {
                self.search = None;
                self.focus = Focus::Chats;
            }
            Action::Show => {
                let Some(hit) = search.list.selected().and_then(|i| search.results.get(i)) else {
                    return;
                };
                let (chat_id, message_id) = (hit.hit.chat_id.clone(), hit.hit.message_id.clone());
                self.open_chat(chat_id, Some(message_id), api);
                self.focus = Focus::Messages;
            }
            Action::SearchToMessages if self.open.is_some() => self.focus = Focus::Messages,
            Action::ResultUp => search.list.select(Some(current.saturating_sub(1))),
            Action::ResultDown if count > 0 => {
                search.list.select(Some((current + 1).min(count - 1)))
            }
            _ => {}
        }
    }

    fn search_typing(&mut self, key: KeyEvent, api: &Api) {
        let Some(search) = &mut self.search else {
            return;
        };
        if edit_query(&mut search.query, key) {
            self.search_changed(api);
        }
    }

    /// Search again for the new query; results come back as an event.
    fn search_changed(&mut self, api: &Api) {
        let Some(search) = &mut self.search else {
            return;
        };
        if search.query.trim().is_empty() {
            search.results.clear();
            search.list.select(None);
        } else {
            api.send(Command::Search {
                query: search.query.clone(),
            });
        }
    }

    /// Send what's in the compose box, or save the edit.
    fn send(&mut self, api: &Api) {
        let Some(open) = &mut self.open else { return };
        let text = self.compose.lines().join("\n");
        let text = text.trim_end().trim_start_matches('\n').to_owned();
        let editing = self.writing.editing.is_some();
        // Images can go alone; an edit needs text.
        if text.trim().is_empty() && (editing || self.writing.pictures.is_empty()) {
            return;
        }
        self.last_local_id += 1;
        let local_id = self.last_local_id;
        let chat_id = open.id.clone();
        let mut writing = std::mem::take(&mut self.writing);
        writing.mentions = writing.mentioned(&text);
        let mentions = writing.mentions.clone();
        let next = match &mut writing.editing {
            Some(editing) => {
                api.send(Command::Edit {
                    chat_id: chat_id.clone(),
                    message_id: editing.message_id.clone(),
                    text: text.clone(),
                    local_id,
                    mentions,
                });
                std::mem::take(&mut *editing.before)
            }
            None => {
                api.send(Command::Send {
                    chat_id: chat_id.clone(),
                    text: text.clone(),
                    local_id,
                    quote: writing.reply.as_ref().and_then(|q| q.message_id.clone()),
                    mentions,
                    pictures: writing.pictures.clone(),
                });
                Saved::default()
            }
        };
        self.pending.push(Pending {
            local_id,
            chat_id,
            text,
            writing,
        });
        self.compose = compose_box(next.lines);
        self.writing = next.writing;
        self.mention = None;
        open.scroll = 0;
    }

    /// Put a message that failed to send back where it was written, above
    /// anything written since; an edit takes the box again, and what's
    /// there waits.
    fn restore_unsent(&mut self, chat_id: &str, text: &str, failed: Writing) {
        if self.open.as_ref().is_some_and(|o| o.id == chat_id) {
            let Saved { lines, writing } = self.take_compose().put_back(text, failed);
            self.compose = compose_box(lines);
            self.writing = writing;
        } else {
            let draft = self.drafts.remove(chat_id).unwrap_or_default();
            self.drafts
                .insert(chat_id.to_owned(), draft.put_back(text, failed));
        }
    }

    /// The chat on screen while you're in its pane and the window has
    /// focus.
    fn looking_at(&self) -> Option<&str> {
        if matches!(self.focus, Focus::Chats | Focus::Search | Focus::People)
            || !self.window_focused
        {
            return None;
        }
        self.open.as_ref().map(|o| o.id.as_str())
    }

    /// Mark the open chat read in Teams once you're looking at its newest
    /// messages, and close its desktop notification.
    fn mark_read_if_looking(&mut self, api: &Api) {
        let Some(id) = self.looking_at().map(str::to_owned) else {
            return;
        };
        if self.notified.remove(&id)
            && let Some(notifier) = self.notifier.clone()
        {
            tokio::spawn(async move { notifier.close(&id).await });
        }
        let Some(open) = &mut self.open else { return };
        let unread = self
            .chats
            .iter()
            .find(|c| c.id == open.id)
            .is_some_and(|c| c.unread > 0 || c.unread_more);
        if unread && open.scroll == 0 && !open.mark_read_sent {
            open.mark_read_sent = true;
            api.send(Command::MarkRead {
                chat_id: open.id.clone(),
            });
        }
    }

    /// Ask for older messages when the draw reached the top.
    fn after_draw(&mut self, api: &Api) {
        if let Some(images) = &mut self.images {
            images.after_draw(api);
        }
        let Some(open) = &mut self.open else { return };
        if open.wants_older && !open.older_requested && !open.at_start && !open.loading_older {
            open.older_requested = true;
            api.send(Command::LoadOlder {
                chat_id: open.id.clone(),
            });
        }
        open.wants_older = false;
    }

    /// "(3) comrade" while three chats have unread messages.
    fn window_title(&self) -> String {
        match self.chats.iter().filter(|c| c.is_unread()).count() {
            0 => "comrade".to_owned(),
            n => format!("({n}) comrade"),
        }
    }

    fn selected_id(&self) -> Option<String> {
        self.list
            .selected()
            .and_then(|i| self.chats.get(i))
            .map(|c| c.id.clone())
    }

    pub fn open_title(&self) -> Option<&str> {
        let open = self.open.as_ref()?;
        self.chats
            .iter()
            .find(|c| c.id == open.id)
            .map(|c| c.title.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use comrade_core::auth::{Auth, Endpoints, SecretStore};
    use comrade_core::graph::models::ChatType;
    use comrade_core::graph::{Graph, Urls};

    use super::*;

    /// A core whose Graph is unreachable: enough to accept commands.
    fn offline_api(dir: &tempfile::TempDir) -> Api {
        let http = comrade_core::http_client().unwrap();
        let auth = Arc::new(Auth::new(
            http.clone(),
            Endpoints::under("http://127.0.0.1:9"),
            "client",
            SecretStore::file_only(&dir.path().join("token")),
        ));
        let graph = Graph::with_urls(http, auth, Urls::new("http://127.0.0.1:9/v1.0"));
        let (api, _events) = Api::start(
            graph,
            Store::open_in_memory().unwrap(),
            ApiOptions {
                user_id: "me".into(),
                push: None,
                images_dir: dir.path().join("images"),
                presence: false,
            },
        );
        api
    }

    fn chat(id: &str) -> ChatSummary {
        ChatSummary {
            id: id.into(),
            chat_type: ChatType::OneOnOne,
            title: id.into(),
            last_message_at: None,
            unread: 0,
            unread_more: false,
            mentioned: false,
            preview: None,
        }
    }

    #[test]
    fn window_title_counts_unread_chats() {
        let mut ui = Ui::new();
        ui.chats = vec![chat("a"), chat("b"), chat("c")];
        assert_eq!(ui.window_title(), "comrade");
        ui.chats[0].unread = 4;
        ui.chats[2].unread_more = true;
        assert_eq!(ui.window_title(), "(2) comrade");
    }

    fn open(ui: &mut Ui, api: &Api, index: usize) {
        ui.list.select(Some(index));
        ui.open_selected(api);
    }

    #[tokio::test]
    async fn drafts_stay_with_their_chat_and_failed_sends_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let mut ui = Ui::new();
        ui.chats = vec![chat("a"), chat("b")];

        open(&mut ui, &api, 0);
        assert_eq!(
            ui.focus,
            Focus::Compose,
            "opening a chat goes to the compose box"
        );
        ui.compose.insert_str("half a thought");

        open(&mut ui, &api, 1);
        assert!(ui.compose.is_empty(), "b has no draft");
        ui.compose.insert_str("\nfirst line\nsecond line\n\n");
        ui.send(&api);
        assert!(ui.compose.is_empty());
        assert_eq!(ui.pending.len(), 1);
        assert_eq!(
            ui.pending[0].text, "first line\nsecond line",
            "blank ends trimmed"
        );

        // Written while it was on its way, then the send fails: the failed
        // text goes back above it.
        ui.compose.insert_str("more");
        ui.on_event(
            Event::Sent {
                local_id: ui.pending[0].local_id,
                chat_id: "b".into(),
                error: Some("Gateway Timeout".into()),
            },
            &api,
        );
        assert!(ui.pending.is_empty());
        assert_eq!(ui.compose.lines(), ["first line", "second line", "more"]);
        assert!(ui.error.as_deref().unwrap().contains("Gateway Timeout"));

        open(&mut ui, &api, 0);
        assert_eq!(ui.compose.lines(), ["half a thought"]);

        // A failure in a chat you've left goes into its draft.
        ui.restore_unsent("b", "again", Writing::default());
        open(&mut ui, &api, 1);
        assert_eq!(
            ui.compose.lines(),
            ["again", "first line", "second line", "more"]
        );

        // Whitespace only: nothing to send.
        ui.compose = compose_box(vec!["  ".into(), String::new()]);
        ui.send(&api);
        assert!(ui.pending.is_empty());
    }

    #[tokio::test]
    async fn search_shows_a_hit_and_esc_goes_back() {
        use comrade_core::api::SearchResult;
        use comrade_core::store::SearchHit;

        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let mut ui = Ui::new();
        ui.chats = vec![chat("a"), chat("b")];
        ui.search = Some(Search::default());
        ui.focus = Focus::Search;
        let key = |code| KeyEvent::from(code);
        for c in "build gx".chars() {
            ui.on_key(key(KeyCode::Char(c)), &api);
        }
        ui.on_key(key(KeyCode::Backspace), &api);
        assert_eq!(ui.search.as_ref().unwrap().query, "build g");

        let result = |chat: &str, id: &str| SearchResult {
            hit: SearchHit {
                chat_id: chat.into(),
                message_id: id.into(),
                created_at: 0,
                from_id: None,
                from_name: None,
                snippet: String::new(),
            },
            chat_title: chat.into(),
            mine: false,
        };
        let results = |query: &str| Event::SearchResults {
            query: query.into(),
            results: vec![result("a", "m1"), result("b", "m2")],
        };
        // Results for an earlier query are dropped.
        ui.on_event(results("build"), &api);
        assert!(ui.search.as_ref().unwrap().results.is_empty());
        ui.on_event(results("build g"), &api);
        assert_eq!(ui.search.as_ref().unwrap().list.selected(), Some(0));

        ui.on_key(key(KeyCode::Down), &api);
        ui.on_key(key(KeyCode::Enter), &api);
        let shown = ui.open.as_ref().unwrap();
        assert_eq!(shown.id, "b");
        assert_eq!(shown.highlight.as_deref(), Some("m2"));
        assert_eq!(shown.jump_to.as_deref(), Some("m2"));
        assert_eq!(ui.focus, Focus::Messages);
        assert_eq!(ui.list.selected(), Some(1), "the chat list follows");

        // Back to the results, then out of search.
        ui.on_key(key(KeyCode::Esc), &api);
        assert_eq!(ui.focus, Focus::Search);
        assert_eq!(ui.search.as_ref().unwrap().list.selected(), Some(1));
        ui.on_key(key(KeyCode::Esc), &api);
        assert_eq!(ui.focus, Focus::Chats);
        assert!(ui.search.is_none());
        assert!(ui.open.is_some(), "the chat stays open");

        // Choosing the chat from the list again shows its newest messages.
        ui.open.as_mut().unwrap().scroll = 40;
        open(&mut ui, &api, 1);
        let shown = ui.open.as_ref().unwrap();
        assert_eq!((shown.highlight.as_deref(), shown.scroll), (None, 0));
    }

    #[tokio::test]
    async fn marking_unread_leaves_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        ui.focus = Focus::Messages;
        // Ctrl+U scrolls.
        ui.on_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &api,
        );
        assert_eq!(ui.focus, Focus::Messages);
        ui.on_key(KeyEvent::from(KeyCode::Char('u')), &api);
        assert_eq!(ui.focus, Focus::Chats);
        assert!(ui.looking_at().is_none(), "so it isn't marked read again");
    }

    /// A message in chat "a", from you or from Robin.
    fn message(id: &str, at: i64, mine: bool, html: &str) -> Message {
        use comrade_core::graph::models::Sender;
        use comrade_core::store::MessageRow;

        Message {
            row: MessageRow {
                chat_id: "a".into(),
                id: id.into(),
                message_type: "message".into(),
                sender: Sender::User {
                    id: Some(if mine { "me" } else { "u1" }.into()),
                    name: Some(if mine { "Me" } else { "Robin Kline" }.into()),
                },
                created_at: at,
                modified_at: at,
                edited_at: None,
                deleted_at: None,
                reply_to_id: None,
                body_html: html.into(),
                body_text: String::new(),
                attachments: Vec::new(),
                event_detail: None,
                mentions: Vec::new(),
                importance: Default::default(),
                reactions: Vec::new(),
            },
            event_text: None,
            mine,
            mentions_you: Vec::new(),
            quote: None,
            reactions: Vec::new(),
            can_edit: mine,
            can_delete: mine,
        }
    }

    #[tokio::test]
    async fn the_mouse_clicks_and_scrolls() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;

        let _ = crate::LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let (api, mut sent) = Api::detached();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut draw = |ui: &mut Ui| {
            terminal.draw(|f| draw::draw(f, ui)).unwrap();
            terminal.backend().buffer().clone()
        };
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let click = |column, row| mouse(MouseEventKind::Down(MouseButton::Left), column, row);
        let release = |column, row| mouse(MouseEventKind::Up(MouseButton::Left), column, row);
        let up = |column, row| mouse(MouseEventKind::ScrollUp, column, row);
        let down = |column, row| mouse(MouseEventKind::ScrollDown, column, row);
        // Where `text` is drawn.
        let find = |buffer: &Buffer, text: &str| {
            (0..buffer.area.height)
                .find_map(|y| {
                    let row: String = (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_owned())
                        .collect();
                    let x = row.find(text)?;
                    Some((row[..x].chars().count() as u16, y))
                })
                .unwrap_or_else(|| panic!("{text:?} isn't drawn"))
        };
        let mut ui = Ui::new();
        ui.chats = vec![chat("a"), chat("b"), chat("c")];
        draw(&mut ui);

        // Each chat takes two rows below the border: b's are 3 and 4.
        ui.on_mouse(click(5, 4), &api);
        assert_eq!(ui.open.as_ref().map(|o| o.id.as_str()), Some("b"));
        assert_eq!(ui.focus, Focus::Compose);
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::OpenChat {
                chat_id: "b".into()
            }
        );
        // The wheel over the list goes through it.
        ui.on_mouse(down(5, 4), &api);
        assert_eq!(ui.list.selected(), Some(2));
        ui.on_mouse(up(5, 4), &api);
        assert_eq!(ui.list.selected(), Some(1));

        let open = ui.open.as_mut().unwrap();
        open.messages = (1..40)
            .map(|i| message(&i.to_string(), i * 1000, false, &format!("<p>line {i}</p>")))
            .collect();
        let pr = "https://github.com/o/r/pull/1";
        let html = format!(r#"<p>See <a href="{pr}">the PR</a></p>"#);
        open.messages.push(message("40", 40_000, false, &html));
        open.version += 1;
        let buffer = draw(&mut ui);
        while sent.try_recv().is_ok() {}

        // A link opens when the button comes up (it could have been a
        // drag), and you stay where you were.
        let (x, y) = find(&buffer, "the PR");
        ui.on_mouse(click(x + 2, y), &api);
        assert!(sent.try_recv().is_err());
        ui.on_mouse(release(x + 2, y), &api);
        assert_eq!(sent.try_recv().unwrap(), Command::Open { url: pr.into() });
        assert_eq!(ui.focus, Focus::Compose);
        // Beside it: nothing opens, and the messages get the focus.
        ui.on_mouse(click(x - 2, y), &api);
        ui.on_mouse(release(x - 2, y), &api);
        assert!(sent.try_recv().is_err());
        assert_eq!(ui.focus, Focus::Messages);

        // The wheel scrolls the messages, three lines a step.
        let (x, y) = find(&buffer, "line 30");
        ui.on_mouse(up(x, y), &api);
        ui.on_mouse(up(x, y), &api);
        assert_eq!(ui.open.as_ref().unwrap().scroll, 6);
        ui.on_mouse(down(x, y), &api);
        assert_eq!(ui.open.as_ref().unwrap().scroll, 3);
        let buffer = draw(&mut ui);
        assert!(find(&buffer, "line 30").1 > y, "drawn lower down");

        let compose = ui.areas.compose.unwrap();
        ui.on_mouse(click(compose.x + 3, compose.y + 1), &api);
        assert_eq!(ui.focus, Focus::Compose);

        // The list of links: a click on one opens it, one beside the list
        // closes it.
        ui.focus = Focus::Messages;
        ui.on_key(KeyEvent::from(KeyCode::Char('o')), &api);
        draw(&mut ui);
        let list = ui.areas.links.unwrap();
        ui.on_mouse(click(list.x + 3, list.y + 1), &api);
        assert_eq!(sent.try_recv().unwrap(), Command::Open { url: pr.into() });
        assert!(ui.links.is_none());
        ui.on_key(KeyEvent::from(KeyCode::Char('o')), &api);
        draw(&mut ui);
        ui.on_mouse(click(1, 1), &api);
        assert_eq!((ui.links.is_none(), ui.focus), (true, Focus::Messages));
        assert!(sent.try_recv().is_err());
        assert_eq!(
            ui.open.as_ref().unwrap().id,
            "b",
            "the click only closed it"
        );
    }

    #[tokio::test]
    async fn dragging_selects_text_to_copy() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;
        use ratatui::style::Modifier;

        let _ = crate::LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let (api, mut sent) = Api::detached();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut draw = |ui: &mut Ui| {
            terminal.draw(|f| draw::draw(f, ui)).unwrap();
            terminal.backend().buffer().clone()
        };
        let mouse = |kind, (column, row): (u16, u16)| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let down = |at| mouse(MouseEventKind::Down(MouseButton::Left), at);
        let drag = |at| mouse(MouseEventKind::Drag(MouseButton::Left), at);
        let release = |at| mouse(MouseEventKind::Up(MouseButton::Left), at);
        let find = |buffer: &Buffer, text: &str| {
            (0..buffer.area.height)
                .find_map(|y| {
                    let row: String = (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_owned())
                        .collect();
                    let x = row.find(text)?;
                    Some((row[..x].chars().count() as u16, y))
                })
                .unwrap_or_else(|| panic!("{text:?} isn't drawn"))
        };
        // What's drawn reversed on row `y`, right of the chat list (30
        // columns wide here).
        let reversed = |buffer: &Buffer, y: u16| -> String {
            (30..buffer.area.width)
                .filter(|&x| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect()
        };

        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        ui.open = Some(OpenChat::new("a".into()));
        ui.focus = Focus::Compose;
        let pr = "https://github.com/o/r/pull/1";
        let open = ui.open.as_mut().unwrap();
        open.messages = vec![
            message("1", 1000, false, "<p>first line<br>second line</p>"),
            message(
                "2",
                2000,
                false,
                &format!(r#"<p>See <a href="{pr}">the PR</a></p>"#),
            ),
        ];
        open.version += 1;
        let buffer = draw(&mut ui);
        while sent.try_recv().is_ok() {}

        // From "line" on the first line to "second": the chat list and the
        // indent stay out.
        let (x, y) = find(&buffer, "first line");
        ui.on_mouse(down((x + 6, y)), &api);
        ui.on_mouse(drag((x + 2, y + 1)), &api);
        ui.on_mouse(drag((x + 5, y + 1)), &api);
        let buffer = draw(&mut ui);
        assert_eq!(reversed(&buffer, y), "line");
        assert_eq!(reversed(&buffer, y + 1), "second");
        ui.on_mouse(release((x + 5, y + 1)), &api);
        assert_eq!(ui.to_copy.take().as_deref(), Some("line\nsecond"));
        assert_eq!(ui.focus, Focus::Compose, "you can go on writing");
        ui.on_copied(Copied::Done);
        assert_eq!(ui.notice.as_deref(), Some("Copied."));

        // It stays on its text when a message arrives, and goes with the
        // next click.
        let open = ui.open.as_mut().unwrap();
        open.messages
            .push(message("3", 3000, false, "<p>newer</p>"));
        open.version += 1;
        let buffer = draw(&mut ui);
        let (_, moved) = find(&buffer, "second line");
        assert_eq!(reversed(&buffer, moved), "second");
        ui.on_mouse(down((x, moved)), &api);
        ui.on_mouse(release((x, moved)), &api);
        assert!(ui.open.as_ref().unwrap().selection.is_none());
        assert_eq!(ui.focus, Focus::Messages, "a click without a drag");

        // A drag from a link selects rather than opens it; past the bottom
        // it takes the last line to its end.
        let buffer = draw(&mut ui);
        let (x, y) = find(&buffer, "the PR");
        ui.on_mouse(down((x, y)), &api);
        ui.on_mouse(drag((x + 1, y)), &api);
        ui.on_mouse(release((x + 1, 23)), &api);
        assert!(sent.try_recv().is_err(), "nothing opened");
        assert_eq!(
            ui.to_copy.take().as_deref(),
            Some("the PR (github.com)\nnewer")
        );
    }

    #[tokio::test]
    async fn react_by_picking_a_message() {
        use comrade_core::api::Reactions;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;

        let _ = crate::LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let (api, mut sent) = Api::detached();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut draw = |ui: &mut Ui| {
            terminal.draw(|f| draw::draw(f, ui)).unwrap();
            terminal.backend().buffer().clone()
        };
        let rows = |buffer: &Buffer| -> Vec<String> {
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol().to_owned())
                        .collect()
                })
                .collect()
        };
        let find = |buffer: &Buffer, text: &str| {
            rows(buffer)
                .iter()
                .enumerate()
                .find_map(|(y, row)| {
                    let x = row.find(text)?;
                    Some((row[..x].chars().count() as u16, y as u16))
                })
                .unwrap_or_else(|| panic!("{text:?} isn't drawn"))
        };
        let key = |c: char| KeyEvent::from(KeyCode::Char(c));
        let picked = |ui: &Ui| ui.picking.as_ref().map(|p| p.message_id.clone());
        let react = |id: &str, emoji: &str, on| Command::React {
            chat_id: "a".into(),
            message_id: id.into(),
            emoji: emoji.into(),
            on,
        };

        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        let chat = ui.open.as_mut().unwrap();
        chat.messages = vec![
            message("1", 1_000, false, "<p>first</p>"),
            message("2", 2_000, true, "<p>second</p>"),
            message("3", 3_000, false, "<p>third</p>"),
        ];
        chat.messages[1].reactions = vec![Reactions {
            emoji: "👍".into(),
            names: vec!["You".into()],
            mine: true,
        }];
        chat.version += 1;
        ui.focus = Focus::Messages;
        draw(&mut ui);
        while sent.try_recv().is_ok() {}

        // e picks the newest message on screen, with the reactions under
        // the messages and a bar beside it.
        ui.on_key(key('e'), &api);
        assert_eq!((ui.focus, picked(&ui)), (Focus::React, Some("3".into())));
        let buffer = draw(&mut ui);
        let shown = rows(&buffer);
        assert!(
            shown.iter().any(|r| r.contains("React  1 👍")),
            "{shown:#?}"
        );
        let third = shown.iter().find(|r| r.contains("third")).unwrap();
        assert!(third.contains('▎'), "{shown:#?}");
        let first = shown.iter().find(|r| r.contains("first")).unwrap();
        assert!(!first.contains('▎'));

        // Older; 1 takes your 👍 away there, and you're back.
        ui.on_key(key('k'), &api);
        ui.on_key(key('k'), &api);
        ui.on_key(key('j'), &api);
        assert_eq!(picked(&ui), Some("2".into()));
        ui.on_key(key('1'), &api);
        assert_eq!(sent.try_recv().unwrap(), react("2", "👍", false));
        assert_eq!((ui.focus, picked(&ui)), (Focus::Messages, None));
        ui.on_key(key('+'), &api);
        ui.on_key(key('2'), &api);
        assert_eq!(sent.try_recv().unwrap(), react("3", "❤️", true));
        // Esc: nothing.
        ui.on_key(key('e'), &api);
        ui.on_key(KeyEvent::from(KeyCode::Esc), &api);
        assert_eq!((ui.focus, picked(&ui)), (Focus::Messages, None));
        assert!(sent.try_recv().is_err());

        // The mouse: right-click a message to pick it, then a reaction.
        let mouse = |kind, (column, row)| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let buffer = draw(&mut ui);
        let right = MouseEventKind::Down(MouseButton::Right);
        let left = MouseEventKind::Down(MouseButton::Left);
        ui.on_mouse(mouse(right, find(&buffer, "first")), &api);
        assert_eq!((ui.focus, picked(&ui)), (Focus::React, Some("1".into())));
        draw(&mut ui);
        let picker = ui.areas.picker.clone().unwrap();
        let x = (picker.area.x..picker.area.right())
            .find(|&x| picker.index_at(Position::new(x, picker.area.y)) == Some(2))
            .unwrap();
        ui.on_mouse(mouse(left, (x, picker.area.y)), &api);
        assert_eq!(sent.try_recv().unwrap(), react("1", "😆", true));
        assert_eq!(ui.focus, Focus::Messages);

        // A click on a reaction under a message: yours goes.
        let buffer = draw(&mut ui);
        let thumb = find(&buffer, "👍");
        ui.on_mouse(mouse(left, thumb), &api);
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), thumb), &api);
        assert_eq!(sent.try_recv().unwrap(), react("2", "👍", false));
    }

    #[tokio::test]
    async fn the_link_list_opens_what_you_pick() {
        use comrade_core::store::AttachmentRow;

        let (api, mut sent) = Api::detached();
        let image = "https://graph.microsoft.com/v1.0/chats/a/messages/2/hostedContents/x/$value";
        let mut newer = message(
            "2",
            2_000,
            true,
            &format!(
                r#"<p><img src="{image}" alt="image"> and <a href="https://github.com/o/r/pull/1">the PR</a> again</p>"#
            ),
        );
        newer.row.attachments = vec![AttachmentRow {
            kind: AttachmentKind::File,
            name: Some("report.pdf".into()),
            url: Some("https://contoso.sharepoint.com/r/report.pdf".into()),
            quote: None,
        }];
        let older = message(
            "1",
            1_000,
            false,
            r#"<p>See <a href="https://github.com/o/r/pull/1">the PR</a>, https://example.com/x and <a href="javascript:alert(1)">this</a></p>"#,
        );

        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        ui.open.as_mut().unwrap().messages = vec![older, newer];
        ui.focus = Focus::Messages;
        while sent.try_recv().is_ok() {}

        ui.on_key(KeyEvent::from(KeyCode::Char('o')), &api);
        assert_eq!(ui.focus, Focus::Links);
        let items: Vec<(LinkKind, &str, &str, &str)> = ui
            .links
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|i| (i.kind, i.label.as_str(), i.detail.as_str(), i.from.as_str()))
            .collect();
        assert_eq!(
            items,
            [
                (LinkKind::Image, "Image", "image", "You"),
                (LinkKind::Link, "the PR", "github.com", "You"),
                (LinkKind::File, "report.pdf", "file", "You"),
                (
                    LinkKind::Link,
                    "https://example.com/x",
                    "example.com",
                    "Robin Kline"
                ),
            ],
            "newest first, each address once, no javascript:"
        );

        // q closes the list (it doesn't quit), and o opens it again.
        ui.on_key(KeyEvent::from(KeyCode::Char('q')), &api);
        assert_eq!(
            (ui.focus, ui.links.is_none(), ui.quit),
            (Focus::Messages, true, false)
        );
        ui.on_key(KeyEvent::from(KeyCode::Char('o')), &api);

        ui.on_key(KeyEvent::from(KeyCode::Char('j')), &api);
        ui.on_key(KeyEvent::from(KeyCode::Char('j')), &api);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        let file = "https://contoso.sharepoint.com/r/report.pdf";
        assert_eq!(sent.try_recv().unwrap(), Command::Open { url: file.into() });
        assert_eq!((ui.focus, ui.links.is_none()), (Focus::Messages, true));
        assert_eq!(ui.opening, Some((file.into(), "report.pdf".into())));

        ui.on_event(
            Event::Opened {
                url: file.into(),
                error: Some("no browser".into()),
            },
            &api,
        );
        assert_eq!(ui.opening, None);
        assert_eq!(
            ui.error.as_deref(),
            Some("Couldn't open report.pdf: no browser")
        );

        // The image goes to the core as written, which downloads it.
        ui.on_key(KeyEvent::from(KeyCode::Char('o')), &api);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::Open { url: image.into() }
        );
    }

    #[tokio::test]
    async fn typing_q_in_the_compose_box_doesnt_quit() {
        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        for c in "quit".chars() {
            ui.on_key(KeyEvent::from(KeyCode::Char(c)), &api);
        }
        assert!(!ui.quit);
        assert_eq!(ui.compose.lines(), ["quit"]);
        ui.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), &api);
        ui.on_key(KeyEvent::from(KeyCode::Char('!')), &api);
        assert_eq!(ui.compose.lines(), ["quit", "!"]);
        ui.on_key(KeyEvent::from(KeyCode::Esc), &api);
        assert_eq!(ui.focus, Focus::Chats);
        ui.on_key(KeyEvent::from(KeyCode::Char('q')), &api);
        assert!(ui.quit, "q quits from the chat list");
    }

    #[tokio::test]
    async fn rebound_keys() {
        use comrade_core::config::{KeyBindings, KeyList};
        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let list = |keys: &[&str]| KeyList(keys.iter().map(|k| k.to_string()).collect());
        let mut bindings = KeyBindings::default();
        bindings.main.insert("quit".into(), list(&["ctrl+q"]));
        bindings
            .compose
            .insert("send".into(), list(&["ctrl+enter"]));
        bindings.compose.insert("newline".into(), list(&["enter"]));
        let mut ui = Ui::new();
        ui.keys = Keymap::new(&bindings).unwrap();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);

        for c in "hi".chars() {
            ui.on_key(KeyEvent::from(KeyCode::Char(c)), &api);
        }
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        ui.on_key(KeyEvent::from(KeyCode::Char('x')), &api);
        assert_eq!(ui.compose.lines(), ["hi", "x"], "Enter is a new line now");
        ui.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &api);
        assert_eq!(ui.pending.len(), 1, "Ctrl+Enter sends");
        assert_eq!(ui.pending[0].text, "hi\nx");

        // Ctrl+C no longer quits; Ctrl+Q does, even while typing.
        ui.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &api,
        );
        assert!(!ui.quit);
        ui.on_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &api,
        );
        assert!(ui.quit);
    }

    /// The whole screen as text, a row per line.
    fn screen_of(
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        ui: &mut Ui,
    ) -> String {
        terminal.draw(|f| draw::draw(f, ui)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn terminal() -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let _ = crate::LOCAL_OFFSET.set(time::UtcOffset::UTC);
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap()
    }

    fn person(id: &str, name: &str) -> Person {
        Person {
            user_id: id.into(),
            name: name.into(),
            email: None,
        }
    }

    #[tokio::test]
    async fn reply_edit_and_delete_by_picking() {
        let (api, mut sent) = Api::detached();
        let mut terminal = terminal();
        let key = |c: char| KeyEvent::from(KeyCode::Char(c));
        let code = KeyEvent::from;
        let picked = |ui: &Ui| ui.picking.as_ref().map(|p| p.message_id.clone());

        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        let chat = ui.open.as_mut().unwrap();
        let mut gone = message("3", 3_000, true, "<p>oops</p>");
        gone.row.deleted_at = Some(3_500);
        gone.can_edit = false;
        gone.can_delete = false;
        chat.messages = vec![
            message("1", 1_000, false, "<p>Lunch at noon?</p>"),
            message("2", 2_000, true, "<p>Sounds good</p>"),
            gone,
        ];
        chat.version += 1;
        ui.compose.insert_str("half a thought");
        ui.focus = Focus::Messages;
        screen_of(&mut terminal, &mut ui);
        while sent.try_recv().is_ok() {}

        // Your deleted message: you can only bring it back.
        ui.on_key(key('e'), &api);
        assert_eq!(picked(&ui), Some("3".into()));
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(shown.contains(" d bring back  ↑↓ message"), "{shown}");
        assert!(!shown.contains("React") && !shown.contains("reply"));
        ui.on_key(key('1'), &api);
        assert!(sent.try_recv().is_err(), "no reacting to it");
        // Yours: reply, edit and delete. Robin's: reply.
        ui.on_key(key('k'), &api);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains(" r reply  e edit  d delete  ↑↓ message"),
            "{shown}"
        );
        ui.on_key(key('k'), &api);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains(" r reply  ↑↓ message  Esc cancel"),
            "{shown}"
        );
        ui.on_key(key('e'), &api);
        assert_eq!(ui.focus, Focus::React, "not yours to edit");

        // Delete asks first: n keeps it, y deletes it.
        ui.on_key(key('j'), &api);
        ui.on_key(key('d'), &api);
        assert!(screen_of(&mut terminal, &mut ui).contains("Delete this message? y deletes it"));
        ui.on_key(key('n'), &api);
        assert!(sent.try_recv().is_err());
        assert_eq!((ui.focus, picked(&ui)), (Focus::React, Some("2".into())));
        ui.on_key(key('d'), &api);
        ui.on_key(key('y'), &api);
        let delete = |id: &str| Command::Delete {
            chat_id: "a".into(),
            message_id: id.into(),
        };
        assert_eq!(sent.try_recv().unwrap(), delete("2"));
        assert_eq!(ui.focus, Focus::Messages);
        // …and d brings yours back.
        ui.on_key(key('e'), &api);
        ui.on_key(key('d'), &api);
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::Undelete {
                chat_id: "a".into(),
                message_id: "3".into(),
            }
        );

        // e e: edit. Its text takes the compose box and the draft waits;
        // Esc puts the draft back.
        for c in "eke".chars() {
            ui.on_key(key(c), &api);
        }
        assert_eq!(ui.focus, Focus::Compose);
        assert_eq!(ui.compose.lines(), ["Sounds good"]);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(shown.contains("✎ Editing · Esc cancels"), "{shown}");
        assert!(shown.contains("⏎ save"), "{shown}");
        ui.on_key(code(KeyCode::Esc), &api);
        assert_eq!(ui.compose.lines(), ["half a thought"]);
        assert!(ui.writing.editing.is_none());
        assert_eq!(ui.focus, Focus::Compose, "Esc only cancelled the edit");

        // Saved: the draft is back at once. It fails: the edit comes back,
        // and the draft waits again.
        ui.on_key(code(KeyCode::Tab), &api);
        for c in "eke!".chars() {
            ui.on_key(key(c), &api);
        }
        ui.on_key(code(KeyCode::Enter), &api);
        let Command::Edit {
            message_id,
            text,
            local_id,
            ..
        } = sent.try_recv().unwrap()
        else {
            panic!("not an edit");
        };
        assert_eq!((message_id.as_str(), text.as_str()), ("2", "Sounds good!"));
        assert_eq!(ui.compose.lines(), ["half a thought"]);
        assert!(screen_of(&mut terminal, &mut ui).contains("saving edit… Sounds good!"));
        ui.on_event(
            Event::Sent {
                local_id,
                chat_id: "a".into(),
                error: Some("Forbidden".into()),
            },
            &api,
        );
        assert_eq!(ui.compose.lines(), ["Sounds good!"]);
        assert_eq!(ui.writing.editing.as_ref().unwrap().message_id, "2");
        assert!(
            ui.error
                .as_deref()
                .unwrap()
                .starts_with("Couldn't save the edit: Forbidden")
        );
        ui.on_key(code(KeyCode::Esc), &api);
        assert_eq!(ui.compose.lines(), ["half a thought"]);

        // r: a reply, quoting the message until it's sent.
        ui.on_key(code(KeyCode::Tab), &api);
        for c in "ekkr".chars() {
            ui.on_key(key(c), &api);
        }
        assert_eq!(ui.focus, Focus::Compose);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains("↩ Replying to Robin Kline  Lunch at noon? · Esc cancels"),
            "{shown}"
        );
        ui.on_key(code(KeyCode::Enter), &api);
        let Command::Send { text, quote, .. } = sent.try_recv().unwrap() else {
            panic!("not sent");
        };
        assert_eq!(
            (text.as_str(), quote.as_deref()),
            ("half a thought", Some("1"))
        );
        assert!(ui.writing.reply.is_none() && ui.compose.is_empty());

        // Up in the empty box edits your newest message.
        ui.on_key(code(KeyCode::Up), &api);
        assert_eq!(ui.writing.editing.as_ref().unwrap().message_id, "2");
        assert_eq!(ui.compose.lines(), ["Sounds good"]);
    }

    #[tokio::test]
    async fn mentions_from_the_members() {
        let (api, mut sent) = Api::detached();
        let mut terminal = terminal();
        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        let (robin, megan, kim) = (
            person("u1", "Robin Kline"),
            person("u2", "Megan Bowen"),
            person("u3", "Kim Robinson"),
        );
        ui.on_event(
            Event::Messages(ChatMessages {
                chat_id: "a".into(),
                messages: Vec::new(),
                at_start: true,
                loading_older: false,
                members: vec![robin.clone(), megan.clone(), kim.clone()],
            }),
            &api,
        );
        while sent.try_recv().is_ok() {}
        let typed = |ui: &mut Ui, text: &str| {
            for c in text.chars() {
                ui.on_key(KeyEvent::from(KeyCode::Char(c)), &api);
            }
        };
        let names = |ui: &Ui| -> Vec<String> {
            ui.mention
                .as_ref()
                .map(|m| m.people.iter().map(|p| p.name.clone()).collect())
                .unwrap_or_default()
        };

        // Any word of the name.
        typed(&mut ui, "hi @rob");
        assert_eq!(names(&ui), ["Robin Kline", "Kim Robinson"]);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(shown.contains(" @Robin Kline"), "{shown}");
        assert!(shown.contains("Tab mentions"), "{shown}");
        ui.on_key(KeyEvent::from(KeyCode::Down), &api);
        ui.on_key(KeyEvent::from(KeyCode::Tab), &api);
        assert_eq!(ui.compose.lines(), ["hi @Kim Robinson "]);
        assert!(ui.mention.is_none());
        assert_eq!(ui.focus, Focus::Compose, "Tab wrote the name");

        // An email address isn't a mention.
        typed(&mut ui, "and bob@meg");
        assert!(ui.mention.is_none());
        // Esc hides the list for this @, and stays in the box.
        typed(&mut ui, " @me");
        assert_eq!(names(&ui), ["Megan Bowen"]);
        ui.on_key(KeyEvent::from(KeyCode::Esc), &api);
        assert_eq!((ui.mention.is_none(), ui.focus), (true, Focus::Compose));
        typed(&mut ui, "g");
        assert!(ui.mention.is_none());
        for _ in 0..4 {
            ui.on_key(KeyEvent::from(KeyCode::Backspace), &api);
        }
        // Enter writes the name, and doesn't send.
        typed(&mut ui, "@M");
        assert_eq!(names(&ui), ["Megan Bowen"]);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert_eq!(
            ui.compose.lines(),
            ["hi @Kim Robinson and bob@meg @Megan Bowen "]
        );
        assert!(sent.try_recv().is_err());

        // Only those still named are mentioned.
        ui.compose = compose_box(vec!["hi Kim and @Megan Bowen".into()]);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        let Command::Send { mentions, .. } = sent.try_recv().unwrap() else {
            panic!("not sent");
        };
        assert_eq!(mentions, [megan]);
    }

    #[tokio::test]
    async fn images_go_with_the_message() {
        let (api, mut sent) = Api::detached();
        let mut terminal = terminal();
        let mut ui = Ui::new();
        ui.chats = vec![chat("a"), chat("b")];
        open(&mut ui, &api, 0);
        while sent.try_recv().is_ok() {}
        let picture = Picture {
            bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
            size: Some((1920, 1080)),
        };

        ui.on_pasted("a", Err("The clipboard has no image.".into()));
        assert_eq!(ui.error.as_deref(), Some("The clipboard has no image."));
        ui.on_pasted("a", Ok(picture.clone()));
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains("▣ image 1920×1080, 1 KB · Backspace drops it"),
            "{shown}"
        );
        ui.on_key(KeyEvent::from(KeyCode::Backspace), &api);
        assert!(ui.writing.pictures.is_empty());

        // One for a chat you've left waits there.
        ui.on_pasted("b", Ok(picture.clone()));
        assert!(ui.writing.pictures.is_empty());

        // An image can go without text.
        ui.on_pasted("a", Ok(picture.clone()));
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        let Command::Send { text, pictures, .. } = sent.try_recv().unwrap() else {
            panic!("not sent");
        };
        assert_eq!((text.as_str(), pictures), ("", vec![picture.clone()]));
        assert!(screen_of(&mut terminal, &mut ui).contains("sending… an image"));

        open(&mut ui, &api, 1);
        assert_eq!(ui.writing.pictures, [picture]);
    }

    #[tokio::test]
    async fn starting_a_chat() {
        let (api, mut sent) = Api::detached();
        let mut terminal = terminal();
        let key = |c: char| KeyEvent::from(KeyCode::Char(c));
        let find = |query: &str| Command::FindPeople {
            query: query.into(),
        };
        let found = |query: &str, people: Vec<Person>, complete| Event::People {
            query: query.into(),
            people,
            complete,
            error: None,
        };
        let (robin, megan) = (person("u1", "Robin Kline"), person("u2", "Megan Bowen"));

        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        ui.list.select(Some(0));
        ui.on_key(key('n'), &api);
        assert_eq!(ui.focus, Focus::People);
        assert!(screen_of(&mut terminal, &mut ui).contains("Type a name to find someone."));
        for c in "meg".chars() {
            ui.on_key(key(c), &api);
        }
        for query in ["m", "me", "meg"] {
            assert_eq!(sent.try_recv().unwrap(), find(query));
        }
        assert!(screen_of(&mut terminal, &mut ui).contains("Searching…"));

        // Those comrade knows, then the organization's; old ones are dropped.
        ui.on_event(found("me", vec![robin.clone()], true), &api);
        assert!(ui.new_chat.as_ref().unwrap().people.is_empty());
        ui.on_event(found("meg", vec![megan.clone()], false), &api);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains("Megan Bowen") && shown.contains("Searching…"),
            "{shown}"
        );
        ui.on_event(found("meg", vec![megan.clone()], true), &api);
        assert!(!screen_of(&mut terminal, &mut ui).contains("Searching…"));

        // Tab adds her, and looks for the next.
        ui.on_key(KeyEvent::from(KeyCode::Tab), &api);
        assert_eq!(sent.try_recv().unwrap(), find(""));
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(shown.contains("To: Megan Bowen"), "{shown}");
        ui.on_key(key('r'), &api);
        assert_eq!(sent.try_recv().unwrap(), find("r"));
        ui.on_event(found("r", vec![robin.clone()], true), &api);

        // Enter starts it with both; once.
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        let start = Command::StartChat {
            people: vec![megan.clone(), robin.clone()],
            topic: None,
        };
        assert_eq!(sent.try_recv().unwrap(), start);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert!(sent.try_recv().is_err());
        ui.on_event(Event::ChatStarted(Err("Forbidden".into())), &api);
        assert_eq!(
            ui.error.as_deref(),
            Some("Couldn't start the chat: Forbidden")
        );
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert_eq!(sent.try_recv().unwrap(), start);

        // Started: it opens, to write in.
        ui.on_event(Event::ChatStarted(Ok("new".into())), &api);
        assert!(ui.new_chat.is_none());
        assert_eq!(sent.try_recv().unwrap(), find(""));
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::OpenChat {
                chat_id: "new".into()
            }
        );
        assert_eq!(ui.focus, Focus::Compose);

        // Esc closes it; Backspace with no name typed takes the last
        // person away.
        ui.focus = Focus::Chats;
        ui.on_key(key('n'), &api);
        ui.on_key(key('k'), &api);
        ui.on_event(found("k", vec![robin.clone()], true), &api);
        ui.on_key(KeyEvent::from(KeyCode::Tab), &api);
        ui.on_key(KeyEvent::from(KeyCode::Backspace), &api);
        assert!(ui.new_chat.as_ref().unwrap().to.is_empty());
        ui.on_key(KeyEvent::from(KeyCode::Esc), &api);
        assert_eq!((ui.new_chat.is_none(), ui.focus), (true, Focus::Chats));
    }

    #[tokio::test]
    async fn choosing_a_status() {
        let (api, mut sent) = Api::detached();
        let mut terminal = terminal();
        let key = |c: char| KeyEvent::from(KeyCode::Char(c));
        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        ui.list.select(Some(0));

        ui.on_event(
            Event::Presence(PresenceStatus::Set {
                chosen: None,
                away: false,
            }),
            &api,
        );
        assert!(screen_of(&mut terminal, &mut ui).contains("● Available"));
        ui.on_key(key('S'), &api);
        assert_eq!(ui.focus, Focus::Status);
        let shown = screen_of(&mut terminal, &mut ui);
        assert!(
            shown.contains("Your status") && shown.contains("✓ ◌ Automatic"),
            "{shown}"
        );
        ui.on_key(key('j'), &api);
        ui.on_key(key('j'), &api);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert_eq!(
            sent.try_recv().unwrap(),
            Command::SetStatus(Some(Status::Busy))
        );
        assert_eq!((ui.statuses.is_none(), ui.focus), (true, Focus::Chats));

        // Not allowed yet: signing in again comes first.
        ui.on_event(Event::Presence(PresenceStatus::NeedsSignIn), &api);
        assert!(screen_of(&mut terminal, &mut ui).contains("status: sign in again"));
        ui.on_key(key('S'), &api);
        ui.on_key(KeyEvent::from(KeyCode::Enter), &api);
        assert_eq!(sent.try_recv().unwrap(), Command::SignIn);
        let url = "https://login.example.com/authorize?client_id=x";
        ui.on_event(
            Event::SignInPrompt {
                text: "Sign in in your browser. If it didn't open, open this address:".into(),
                url: url.into(),
            },
            &api,
        );
        assert!(screen_of(&mut terminal, &mut ui).contains(url));
        // Any key hides it, and does nothing else.
        ui.on_key(key('q'), &api);
        assert!(ui.sign_in.is_none() && !ui.quit);
        ui.on_event(Event::SignedIn(Err("cancelled".into())), &api);
        assert_eq!(ui.error.as_deref(), Some("Couldn't sign in: cancelled"));
    }
}
