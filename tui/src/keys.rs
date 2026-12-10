//! Key bindings: what each key does where, from the defaults below and
//! `[keys]` in the config file.
//!
//! Keys are bound to actions in five places: the chat list and messages
//! (`[keys]`), the compose box (`[keys.compose]`), the search box and the
//! people picker for a new chat (`[keys.search]`), the lists of links and
//! of statuses (`[keys.links]`) and picking a message to react to, reply
//! to, edit or delete (`[keys.pick]`). Naming an
//! action in the config replaces its default keys. Quit, refresh and redraw
//! work everywhere; while you type in a box, only with their keys that
//! don't type text (`ctrl+c`, not `q`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use comrade_core::config::{KeyBindings, KeyList};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    // Anywhere.
    Quit,
    Refresh,
    Redraw,
    // Chat list and messages.
    Up,
    Down,
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    Top,
    Bottom,
    Open,
    Back,
    Write,
    MarkUnread,
    Search,
    OpenLink,
    React,
    NewChat,
    Status,
    // Compose box.
    Send,
    Newline,
    ComposeBack,
    ComposeToMessages,
    ScrollUp,
    ScrollDown,
    PasteImage,
    // Search box.
    ResultUp,
    ResultDown,
    Show,
    CloseSearch,
    SearchToMessages,
    // The list of links.
    LinkUp,
    LinkDown,
    Follow,
    CloseLinks,
    // Picking a message to react to (or reply to, edit, delete).
    PickOlder,
    PickNewer,
    CloseReact,
    PickReply,
    PickEdit,
    PickDelete,
}

impl Action {
    /// Works in the compose and search boxes too.
    fn anywhere(self) -> bool {
        matches!(self, Action::Quit | Action::Refresh | Action::Redraw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Context {
    /// The chat list and the messages.
    Panes,
    Compose,
    /// The search box, and the people picker for a new chat.
    Search,
    /// The list of links, and the list of statuses.
    Links,
    /// Picking a message to react to, reply to, edit or delete.
    React,
}

impl Context {
    const ALL: [Context; 5] = [
        Context::Panes,
        Context::Compose,
        Context::Search,
        Context::Links,
        Context::React,
    ];

    fn table(self) -> &'static str {
        match self {
            Context::Panes => "[keys]",
            Context::Compose => "[keys.compose]",
            Context::Search => "[keys.search]",
            Context::Links => "[keys.links]",
            Context::React => "[keys.pick]",
        }
    }

    fn defaults(self) -> &'static [(&'static str, Action, &'static [&'static str])] {
        match self {
            Context::Panes => PANES,
            Context::Compose => COMPOSE,
            Context::Search => SEARCH,
            Context::Links => LINKS,
            Context::React => REACT,
        }
    }

    /// You type text here, so keys that type can't be bound.
    fn types(self) -> bool {
        matches!(self, Context::Compose | Context::Search)
    }
}

/// Action names, actions and default keys. The order is the order of the
/// hints: the first key of each is the one shown.
const PANES: &[(&str, Action, &[&str])] = &[
    ("quit", Action::Quit, &["q", "ctrl+c"]),
    ("refresh", Action::Refresh, &["r", "ctrl+r"]),
    ("redraw", Action::Redraw, &["ctrl+l"]),
    ("up", Action::Up, &["up", "k"]),
    ("down", Action::Down, &["down", "j"]),
    ("page_up", Action::PageUp, &["pageup", "ctrl+b"]),
    ("page_down", Action::PageDown, &["pagedown", "ctrl+f"]),
    ("half_page_up", Action::HalfPageUp, &["ctrl+u"]),
    ("half_page_down", Action::HalfPageDown, &["ctrl+d"]),
    ("top", Action::Top, &["home", "g"]),
    ("bottom", Action::Bottom, &["end", "G"]),
    ("open", Action::Open, &["enter", "right", "l"]),
    ("back", Action::Back, &["esc", "left", "h"]),
    ("write", Action::Write, &["i", "tab", "shift+tab"]),
    ("mark_unread", Action::MarkUnread, &["u"]),
    // Not "search": that's the [keys.search] table.
    ("find", Action::Search, &["/"]),
    ("open_link", Action::OpenLink, &["o"]),
    // Its keys are the [keys.pick] table.
    ("react", Action::React, &["e", "+"]),
    ("new_chat", Action::NewChat, &["n"]),
    ("status", Action::Status, &["S"]),
];

const COMPOSE: &[(&str, Action, &[&str])] = &[
    ("send", Action::Send, &["enter"]),
    ("newline", Action::Newline, &["alt+enter", "shift+enter"]),
    ("back", Action::ComposeBack, &["esc", "shift+tab"]),
    ("messages", Action::ComposeToMessages, &["tab"]),
    ("scroll_up", Action::ScrollUp, &["pageup"]),
    ("scroll_down", Action::ScrollDown, &["pagedown"]),
    ("paste_image", Action::PasteImage, &["ctrl+v"]),
];

const SEARCH: &[(&str, Action, &[&str])] = &[
    ("up", Action::ResultUp, &["up", "ctrl+p"]),
    ("down", Action::ResultDown, &["down", "ctrl+n"]),
    ("show", Action::Show, &["enter"]),
    ("close", Action::CloseSearch, &["esc"]),
    ("messages", Action::SearchToMessages, &["tab"]),
];

const LINKS: &[(&str, Action, &[&str])] = &[
    ("up", Action::LinkUp, &["up", "k", "ctrl+p"]),
    ("down", Action::LinkDown, &["down", "j", "ctrl+n"]),
    ("open", Action::Follow, &["enter", "o"]),
    ("close", Action::CloseLinks, &["esc", "q"]),
];

/// The digits 1 to 6 pick the reaction itself, and can't be bound.
const REACT: &[(&str, Action, &[&str])] = &[
    ("older", Action::PickOlder, &["up", "k"]),
    ("newer", Action::PickNewer, &["down", "j"]),
    ("close", Action::CloseReact, &["esc", "q"]),
    ("reply", Action::PickReply, &["r"]),
    ("edit", Action::PickEdit, &["e"]),
    ("delete", Action::PickDelete, &["d"]),
];

/// A key with its modifiers. Letters carry Shift in their case: `G`, not
/// `shift+g`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    code: KeyCode,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl Key {
    pub fn from_event(event: &KeyEvent) -> Self {
        Self {
            code: event.code,
            ctrl: event.modifiers.contains(KeyModifiers::CONTROL),
            alt: event.modifiers.contains(KeyModifiers::ALT),
            shift: event.modifiers.contains(KeyModifiers::SHIFT),
        }
        .normalized()
    }

    fn normalized(mut self) -> Self {
        match self.code {
            KeyCode::Char(c) => {
                if self.shift && c.is_ascii_lowercase() {
                    self.code = KeyCode::Char(c.to_ascii_uppercase());
                }
                self.shift = false;
            }
            KeyCode::Tab if self.shift => {
                self.code = KeyCode::BackTab;
                self.shift = false;
            }
            KeyCode::BackTab => self.shift = false,
            _ => {}
        }
        self
    }

    /// Typing it in a text box enters text.
    fn types_text(&self) -> bool {
        matches!(self.code, KeyCode::Char(_)) && !self.ctrl && !self.alt
    }

    /// For hints: `↑`, `⏎`, `Ctrl+R`. `long` spells out `Enter` and `Up`
    /// for sentences.
    pub fn label(&self, long: bool) -> String {
        let mut out = String::new();
        if self.ctrl {
            out.push_str("Ctrl+");
        }
        if self.alt {
            out.push_str("Alt+");
        }
        if self.shift {
            out.push_str("Shift+");
        }
        let modified = self.ctrl || self.alt;
        let name = match self.code {
            KeyCode::Char(' ') => "Space".to_owned(),
            KeyCode::Char(c) if modified && c.is_ascii_uppercase() => format!("Shift+{c}"),
            KeyCode::Char(c) if modified => c.to_ascii_uppercase().to_string(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Enter if long => "Enter".into(),
            KeyCode::Enter => "⏎".into(),
            KeyCode::Up if long => "Up".into(),
            KeyCode::Up => "↑".into(),
            KeyCode::Down if long => "Down".into(),
            KeyCode::Down => "↓".into(),
            KeyCode::Left if long => "Left".into(),
            KeyCode::Left => "←".into(),
            KeyCode::Right if long => "Right".into(),
            KeyCode::Right => "→".into(),
            KeyCode::Esc => "Esc".into(),
            KeyCode::Tab => "Tab".into(),
            KeyCode::BackTab => "Shift+Tab".into(),
            KeyCode::Backspace => "Backspace".into(),
            KeyCode::Delete => "Delete".into(),
            KeyCode::Insert => "Insert".into(),
            KeyCode::Home => "Home".into(),
            KeyCode::End => "End".into(),
            KeyCode::PageUp => "PgUp".into(),
            KeyCode::PageDown => "PgDn".into(),
            KeyCode::F(n) => format!("F{n}"),
            other => format!("{other:?}"),
        };
        out.push_str(&name);
        out
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label(false))
    }
}

impl FromStr for Key {
    type Err = String;

    /// `"q"`, `"G"`, `"/"`, `"ctrl+r"`, `"alt+enter"`, `"shift+tab"`,
    /// `"pageup"`, `"f5"`, `"space"`, `"+"`, `"ctrl++"`.
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?} isn't a key");
        let (modifiers, name) = if s == "+" {
            ("", "+")
        } else if let Some(rest) = s.strip_suffix("++") {
            (rest, "+")
        } else {
            s.rsplit_once('+').unwrap_or(("", s))
        };
        let mut key = Key {
            code: KeyCode::Null,
            ctrl: false,
            alt: false,
            shift: false,
        };
        for modifier in modifiers.split('+').filter(|_| !modifiers.is_empty()) {
            match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => key.ctrl = true,
                "alt" | "meta" | "option" => key.alt = true,
                "shift" => key.shift = true,
                _ => return Err(bad()),
            }
        }
        let mut chars = name.chars();
        key.code = match (chars.next(), chars.next()) {
            (None, _) => return Err(bad()),
            (Some(c), None) => KeyCode::Char(c),
            _ => match name.to_ascii_lowercase().as_str() {
                "enter" | "return" => KeyCode::Enter,
                "esc" | "escape" => KeyCode::Esc,
                "tab" => KeyCode::Tab,
                "backtab" => KeyCode::BackTab,
                "space" => KeyCode::Char(' '),
                "backspace" => KeyCode::Backspace,
                "delete" | "del" => KeyCode::Delete,
                "insert" | "ins" => KeyCode::Insert,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pageup" | "pgup" => KeyCode::PageUp,
                "pagedown" | "pgdn" => KeyCode::PageDown,
                f => match f.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                    Some(n @ 1..=24) => KeyCode::F(n),
                    _ => return Err(bad()),
                },
            },
        };
        Ok(key.normalized())
    }
}

/// What each key does, in each place.
#[derive(Debug, Clone)]
pub struct Keymap {
    actions: HashMap<(Context, Key), Action>,
    keys: HashMap<(Context, Action), Vec<Key>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(&KeyBindings::default()).expect("the default keys are valid")
    }
}

impl Keymap {
    /// The defaults with your `[keys]` applied. Errors name the table and
    /// the action.
    pub fn new(config: &KeyBindings) -> Result<Self, String> {
        let mut map = Self {
            actions: HashMap::new(),
            keys: HashMap::new(),
        };
        for context in Context::ALL {
            let overrides = match context {
                Context::Panes => &config.main,
                Context::Compose => &config.compose,
                Context::Search => &config.search,
                Context::Links => &config.links,
                Context::React => &config.pick,
            };
            map.add(context, overrides)?;
        }
        Ok(map)
    }

    fn add(
        &mut self,
        context: Context,
        overrides: &BTreeMap<String, KeyList>,
    ) -> Result<(), String> {
        let table = context.table();
        let defaults = context.defaults();
        if let Some(unknown) = overrides
            .keys()
            .find(|name| !defaults.iter().any(|(n, _, _)| n == name))
        {
            let known: Vec<&str> = defaults.iter().map(|(n, _, _)| *n).collect();
            return Err(format!(
                "{table}: there's no action {unknown:?}; the actions are {}",
                known.join(", ")
            ));
        }
        let mut owner: HashMap<Key, &str> = HashMap::new();
        for (name, action, default) in defaults {
            let written: Vec<&str> = match overrides.get(*name) {
                Some(KeyList(keys)) => keys.iter().map(String::as_str).collect(),
                None => default.to_vec(),
            };
            let mut keys = Vec::with_capacity(written.len());
            for text in written {
                let key: Key = text.parse().map_err(|e| format!("{table} {name}: {e}"))?;
                if context == Context::React
                    && matches!(key.code, KeyCode::Char('1'..='6'))
                    && !key.ctrl
                    && !key.alt
                {
                    return Err(format!(
                        "{table} {name}: {text:?} picks a reaction; use another key"
                    ));
                }
                if context.types() && key.types_text() {
                    return Err(format!(
                        "{table} {name}: {text:?} would stop you typing it; use a key with ctrl or alt"
                    ));
                }
                if let Some(other) = owner.insert(key, *name)
                    && other != *name
                {
                    return Err(format!(
                        "{table}: {text:?} is bound to both {other} and {name}"
                    ));
                }
                self.actions.insert((context, key), *action);
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            self.keys.insert((context, *action), keys);
        }
        Ok(())
    }

    /// The action for a key pressed in `context`, or else an anywhere-action.
    /// While typing in a box, only that box's keys and the anywhere-keys
    /// that don't type text count; other keys go to the text.
    pub fn action(&self, context: Context, event: &KeyEvent) -> Option<Action> {
        let key = Key::from_event(event);
        if let Some(action) = self.actions.get(&(context, key)) {
            return Some(*action);
        }
        if context == Context::Panes || (context.types() && key.types_text()) {
            return None;
        }
        self.actions
            .get(&(Context::Panes, key))
            .copied()
            .filter(|a| a.anywhere())
    }

    /// The keys for an action, in the order written.
    pub fn keys(&self, context: Context, action: Action) -> &[Key] {
        self.keys.get(&(context, action)).map_or(&[], Vec::as_slice)
    }

    /// The first key for an action, for a hint.
    pub fn first(&self, context: Context, action: Action) -> Option<Key> {
        self.keys(context, action).first().copied()
    }

    /// The first key for an anywhere-action that works while typing.
    pub fn first_while_typing(&self, action: Action) -> Option<Key> {
        self.keys(Context::Panes, action)
            .iter()
            .find(|k| !k.types_text())
            .copied()
    }

    /// `↑↓`, or `k/j` when they aren't arrows.
    pub fn pair(&self, context: Context, a: Action, b: Action) -> Option<String> {
        let (a, b) = (self.first(context, a)?, self.first(context, b)?);
        let arrow = |k: Key| {
            !k.ctrl
                && !k.alt
                && matches!(
                    k.code,
                    KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
                )
        };
        Some(if arrow(a) && arrow(b) {
            format!("{a}{b}")
        } else {
            format!("{a}/{b}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> Key {
        s.parse().unwrap()
    }

    fn event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn bindings(main: &[(&str, &[&str])], compose: &[(&str, &[&str])]) -> KeyBindings {
        let table = |entries: &[(&str, &[&str])]| {
            entries
                .iter()
                .map(|(name, keys)| {
                    (
                        name.to_string(),
                        KeyList(keys.iter().map(|k| k.to_string()).collect()),
                    )
                })
                .collect()
        };
        KeyBindings {
            main: table(main),
            compose: table(compose),
            ..KeyBindings::default()
        }
    }

    #[test]
    fn parses_keys() {
        let k = |code, ctrl, alt, shift| Key {
            code,
            ctrl,
            alt,
            shift,
        };
        assert_eq!(key("q"), k(KeyCode::Char('q'), false, false, false));
        assert_eq!(key("G"), k(KeyCode::Char('G'), false, false, false));
        assert_eq!(key("shift+g"), key("G"));
        assert_eq!(key("ctrl+r"), k(KeyCode::Char('r'), true, false, false));
        assert_eq!(key("Ctrl+Alt+R"), k(KeyCode::Char('R'), true, true, false));
        assert_eq!(key("alt+enter"), k(KeyCode::Enter, false, true, false));
        assert_eq!(key("shift+enter"), k(KeyCode::Enter, false, false, true));
        assert_eq!(key("shift+tab"), key("backtab"));
        assert_eq!(key("PgUp"), key("pageup"));
        assert_eq!(key("space"), key(" "));
        assert_eq!(key("f5"), k(KeyCode::F(5), false, false, false));
        assert_eq!(key("+"), k(KeyCode::Char('+'), false, false, false));
        assert_eq!(key("ctrl++"), k(KeyCode::Char('+'), true, false, false));
        for bad in ["", "ctrl+", "hyper+x", "enterr", "f0", "f25", "ctrl+shift"] {
            assert!(bad.parse::<Key>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn events_match_what_terminals_send() {
        // Shift arrives with the letter, or as a modifier on it.
        let shifted = event(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(Key::from_event(&shifted), key("G"));
        let shifted = event(KeyCode::Char('g'), KeyModifiers::SHIFT);
        assert_eq!(Key::from_event(&shifted), key("G"));
        let backtab = event(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(Key::from_event(&backtab), key("shift+tab"));
        let ctrl = event(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(Key::from_event(&ctrl), key("ctrl+r"));
    }

    #[test]
    fn defaults() {
        let keys = Keymap::default();
        let act = |context, code, modifiers| keys.action(context, &event(code, modifiers));
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(
            act(Context::Panes, KeyCode::Char('k'), none),
            Some(Action::Up)
        );
        assert_eq!(
            act(Context::Panes, KeyCode::Char('q'), none),
            Some(Action::Quit)
        );
        // Typing: letters are text, but Ctrl+C still quits.
        assert_eq!(act(Context::Compose, KeyCode::Char('q'), none), None);
        assert_eq!(act(Context::Compose, KeyCode::Char('k'), none), None);
        assert_eq!(
            act(Context::Compose, KeyCode::Char('c'), ctrl),
            Some(Action::Quit)
        );
        assert_eq!(
            act(Context::Search, KeyCode::Char('r'), ctrl),
            Some(Action::Refresh)
        );
        // …and pane keys with ctrl don't leak into the boxes.
        assert_eq!(act(Context::Compose, KeyCode::Char('u'), ctrl), None);
        assert_eq!(
            act(Context::Compose, KeyCode::Enter, none),
            Some(Action::Send)
        );
        assert_eq!(
            act(Context::Compose, KeyCode::Enter, KeyModifiers::ALT),
            Some(Action::Newline)
        );
        assert_eq!(
            act(Context::Search, KeyCode::Char('p'), ctrl),
            Some(Action::ResultUp)
        );
        assert_eq!(
            act(Context::Search, KeyCode::Enter, none),
            Some(Action::Show)
        );
        // The list of links isn't a text box: plain letters work, and the
        // anywhere-keys it doesn't use too.
        assert_eq!(
            act(Context::Links, KeyCode::Char('q'), none),
            Some(Action::CloseLinks)
        );
        assert_eq!(
            act(Context::Links, KeyCode::Char('r'), none),
            Some(Action::Refresh)
        );
        assert_eq!(
            act(Context::Links, KeyCode::Char('c'), ctrl),
            Some(Action::Quit)
        );
        assert_eq!(act(Context::Links, KeyCode::Char('u'), none), None);
    }

    #[test]
    fn your_keys_replace_the_defaults() {
        let keys = Keymap::new(&bindings(
            &[("up", &["w"]), ("quit", &["ctrl+q"])],
            &[("send", &["ctrl+enter"]), ("newline", &["enter"])],
        ))
        .unwrap();
        let act = |context, code, modifiers| keys.action(context, &event(code, modifiers));
        assert_eq!(
            act(Context::Panes, KeyCode::Char('w'), KeyModifiers::NONE),
            Some(Action::Up)
        );
        assert_eq!(
            act(Context::Panes, KeyCode::Char('k'), KeyModifiers::NONE),
            None
        );
        assert_eq!(act(Context::Panes, KeyCode::Up, KeyModifiers::NONE), None);
        assert_eq!(
            act(Context::Panes, KeyCode::Char('q'), KeyModifiers::NONE),
            None
        );
        assert_eq!(
            act(Context::Compose, KeyCode::Char('q'), KeyModifiers::CONTROL),
            Some(Action::Quit)
        );
        assert_eq!(
            act(Context::Compose, KeyCode::Enter, KeyModifiers::CONTROL),
            Some(Action::Send)
        );
        assert_eq!(
            act(Context::Compose, KeyCode::Enter, KeyModifiers::NONE),
            Some(Action::Newline)
        );
        // Untouched actions keep their defaults.
        assert_eq!(
            act(Context::Panes, KeyCode::Char('j'), KeyModifiers::NONE),
            Some(Action::Down)
        );
    }

    #[test]
    fn mistakes_are_explained() {
        let err = |main: &[(&str, &[&str])], compose: &[(&str, &[&str])]| {
            Keymap::new(&bindings(main, compose)).unwrap_err()
        };
        let e = err(&[("quitt", &["x"])], &[]);
        assert!(e.contains("[keys]: there's no action \"quitt\""), "{e}");
        assert!(e.contains("quit, refresh"), "{e}");
        let e = err(&[], &[("scroll", &["x"])]);
        assert!(e.starts_with("[keys.compose]"), "{e}");
        let e = err(&[("top", &["k"])], &[]);
        assert_eq!(e, "[keys]: \"k\" is bound to both up and top");
        let e = err(&[], &[("send", &["s"])]);
        assert!(e.contains("would stop you typing it"), "{e}");
        let e = err(&[("find", &["ctrl+"])], &[]);
        assert_eq!(e, "[keys] find: \"ctrl+\" isn't a key");
        // Unbinding is fine.
        assert!(Keymap::new(&bindings(&[("find", &[])], &[])).is_ok());
        // The digits pick reactions.
        let mut config = KeyBindings::default();
        config
            .pick
            .insert("older".into(), KeyList(vec!["1".into()]));
        let e = Keymap::new(&config).unwrap_err();
        assert_eq!(
            e,
            "[keys.pick] older: \"1\" picks a reaction; use another key"
        );
    }

    /// The README lists every default; keep it true.
    #[test]
    fn readme_lists_the_defaults() {
        let readme = include_str!("../../README.md");
        let section = &readme[readme.find("## Keys").expect("a Keys section")..];
        let start = section.find("```toml\n").expect("a toml block") + "```toml\n".len();
        let block = &section[start..start + section[start..].find("```").unwrap()];
        let parsed: toml::Table = toml::from_str(block).unwrap();
        // It loads as a config…
        let bindings: KeyBindings = parsed["keys"].clone().try_into().unwrap();
        Keymap::new(&bindings).unwrap();
        // …and says what the code does.
        let keys = parsed["keys"].as_table().unwrap();
        for context in Context::ALL {
            let table = match context {
                Context::Panes => keys,
                Context::Compose => keys["compose"].as_table().unwrap(),
                Context::Search => keys["search"].as_table().unwrap(),
                Context::Links => keys["links"].as_table().unwrap(),
                Context::React => keys["pick"].as_table().unwrap(),
            };
            let listed: Vec<&String> = table.keys().filter(|k| table[*k].is_array()).collect();
            assert_eq!(
                listed.len(),
                context.defaults().len(),
                "{}",
                context.table()
            );
            for (name, _, default) in context.defaults() {
                let written: Vec<&str> = table[*name]
                    .as_array()
                    .unwrap_or_else(|| panic!("{name} in the README"))
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
                assert_eq!(written, *default, "{} {name}", context.table());
            }
        }
    }

    #[test]
    fn hints() {
        let keys = Keymap::default();
        assert_eq!(
            keys.pair(Context::Panes, Action::Up, Action::Down).unwrap(),
            "↑↓"
        );
        assert_eq!(
            keys.first(Context::Panes, Action::Open)
                .unwrap()
                .to_string(),
            "⏎"
        );
        assert_eq!(
            keys.first(Context::Panes, Action::Open)
                .unwrap()
                .label(true),
            "Enter"
        );
        assert_eq!(
            keys.first_while_typing(Action::Quit).unwrap().to_string(),
            "Ctrl+C"
        );
        assert_eq!(
            keys.first(Context::Compose, Action::Newline)
                .unwrap()
                .to_string(),
            "Alt+⏎"
        );
        let keys = Keymap::new(&bindings(&[("up", &["k"]), ("down", &["j"])], &[])).unwrap();
        assert_eq!(
            keys.pair(Context::Panes, Action::Up, Action::Down).unwrap(),
            "k/j"
        );
    }
}
