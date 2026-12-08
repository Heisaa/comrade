//! The chat view: chat list on the left, messages on the right, status
//! bar at the bottom. State and keys live here; drawing is in `draw`.

use std::io::Write;

use comrade_core::api::{Api, ApiOptions, ChatMessages, Command, Event, Message, SyncStatus};
use comrade_core::paths::Paths;
use comrade_core::push::{PushOptions, PushStatus, Tailscale};
use comrade_core::store::{self, ChatSummary, Store};
use comrade_core::{Error, Result};
use crossterm::event::{
    DisableFocusChange, EnableFocusChange, Event as Input, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use futures_util::StreamExt;
use ratatui::widgets::ListState;
use tokio::signal::unix::{SignalKind, signal};

use crate::App;
use crate::draw::{self, Rendered};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Chats,
    Messages,
}

pub struct Ui {
    pub chats: Vec<ChatSummary>,
    pub list: ListState,
    pub focus: Focus,
    pub open: Option<OpenChat>,
    pub push: Option<PushStatus>,
    pub sync: Option<SyncStatus>,
    pub error: Option<String>,
    /// The terminal window has focus (as far as the terminal reports it).
    pub window_focused: bool,
    /// Rows the message pane showed last time, for paging.
    pub page_height: usize,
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
    let (api, mut events) = Api::start(
        app.graph.clone(),
        store,
        ApiOptions {
            user_id: me,
            push: Some(push),
        },
    );

    let mut terminal = ratatui::try_init()?;
    let _ = crossterm::execute!(std::io::stdout(), EnableFocusChange);
    let result = event_loop(&mut terminal, &api, &mut events).await;
    let _ = crossterm::execute!(std::io::stdout(), DisableFocusChange);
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
) -> Result<()> {
    let mut ui = Ui::new();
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

impl Ui {
    pub fn new() -> Self {
        Self {
            chats: Vec::new(),
            list: ListState::default(),
            focus: Focus::Chats,
            open: None,
            push: None,
            sync: None,
            error: None,
            window_focused: true,
            page_height: 20,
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
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('l') if ctrl => terminal.clear()?,
            KeyCode::Char('r') => api.send(Command::Refresh),
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Chats if self.open.is_some() => Focus::Messages,
                    _ => Focus::Chats,
                };
                self.mark_read_if_looking(api);
            }
            _ => match self.focus {
                Focus::Chats => self.chat_list_key(key, ctrl, api),
                Focus::Messages => self.messages_key(key, ctrl, api),
            },
        }
        Ok(())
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
        if matches!(key.code, KeyCode::Esc | KeyCode::Left | KeyCode::Char('h')) {
            self.focus = Focus::Chats;
            return;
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
            self.open = Some(OpenChat::new(id.clone()));
            api.send(Command::OpenChat { chat_id: id });
        }
        self.focus = Focus::Messages;
        self.mark_read_if_looking(api);
    }

    /// Mark the open chat read in Teams once you're looking at its newest
    /// messages.
    fn mark_read_if_looking(&mut self, api: &Api) {
        if self.focus != Focus::Messages || !self.window_focused {
            return;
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
