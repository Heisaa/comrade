//! The chat view: chat list on the left, messages and the compose box on
//! the right, status bar at the bottom. State and keys live here; drawing
//! is in `draw`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use comrade_core::api::{Api, ApiOptions, ChatMessages, Command, Event, Message, SyncStatus};
use comrade_core::notify::DesktopNotifier;
use comrade_core::paths::Paths;
use comrade_core::push::{PushOptions, PushStatus, Tailscale};
use comrade_core::store::{self, ChatSummary, Store};
use comrade_core::{Error, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event as Input, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use futures_util::StreamExt;
use ratatui::style::Style;
use ratatui::widgets::ListState;
use ratatui_textarea::{TextArea, WrapMode};
use tokio::signal::unix::{SignalKind, signal};

use crate::App;
use crate::draw::{self, Rendered};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Chats,
    Messages,
    Compose,
}

pub struct Ui {
    pub chats: Vec<ChatSummary>,
    pub list: ListState,
    pub focus: Focus,
    pub open: Option<OpenChat>,
    pub compose: TextArea<'static>,
    /// Messages on their way to Graph.
    pub pending: Vec<Pending>,
    pub push: Option<PushStatus>,
    pub sync: Option<SyncStatus>,
    pub error: Option<String>,
    /// The terminal window has focus (as far as the terminal reports it).
    pub window_focused: bool,
    /// Rows the message pane showed last time, for paging.
    pub page_height: usize,
    /// Unsent text in chats other than the open one.
    drafts: HashMap<String, Vec<String>>,
    notifier: Option<Arc<DesktopNotifier>>,
    /// Chats with a desktop notification showing.
    notified: HashSet<String>,
    last_local_id: u64,
    quit: bool,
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
    older_requested: bool,
    mark_read_sent: bool,
}

pub struct Pending {
    pub local_id: u64,
    pub chat_id: String,
    pub text: String,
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
            older_requested: false,
            mark_read_sent: false,
        }
    }
}

pub async fn run(app: App, paths: &Paths) -> Result<()> {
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
        },
    );

    let mut terminal = ratatui::try_init()?;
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
    let result = event_loop(&mut terminal, &api, &mut events, notifier).await;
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
) -> Result<()> {
    let mut ui = Ui::new();
    ui.notifier = notifier;
    let mut input = EventStream::new();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    loop {
        terminal.draw(|frame| draw::draw(frame, &mut ui))?;
        ui.after_draw(api);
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
            _ = terminate.recv() => return Ok(()),
            _ = hangup.recv() => return Ok(()),
        }
        if ui.quit {
            return Ok(());
        }
    }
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
            compose: compose_box(Vec::new()),
            pending: Vec::new(),
            push: None,
            sync: None,
            error: None,
            window_focused: true,
            page_height: 20,
            drafts: HashMap::new(),
            notifier: None,
            notified: HashSet::new(),
            last_local_id: 0,
            quit: false,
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
                    open.version += 1;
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
                    self.restore_unsent(&chat_id, &pending.text);
                    self.error = Some(format!(
                        "Couldn't send: {error}. The message is back in its compose box."
                    ));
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
            Event::Push(status) => self.push = Some(status),
            Event::Sync(status) => self.sync = Some(status),
            Event::Error(message) => self.error = Some(message),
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
                self.on_key(key, api, terminal)?
            }
            Input::Paste(text) if self.focus == Focus::Compose => {
                self.compose
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
            }
            Input::FocusGained => {
                self.window_focused = true;
                self.mark_read_if_looking(api);
            }
            Input::FocusLost => self.window_focused = false,
            _ => {}
        }
        Ok(())
    }

    fn on_key(
        &mut self,
        key: KeyEvent,
        api: &Api,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Any key dismisses the last error.
        self.error = None;
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('l') if ctrl => terminal.clear()?,
            KeyCode::Char('r') if ctrl => api.send(Command::Refresh),
            _ if self.focus == Focus::Compose => self.compose_key(key, api),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('r') => api.send(Command::Refresh),
            KeyCode::Tab | KeyCode::BackTab => {
                if self.open.is_some() {
                    self.focus = Focus::Compose;
                }
                self.mark_read_if_looking(api);
            }
            _ => match self.focus {
                Focus::Chats => self.chat_list_key(key, ctrl, api),
                _ => self.messages_key(key, ctrl, api),
            },
        }
        Ok(())
    }

    fn compose_key(&mut self, key: KeyEvent, api: &Api) {
        let newline = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc | KeyCode::BackTab => self.focus = Focus::Chats,
            KeyCode::Tab => self.focus = Focus::Messages,
            KeyCode::Enter if newline => self.compose.insert_newline(),
            KeyCode::Enter => self.send(api),
            KeyCode::PageUp | KeyCode::PageDown => {
                self.messages_key(key, false, api);
                self.focus = Focus::Compose;
            }
            _ => {
                self.compose.input(key);
            }
        }
    }

    fn chat_list_key(&mut self, key: KeyEvent, ctrl: bool, api: &Api) {
        let count = self.chats.len();
        if count == 0 {
            return;
        }
        let current = self.list.selected().unwrap_or(0);
        // Each chat takes two rows.
        let page = (self.page_height / 2).max(1);
        let target = match key.code {
            KeyCode::Up | KeyCode::Char('k') => current.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => current + 1,
            KeyCode::PageUp => current.saturating_sub(page),
            KeyCode::Char('u') if ctrl => current.saturating_sub(page),
            KeyCode::PageDown => current + page,
            KeyCode::Char('d') if ctrl => current + page,
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => count - 1,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                self.open_selected(api);
                return;
            }
            _ => return,
        };
        self.list.select(Some(target.min(count - 1)));
    }

    fn messages_key(&mut self, key: KeyEvent, ctrl: bool, api: &Api) {
        let page = self.page_height.saturating_sub(2).max(1);
        let half = (self.page_height / 2).max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                self.focus = Focus::Chats;
                return;
            }
            KeyCode::Enter | KeyCode::Char('i') if self.open.is_some() => {
                self.focus = Focus::Compose;
                return;
            }
            _ => {}
        }
        let Some(open) = &mut self.open else { return };
        let up = matches!(
            key.code,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp | KeyCode::Home | KeyCode::Char('g')
        ) || (ctrl && matches!(key.code, KeyCode::Char('b' | 'u')));
        if up && !open.loading_older {
            // Scrolling up again retries a failed "load older".
            open.older_requested = false;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => open.scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => open.scroll = open.scroll.saturating_sub(1),
            KeyCode::PageUp => open.scroll += page,
            KeyCode::Char('b') if ctrl => open.scroll += page,
            KeyCode::Char('u') if ctrl => open.scroll += half,
            KeyCode::PageDown => open.scroll = open.scroll.saturating_sub(page),
            KeyCode::Char('f') if ctrl => open.scroll = open.scroll.saturating_sub(page),
            KeyCode::Char('d') if ctrl => open.scroll = open.scroll.saturating_sub(half),
            KeyCode::Home | KeyCode::Char('g') => open.scroll = usize::MAX,
            KeyCode::End | KeyCode::Char('G') => open.scroll = 0,
            _ => return,
        }
        self.mark_read_if_looking(api);
    }

    fn open_selected(&mut self, api: &Api) {
        let Some(id) = self.selected_id() else { return };
        if self.open.as_ref().is_none_or(|o| o.id != id) {
            // Keep what you were writing in the chat you leave.
            if let Some(old) = &self.open
                && !self.compose.is_empty()
            {
                self.drafts
                    .insert(old.id.clone(), self.compose.lines().to_vec());
            }
            self.compose = compose_box(self.drafts.remove(&id).unwrap_or_default());
            self.open = Some(OpenChat::new(id.clone()));
            api.send(Command::OpenChat { chat_id: id });
        }
        self.focus = Focus::Compose;
        self.mark_read_if_looking(api);
    }

    fn send(&mut self, api: &Api) {
        let Some(open) = &mut self.open else { return };
        let text = self.compose.lines().join("\n");
        let text = text.trim_end().trim_start_matches('\n');
        if text.trim().is_empty() {
            return;
        }
        self.last_local_id += 1;
        self.pending.push(Pending {
            local_id: self.last_local_id,
            chat_id: open.id.clone(),
            text: text.to_owned(),
        });
        api.send(Command::Send {
            chat_id: open.id.clone(),
            text: text.to_owned(),
            local_id: self.last_local_id,
        });
        self.compose = compose_box(Vec::new());
        open.scroll = 0;
    }

    /// Put a message that failed to send back where it was written, above
    /// anything written since.
    fn restore_unsent(&mut self, chat_id: &str, text: &str) {
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if self.open.as_ref().is_some_and(|o| o.id == chat_id) {
            if !self.compose.is_empty() {
                lines.extend(self.compose.lines().iter().cloned());
            }
            self.compose = compose_box(lines);
        } else {
            let draft = self.drafts.entry(chat_id.to_owned()).or_default();
            lines.append(draft);
            *draft = lines;
        }
    }

    /// The chat on screen while you're in its pane and the window has
    /// focus.
    fn looking_at(&self) -> Option<&str> {
        if self.focus == Focus::Chats || !self.window_focused {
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
        let Some(open) = &mut self.open else { return };
        if open.wants_older && !open.older_requested && !open.at_start && !open.loading_older {
            open.older_requested = true;
            api.send(Command::LoadOlder {
                chat_id: open.id.clone(),
            });
        }
        open.wants_older = false;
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
            preview: None,
        }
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
        ui.restore_unsent("b", "again");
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
    async fn typing_q_in_the_compose_box_doesnt_quit() {
        let dir = tempfile::tempdir().unwrap();
        let api = offline_api(&dir);
        let mut ui = Ui::new();
        ui.chats = vec![chat("a")];
        open(&mut ui, &api, 0);
        for c in "quit".chars() {
            ui.compose_key(KeyEvent::from(KeyCode::Char(c)), &api);
        }
        assert!(!ui.quit);
        assert_eq!(ui.compose.lines(), ["quit"]);
        ui.compose_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), &api);
        ui.compose_key(KeyEvent::from(KeyCode::Char('!')), &api);
        assert_eq!(ui.compose.lines(), ["quit", "!"]);
        ui.compose_key(KeyEvent::from(KeyCode::Esc), &api);
        assert_eq!(ui.focus, Focus::Chats);
    }
}
