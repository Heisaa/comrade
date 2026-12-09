//! comrade's window in zgui (git main), drawn from `comrade-proto`'s data;
//! see ../README.md for what every prototype shows.
//!
//! What it uses of zgui:
//! - The chat list is zgui-ui's `VirtualList`: only the rows on screen are
//!   built. It needs every row to be one declared height, which chat rows
//!   are.
//! - The messages are a keyed `for` in a `scroll`, and every row is built.
//!   They aren't virtual because zgui's virtual list only does rows of one
//!   fixed height, and a message wraps to any height; a list of measured
//!   rows would have to be written here by hand.
//! - Rich text is a block per paragraph holding one inline `text` element
//!   per styled piece, styled by classes in the style sheet below. Links
//!   are inline-blocks so that they can be clicked (see `.link`).
//! - Events reach the window through `ui().post(..)`: the core's thread
//!   turns them into items and posts a closure that the UI thread runs at
//!   its next frame.
//! - The compose box is zgui-ui's `Input`.
//! - Message text isn't selectable: zgui selects text only in fields and
//!   editors, not in ordinary text.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use comrade_proto::{
    AUTOSCROLL_TICK, ChatItem, Core, CoreEvent, MessageItem, Options, Piece, Rgb, Style,
    autoscroll_position, chat_items, colors, frame_drawn, message_items, window_size,
};
use zgui::geom::{DevicePx, Point};
use zgui::prelude::*;
use zgui::reactive::RenderEffect;
#[allow(
    unused_imports,
    reason = "the view names the components, and the macro uses their props types"
)]
use zgui_ui::{
    input::{Input, InputProps},
    virtualize::{VirtualList, VirtualListProps},
};

/// How tall a row of the chat list is. The virtual list needs to know
/// before it builds any row, and makes every row this tall.
const CHAT_ROW: f32 = 64.0;

fn main() {
    let options = Options::from_args();
    // The core starts inside the window, where there's a UI thread to post
    // to, but lives here: dropping it after the window closes deletes its
    // copy of the data.
    let core: Rc<RefCell<Option<Core>>> = Rc::default();
    let (width, height) = options.window;
    let result = zgui::app()
        .with_title("comrade (zgui)")
        // The app ID a window manager matches windows by.
        .with_application_id("comrade-zgui")
        .with_size(width as f32, height as f32)
        .with_probe(Rc::new(FrameCounter))
        .with_stylesheet(style_sheet())
        .run({
            let core = core.clone();
            move || comrade(options.clone(), core.clone())
        });
    drop(core.borrow_mut().take());
    if let Err(e) = result {
        eprintln!("comrade-zgui: {e}");
        std::process::exit(1);
    }
}

/// Counts the frames that reached the screen, for measure.sh: zgui calls a
/// probe at the end of every frame.
struct FrameCounter;

impl zgui::runtime::FrameProbe for FrameCounter {
    fn frame_ended(&self, window: &zgui::runtime::Window) {
        let presented = window.last_frame_report().is_some_and(|report| {
            matches!(report.outcome, zgui::render::FrameOutcome::Presented(_))
        });
        if presented {
            frame_drawn();
        }
        let surface = window.surface();
        let size = surface.size();
        window_size(
            size.width.0.round() as u32,
            size.height.0.round() as u32,
            surface.scale_factor() as f32,
        );
    }
}

/// The whole window.
fn comrade(options: Options, core_slot: Rc<RefCell<Option<Core>>>) -> impl IntoView {
    // Thread-safe signals, because the core's thread posts closures that
    // write them (they still only run on the UI thread).
    let chats = RwSignal::new(Vec::<ChatItem>::new());
    let messages = RwSignal::new(Vec::<MessageItem>::new());
    let selected = RwSignal::new(None::<String>);

    let ui = ui();
    let core = Core::start(&options, move |event| match event {
        CoreEvent::Chats(list) => {
            let items = chat_items(&list);
            ui.post(move || chats.set(items));
        }
        CoreEvent::Messages(m) => {
            let items = message_items(&m.messages);
            let chat_id = m.chat_id;
            ui.post(move || {
                // The core opens the most recent chat by itself.
                if selected.with_untracked(Option::is_none) {
                    selected.set(Some(chat_id.clone()));
                }
                if selected.with_untracked(|s| s.as_ref() == Some(&chat_id)) {
                    messages.set(items);
                }
            });
        }
        _ => {}
    })
    .unwrap_or_else(|e| {
        eprintln!("comrade-zgui: {e}");
        std::process::exit(1);
    });
    *core_slot.borrow_mut() = Some(core);

    let open_chat: Rc<dyn Fn(String)> = Rc::new(move |id: String| {
        if let Some(core) = core_slot.borrow().as_ref() {
            core.open_chat(&id);
        }
        selected.set(Some(id));
    });

    let list = NodeRef::new();
    follow_the_bottom(list, messages);
    if options.autoscroll {
        autoscroll(list, messages);
    }

    let compose = NodeRef::new();
    let chat_count = Signal::derive_local(move || chats.with(Vec::len));
    let title = move || {
        let id = selected.get()?;
        chats.with(|list| list.iter().find(|c| c.id == id).map(|c| c.title.clone()))
    };

    view! {
        row(class = "app") {
            box(class = "sidebar") {
                VirtualList(
                    count = chat_count,
                    row_size = CHAT_ROW,
                    label = "Chats",
                    class = "chats",
                    row = move |index: usize| chat_row(index, chats, selected, open_chat.clone())
                )
            }
            column(class = "main") {
                row(class = "header") {
                    text {{move || title().unwrap_or_default()}}
                }
                scroll(node_ref = list, class = "messages") {
                    column(class = "messages__list") {
                        for item in move || messages.get(), key = |m: &MessageItem| m.id.clone() {
                            {message(item)}
                        }
                    }
                }
                row(class = "compose-bar") {
                    Input(
                        node_ref = compose,
                        placeholder = "Write a message",
                        class = "compose",
                        on:key_down = move |ev| {
                            // Nothing is sent; Enter only empties the box.
                            if matches!(ev.key, Key::Named(NamedKey::Enter)) {
                                compose.set_value("");
                            }
                        }
                    )
                }
            }
        }
    }
}

/// Keeps the message list at the bottom (the newest) whenever its messages
/// change: when a chat opens, and as older messages load above.
fn follow_the_bottom(list: NodeRef, messages: RwSignal<Vec<MessageItem>>) {
    let effect = RenderEffect::new(move |_| {
        messages.track();
        // Carried out after the next layout, so it sees the new rows; the
        // offset is clamped to the end.
        scroll_list_to(list, f32::MAX);
    });
    on_cleanup_local(move || drop(effect));
}

/// `--autoscroll`: once there are messages, moves the list to
/// `autoscroll_position` every tick.
fn autoscroll(list: NodeRef, messages: RwSignal<Vec<MessageItem>>) {
    let mut started = None;
    let timer = set_interval(AUTOSCROLL_TICK, move || {
        if messages.with_untracked(Vec::is_empty) {
            return;
        }
        let started = *started.get_or_insert_with(Instant::now);
        let position = list.scroll_position();
        let range = position.content_size.height.0 - position.scrollport.height.0;
        scroll_list_to(
            list,
            autoscroll_position(started.elapsed()) * range.max(0.0),
        );
    });
    on_cleanup_local(move || drop(timer));
}

/// Scrolls the message list to `y`, in device pixels from the top.
fn scroll_list_to(list: NodeRef, y: f32) {
    list.scroll_to(
        ScrollTarget::Offset(Point::new(DevicePx(0.0), DevicePx(y))),
        ScrollBehavior::Instant,
    );
}

/// One row of the chat list. The list keys rows by position, so the row
/// reads its chat from the signal and follows it when the list changes.
fn chat_row(
    index: usize,
    chats: RwSignal<Vec<ChatItem>>,
    selected: RwSignal<Option<String>>,
    open_chat: Rc<dyn Fn(String)>,
) -> impl View {
    let id = move || chats.with(|list| list.get(index).map(|c| c.id.clone()));
    view! {
        control(
            class = "chat",
            class:selected = move || {
                let id = id();
                id.is_some() && selected.get() == id
            },
            on:click = move |_| {
                if let Some(id) = id() {
                    open_chat(id);
                }
            }
        ) {
            {move || chats.with(|list| list.get(index).cloned()).map(chat_content)}
        }
    }
}

fn chat_content(chat: ChatItem) -> impl View {
    let unread = (!chat.unread.is_empty()).then(|| view! { text(class = "pill") {{chat.unread}} });
    view! {
        row(class = "chat__line") {
            text(class = "chat__title") {{chat.title}}
            text(class = "chat__time") {{chat.time}}
        }
        row(class = "chat__line") {
            text(class = "chat__preview") {{chat.preview}}
            {unread}
        }
    }
}

fn message(item: MessageItem) -> impl View {
    let header = item.header.map(|h| {
        view! {
            row(class = "message__header") {
                text(class = "message__name", style:color = Some(css_color(h.color))) {{h.name}}
                text(class = "message__time") {{h.time}}
            }
        }
    });
    let paragraphs: Vec<_> = item.paragraphs.into_iter().map(paragraph).collect();
    view! {
        column(class = "message") {
            {header}
            {paragraphs}
        }
    }
}

/// A paragraph: its pieces flow and wrap together, as inline text does.
fn paragraph(pieces: Vec<Piece>) -> impl View {
    let pieces: Vec<_> = pieces.into_iter().map(piece).collect();
    view! { box(class = "paragraph") {{pieces}} }
}

fn piece(piece: Piece) -> impl View {
    let class = classes(&piece.style);
    match piece.style.link {
        Some(url) => Either::Left(view! {
            text(class = class, on:click = move |_| eprintln!("link: {url}")) {{piece.text}}
        }),
        None => Either::Right(view! { text(class = class) {{piece.text}} }),
    }
}

/// The style sheet's classes for a piece's style.
fn classes(style: &Style) -> String {
    [
        (style.bold, "bold"),
        (style.italic, "italic"),
        (style.strike, "strike"),
        (style.code, "code"),
        (style.link.is_some(), "link"),
        (style.mention, "mention"),
        (style.mention_you, "mention-you"),
        (style.dim, "dim"),
    ]
    .into_iter()
    .filter_map(|(on, class)| on.then_some(class))
    .collect::<Vec<_>>()
    .join(" ")
}

fn css_color(Rgb(r, g, b): Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Plain styling in the shared palette, so it looks like the other
/// prototypes rather than like zgui-ui's theme. The `--zui-*` variables
/// are the few that zgui-ui's `Input` reads.
fn style_sheet() -> String {
    let c = css_color;
    format!(
        "
:root {{
    background-color: {background};
    color: {text};
    font-family: sans-serif;
    font-size: 14px;
    line-height: 20px;
    --zui-color-input: transparent;
    --zui-color-ring: transparent;
    --zui-color-foreground: {text};
    --zui-color-muted-foreground: {dim};
    --zui-radius-md: 8px;
    --zui-type-family-sans: sans-serif;
    --zui-type-size-sm: 14px;
    --zui-type-leading-sm: 20px;
}}
.app {{ width: 100%; height: 100%; }}

.sidebar {{ width: 320px; flex: none; background-color: {sidebar}; }}
.chats {{ height: 100%; }}
.chat {{
    height: 100%;
    display: flex;
    flex-direction: column;
    justify-content: center;
    gap: 2px;
    padding: 0 14px;
    cursor: pointer;
}}
.chat.selected {{ background-color: {selected}; }}
.chat__line {{ gap: 8px; align-items: center; }}
.chat__title, .chat__preview {{
    flex: 1;
    min-width: 0;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}}
.chat__title {{ font-weight: 700; }}
.chat__time, .chat__preview {{ color: {dim}; }}
.chat__time {{ flex: none; font-size: 12px; }}
.pill {{
    flex: none;
    padding: 0 7px;
    border-radius: 9px;
    background-color: {unread};
    color: {on_accent};
    font-size: 12px;
    font-weight: 700;
    line-height: 18px;
}}

.main {{ flex: 1; min-width: 0; }}
.header {{
    flex: none;
    height: 48px;
    padding: 0 20px;
    align-items: center;
    border-bottom: 1px solid {selected};
    font-size: 16px;
    font-weight: 700;
}}
.messages {{ flex: 1; min-height: 0; }}
.messages__list {{ padding: 4px 20px 12px; }}
.message__header {{ gap: 8px; align-items: baseline; margin-top: 12px; }}
.message__name {{ font-weight: 700; }}
.message__time {{ color: {dim}; font-size: 12px; }}
.paragraph {{ min-height: 20px; white-space: pre-wrap; overflow-wrap: anywhere; }}

.bold {{ font-weight: 700; }}
.italic {{ font-style: italic; }}
.strike {{ text-decoration: line-through; }}
.code {{ font-family: monospace; color: {code}; background-color: {code_background}; }}
/* An inline-block, because zgui hit-tests a paragraph's lines as a whole:
   a click on a plain inline piece goes to the paragraph. The catch is that
   a link no longer breaks across lines. */
.link {{ display: inline-block; color: {link}; text-decoration: underline; cursor: pointer; }}
.link.strike {{ text-decoration: underline line-through; }}
.mention {{ color: {accent}; font-weight: 700; }}
.mention-you {{ color: {on_accent}; background-color: {accent}; font-weight: 700; }}
.dim {{ color: {dim}; }}

.compose-bar {{ flex: none; padding: 12px 20px 16px; }}
/* Two classes, to win over the field's own sheet. */
.compose-bar .compose {{ height: 40px; background-color: {selected}; }}
",
        background = c(colors::BACKGROUND),
        sidebar = c(colors::SIDEBAR),
        selected = c(colors::SELECTED),
        text = c(colors::TEXT),
        dim = c(colors::DIM),
        accent = c(colors::ACCENT),
        link = c(colors::LINK),
        code = c(colors::CODE),
        code_background = c(colors::CODE_BACKGROUND),
        on_accent = c(colors::ON_ACCENT),
        unread = c(colors::UNREAD),
    )
}
