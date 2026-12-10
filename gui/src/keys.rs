//! Key bindings: the window's actions and their keys, from the defaults
//! below and `[keys.gui]` in the config file.
//!
//! The keys are written as in the terminal's tables (`"ctrl+r"`,
//! `"alt+down"`, `"f5"`), and naming an action replaces its default keys.
//! They work wherever the focus is, except that the compose box keeps the
//! keys it uses itself (the arrows, Enter, Tab, PageUp, Ctrl+A…) while you
//! write; so keys that type text can't be bound at all.

use std::collections::{BTreeMap, HashMap};

use comrade_core::config::KeyList;
use gpui::{KeybindingKeystroke, Keystroke, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Refresh,
    NextChat,
    PreviousChat,
    /// The open chat: unread, or read again if it is.
    MarkUnread,
    /// Pick people to start a chat with.
    NewChat,
}

/// Action names, actions and default keys.
const DEFAULTS: &[(&str, Action, &[&str])] = &[
    ("quit", Action::Quit, &["ctrl+q"]),
    ("refresh", Action::Refresh, &["ctrl+r", "f5"]),
    (
        "next_chat",
        Action::NextChat,
        &["alt+down", "ctrl+pagedown"],
    ),
    (
        "previous_chat",
        Action::PreviousChat,
        &["alt+up", "ctrl+pageup"],
    ),
    // As in Outlook.
    ("mark_unread", Action::MarkUnread, &["ctrl+u"]),
    ("new_chat", Action::NewChat, &["ctrl+n"]),
];

const TABLE: &str = "[keys.gui]";

/// What each key does.
#[derive(Debug, Clone)]
pub struct Keymap {
    bindings: Vec<(KeybindingKeystroke, Action)>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(&BTreeMap::new()).expect("the default keys are valid")
    }
}

impl Keymap {
    /// The defaults with your `[keys.gui]` applied. Errors name the table
    /// and the action.
    pub fn new(config: &BTreeMap<String, KeyList>) -> Result<Self, String> {
        if let Some(unknown) = config
            .keys()
            .find(|name| !DEFAULTS.iter().any(|(n, _, _)| n == name))
        {
            let known: Vec<&str> = DEFAULTS.iter().map(|(n, _, _)| *n).collect();
            return Err(format!(
                "{TABLE}: there's no action {unknown:?}; the actions are {}",
                known.join(", ")
            ));
        }
        let mut bindings = Vec::new();
        let mut owner: HashMap<Keystroke, &str> = HashMap::new();
        for (name, action, default) in DEFAULTS {
            let written: Vec<&str> = match config.get(*name) {
                Some(KeyList(keys)) => keys.iter().map(String::as_str).collect(),
                None => default.to_vec(),
            };
            for text in written {
                let key = parse(text).map_err(|e| format!("{TABLE} {name}: {e}"))?;
                if types_text(&key) {
                    return Err(format!(
                        "{TABLE} {name}: {text:?} would stop you typing it; use a key with ctrl or alt"
                    ));
                }
                if let Some(other) = owner.insert(key.clone(), name)
                    && other != *name
                {
                    return Err(format!(
                        "{TABLE}: {text:?} is bound to both {other} and {name}"
                    ));
                }
                bindings.push((KeybindingKeystroke::from_keystroke(key), *action));
            }
        }
        Ok(Self { bindings })
    }

    /// What the key pressed does, if anything.
    pub fn action(&self, pressed: &Keystroke) -> Option<Action> {
        self.bindings
            .iter()
            .find(|(key, _)| pressed.should_match(key))
            .map(|(_, action)| *action)
    }
}

/// A key as the config writes it: `"q"`, `"G"` (Shift is the capital),
/// `"/"`, `"ctrl+r"`, `"alt+enter"`, `"shift+tab"`, `"pageup"`, `"f5"`,
/// `"space"`, `"+"`, `"ctrl++"`; as GPUI names it.
fn parse(text: &str) -> Result<Keystroke, String> {
    let bad = || format!("{text:?} isn't a key");
    let (modifiers, name) = if text == "+" {
        ("", "+")
    } else if let Some(rest) = text.strip_suffix("++") {
        (rest, "+")
    } else {
        text.rsplit_once('+').unwrap_or(("", text))
    };
    let mut keystroke = Keystroke {
        modifiers: Modifiers::none(),
        key: String::new(),
        key_char: None,
    };
    for modifier in modifiers.split('+').filter(|_| !modifiers.is_empty()) {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => keystroke.modifiers.control = true,
            "alt" | "meta" | "option" => keystroke.modifiers.alt = true,
            "shift" => keystroke.modifiers.shift = true,
            _ => return Err(bad()),
        }
    }
    let mut chars = name.chars();
    keystroke.key = match (chars.next(), chars.next()) {
        (None, _) => return Err(bad()),
        (Some(c), None) if c.is_ascii_uppercase() => {
            keystroke.modifiers.shift = true;
            c.to_ascii_lowercase().to_string()
        }
        (Some(c), None) => c.to_string(),
        _ => match name.to_ascii_lowercase().as_str() {
            "enter" | "return" => "enter".into(),
            "esc" | "escape" => "escape".into(),
            "tab" => "tab".into(),
            "backtab" => {
                keystroke.modifiers.shift = true;
                "tab".into()
            }
            "space" => "space".into(),
            "backspace" => "backspace".into(),
            "delete" | "del" => "delete".into(),
            "insert" | "ins" => "insert".into(),
            "up" => "up".into(),
            "down" => "down".into(),
            "left" => "left".into(),
            "right" => "right".into(),
            "home" => "home".into(),
            "end" => "end".into(),
            "pageup" | "pgup" => "pageup".into(),
            "pagedown" | "pgdn" => "pagedown".into(),
            f => match f.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                Some(n @ 1..=24) => format!("f{n}"),
                _ => return Err(bad()),
            },
        },
    };
    Ok(keystroke)
}

/// Typing it in the compose box enters text.
fn types_text(key: &Keystroke) -> bool {
    let printable = key.key.chars().count() == 1 || key.key == "space";
    printable && !key.modifiers.control && !key.modifiers.alt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(pairs: &[(&str, &[&str])]) -> BTreeMap<String, KeyList> {
        pairs
            .iter()
            .map(|(name, keys)| {
                (
                    name.to_string(),
                    KeyList(keys.iter().map(|k| k.to_string()).collect()),
                )
            })
            .collect()
    }

    fn pressed(source: &'static str) -> Keystroke {
        Keystroke::parse(source).unwrap()
    }

    #[test]
    fn defaults() {
        let map = Keymap::default();
        assert_eq!(map.action(&pressed("ctrl-q")), Some(Action::Quit));
        assert_eq!(map.action(&pressed("f5")), Some(Action::Refresh));
        assert_eq!(map.action(&pressed("alt-down")), Some(Action::NextChat));
        assert_eq!(
            map.action(&pressed("ctrl-pageup")),
            Some(Action::PreviousChat)
        );
        assert_eq!(map.action(&pressed("ctrl-u")), Some(Action::MarkUnread));
        assert_eq!(map.action(&pressed("ctrl-n")), Some(Action::NewChat));
        assert_eq!(map.action(&pressed("q")), None);
        assert_eq!(map.action(&pressed("ctrl-shift-u")), None);
    }

    #[test]
    fn your_keys_replace_the_defaults() {
        let map = Keymap::new(&keys(&[("quit", &["ctrl+w", "alt+F4"]), ("refresh", &[])])).unwrap();
        assert_eq!(map.action(&pressed("ctrl-w")), Some(Action::Quit));
        assert_eq!(map.action(&pressed("alt-f4")), Some(Action::Quit));
        assert_eq!(map.action(&pressed("ctrl-q")), None);
        assert_eq!(map.action(&pressed("ctrl-r")), None, "unbound");
        assert_eq!(map.action(&pressed("ctrl-u")), Some(Action::MarkUnread));
    }

    #[test]
    fn writes_keys_as_the_terminal_does() {
        let parsed = |text| parse(text).unwrap();
        assert_eq!(parsed("ctrl+G"), pressed("ctrl-shift-g"));
        assert_eq!(parsed("ctrl+shift+g"), pressed("ctrl-shift-g"));
        assert_eq!(parsed("alt+enter"), pressed("alt-enter"));
        assert_eq!(parsed("backtab"), pressed("shift-tab"));
        assert_eq!(parsed("ctrl+pgdn"), pressed("ctrl-pagedown"));
        assert_eq!(parsed("Esc"), pressed("escape"));
        assert_eq!(parsed("ctrl++").key, "+");
        assert_eq!(parsed("ctrl+/").key, "/");
        assert!(parse("ctrl+").is_err());
        assert!(parse("hyper+x").is_err());
        assert!(parse("f25").is_err());
        assert!(parse("pageupp").is_err());
    }

    #[test]
    fn mistakes_are_named() {
        let error = |pairs: &[(&str, &[&str])]| Keymap::new(&keys(pairs)).unwrap_err();
        assert_eq!(
            error(&[("find", &["ctrl+f"])]),
            "[keys.gui]: there's no action \"find\"; the actions are quit, refresh, next_chat, previous_chat, mark_unread, new_chat"
        );
        assert_eq!(
            error(&[("quit", &["ctrl+nope"])]),
            "[keys.gui] quit: \"ctrl+nope\" isn't a key"
        );
        assert_eq!(
            error(&[("quit", &["q"])]),
            "[keys.gui] quit: \"q\" would stop you typing it; use a key with ctrl or alt"
        );
        assert!(error(&[("quit", &["G"])]).contains("typing"));
        assert!(error(&[("quit", &["space"])]).contains("typing"));
        assert_eq!(
            error(&[("quit", &["ctrl+u"])]),
            "[keys.gui]: \"ctrl+u\" is bound to both quit and mark_unread"
        );
        assert_eq!(
            error(&[("new_chat", &["n"])]),
            "[keys.gui] new_chat: \"n\" would stop you typing it; use a key with ctrl or alt"
        );
    }

    #[test]
    fn new_chat_can_move() {
        let map = Keymap::new(&keys(&[("new_chat", &["ctrl+shift+n", "alt+n"])])).unwrap();
        assert_eq!(map.action(&pressed("ctrl-shift-n")), Some(Action::NewChat));
        assert_eq!(map.action(&pressed("alt-n")), Some(Action::NewChat));
        assert_eq!(map.action(&pressed("ctrl-n")), None);
        // Its old key is free for another action.
        let map = Keymap::new(&keys(&[("new_chat", &[]), ("refresh", &["ctrl+n"])])).unwrap();
        assert_eq!(map.action(&pressed("ctrl-n")), Some(Action::Refresh));
    }
}
