//! comrade's window in GPUI, Zed's UI framework, drawn from `comrade-proto`'s
//! data; see ../README.md for what every prototype shows.
//!
//! What it uses of GPUI (as Zed's main branch has it, from the `gpui-pre`
//! snapshot; see Cargo.toml):
//! - On Linux it draws with wgpu (Vulkan, or GL), and only when something
//!   has changed.
//! - The messages are a `list`, GPUI's virtual list of rows of any height:
//!   only the rows on screen, and `OVERDRAW` around them, are built and
//!   measured. The others count as `ESTIMATED_MESSAGE` tall until they're
//!   first shown, so the scroll range is approximate, as in Slint.
//!   (`ListState::measure_all` would measure every message once instead.)
//!   GPUI forgets the estimates when the list's width changes, so they're
//!   set again then.
//!   It follows the newest message until you scroll up, and again once
//!   you're back at the bottom.
//! - GPUI's lists draw no scroll bar (Zed draws its own): the thumb here
//!   shows where you are, but can't be dragged.
//! - The chat list is a `uniform_list`: virtual too, rows of one height.
//! - Rich text is a `StyledText` per paragraph with a `TextRun` per piece
//!   (font, colour, background, underline, strikethrough), wrapped in an
//!   `InteractiveText` that reports clicks on the links' ranges when the
//!   paragraph has links.
//! - GPUI rebuilds the elements of the rows on screen every frame it draws;
//!   shaped text is cached from one frame to the next.
//! - GPUI has no text input: Zed's editor is its own crate. The compose box
//!   here takes typed characters, Backspace and Enter, and nothing else (no
//!   cursor movement, selection, clipboard or input method). GPUI's
//!   examples/input.rs is a full one in about 700 lines, and gpui-component
//!   has one.
//! - Message text can't be selected: `StyledText` doesn't do selection.
//! - GPUI draws an unfocused window at 30 fps at most, and one in low-power
//!   mode too. Both are turned off here, so that `measure.sh` compares it at
//!   the same frame rate as the others whichever window has focus.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use comrade_proto::{
    AUTOSCROLL_TICK, ChatItem, Core, CoreEvent, MessageItem, Options, Piece, Rgb,
    autoscroll_position, chat_items, colors, frame_drawn, message_items, window_size,
};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, ElementId, FocusHandle, FollowMode, FontStyle,
    FontWeight, Hsla, InteractiveText, KeyDownEvent, ListAlignment, ListOffset, ListState, Pixels,
    SharedString, StrikethroughStyle, StyledText, Task, TextRun, TitlebarOptions, UnderlineStyle,
    Window, WindowBounds, WindowOptions, canvas, div, font, list, point, prelude::*, px, size,
    uniform_list,
};

/// How far above and below the screen the message list builds rows, so
/// they're measured before they scroll in.
const OVERDRAW: f32 = 200.0;
/// The height a message counts as until it has been on screen.
const ESTIMATED_MESSAGE: f32 = 48.0;

fn main() {
    let options = Options::from_args();
    let fonts = Fonts::from_fontconfig();
    // The core starts with the window but lives here, so that closing the
    // window can drop it, which deletes its copy of the data.
    let core: Rc<RefCell<Option<Core>>> = Rc::default();
    gpui_platform::application().run(move |cx: &mut App| {
        let (width, height) = options.window;
        let bounds = Bounds::centered(None, size(px(width as f32), px(height as f32)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("comrade (gpui)".into()),
                    ..Default::default()
                }),
                app_id: Some("comrade-gpui".into()),
                inactive_frame_interval: None,
                low_power_frame_interval: None,
                ..Default::default()
            },
            {
                let core = core.clone();
                move |_window, cx| cx.new(|cx| Comrade::new(&options, fonts, core, cx))
            },
        );
        cx.spawn(async move |_| {
            if let Err(e) = window.await {
                eprintln!("comrade-gpui: {e:#}");
                std::process::exit(1);
            }
        })
        .detach();
        cx.on_window_closed(move |cx, _| {
            drop(core.borrow_mut().take());
            cx.quit();
        })
        .detach();
    });
}

/// The desktop's fonts, by name. GPUI resolves families by name only, and
/// its default UI font on Linux is Zed's own (IBM Plex Sans), so ask
/// fontconfig for the desktop's, as the iced prototype does.
#[derive(Clone)]
struct Fonts {
    sans: SharedString,
    mono: SharedString,
}

impl Fonts {
    fn from_fontconfig() -> Self {
        let family = |pattern: &str| -> Option<SharedString> {
            let output = std::process::Command::new("fc-match")
                .args(["-f", "%{family[0]}", pattern])
                .output()
                .ok()?;
            let name = String::from_utf8(output.stdout).ok()?;
            (output.status.success() && !name.is_empty()).then(|| name.into())
        };
        Self {
            sans: family("sans-serif").unwrap_or_else(|| ".SystemUIFont".into()),
            mono: family("monospace").unwrap_or_else(|| ".ZedMono".into()),
        }
    }
}

/// What the core's thread sends over, already turned into what to draw.
enum Update {
    Chats(Vec<ChatItem>),
    /// A chat's ID and its messages, oldest first.
    Messages(String, Vec<MessageItem>),
}

/// The window's root view.
struct Comrade {
    core: Rc<RefCell<Option<Core>>>,
    fonts: Fonts,
    autoscroll: bool,
    chats: Arc<Vec<ChatItem>>,
    /// The open chat. None until the core opens the most recent one.
    selected: Option<String>,
    messages: Arc<Vec<MessageItem>>,
    list: ListState,
    /// The list's width when the estimated heights were last set: GPUI
    /// forgets them when the width changes.
    estimated_at: Pixels,
    draft: String,
    compose: FocusHandle,
    /// The `--autoscroll` timer, once the first messages are on screen.
    scrolling: Option<Task<()>>,
}

impl Comrade {
    fn new(
        options: &Options,
        fonts: Fonts,
        core: Rc<RefCell<Option<Core>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        // The core calls this on one of its threads: turn its events into
        // what to draw there, off the UI thread, and send that over.
        let (sender, mut receiver) = mpsc::unbounded();
        let started = Core::start(options, move |event| {
            let update = match event {
                CoreEvent::Chats(chats) => Update::Chats(chat_items(&chats)),
                CoreEvent::Messages(m) => Update::Messages(m.chat_id, message_items(&m.messages)),
                _ => return,
            };
            let _ = sender.unbounded_send(update);
        });
        match started {
            Ok(started) => *core.borrow_mut() = Some(started),
            Err(e) => {
                eprintln!("comrade-gpui: {e}");
                std::process::exit(1);
            }
        }
        cx.spawn(async move |this, cx| {
            while let Some(update) = receiver.next().await {
                if this.update(cx, |view, cx| view.apply(update, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        let list = ListState::new(0, ListAlignment::Bottom, px(OVERDRAW));
        list.set_follow_mode(FollowMode::Tail);
        Self {
            core,
            fonts,
            autoscroll: options.autoscroll,
            chats: Arc::default(),
            selected: None,
            messages: Arc::default(),
            list,
            estimated_at: px(0.0),
            draft: String::new(),
            compose: cx.focus_handle(),
            scrolling: None,
        }
    }

    fn apply(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Chats(chats) => self.chats = Arc::new(chats),
            Update::Messages(chat_id, items) => {
                match self.selected.as_deref() {
                    // The core opens the most recent chat by itself.
                    None => self.selected = Some(chat_id),
                    // The user has opened another chat since.
                    Some(id) if id != chat_id => return,
                    Some(_) => {}
                }
                self.show(Arc::new(items));
                if self.autoscroll && self.scrolling.is_none() && !self.messages.is_empty() {
                    self.start_autoscroll(cx);
                }
            }
        }
        cx.notify();
    }

    /// Shows a new list of the open chat's messages. When older ones were
    /// loaded above, the message at the top of the screen stays there.
    fn show(&mut self, items: Arc<Vec<MessageItem>>) {
        let loaded_above = self
            .messages
            .first()
            .and_then(|first| items.iter().position(|m| m.id == first.id));
        self.messages = items;
        self.estimate_heights(loaded_above.unwrap_or(0));
    }

    /// Gives every message the estimated height until it's next on screen,
    /// and keeps the scroll position, `added_above` messages further down.
    fn estimate_heights(&mut self, added_above: usize) {
        let top = self.list.logical_scroll_top();
        let following = self.list.is_following_tail();
        self.list
            .reset_with_uniform_height(self.messages.len(), px(ESTIMATED_MESSAGE));
        self.estimated_at = self.list.viewport_bounds().size.width;
        if !following {
            self.list.scroll_to(ListOffset {
                item_ix: top.item_ix + added_above,
                offset_in_item: top.offset_in_item,
            });
        }
    }

    fn open(&mut self, chat_id: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&chat_id) {
            return;
        }
        if let Some(core) = self.core.borrow().as_ref() {
            core.open_chat(&chat_id);
        }
        self.selected = Some(chat_id);
        // Not the old chat's messages under the new chat's title.
        self.messages = Arc::default();
        self.list.reset(0);
        self.list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    /// `--autoscroll`: moves the list to `autoscroll_position` every tick.
    fn start_autoscroll(&mut self, cx: &mut Context<Self>) {
        let started = Instant::now();
        self.scrolling = Some(cx.spawn(async move |this, cx| {
            let mut next = Instant::now();
            loop {
                // A steady rate, without catching up on ticks it missed.
                next = (next + AUTOSCROLL_TICK).max(Instant::now());
                let wait = next.saturating_duration_since(Instant::now());
                cx.background_executor().timer(wait).await;
                let position = autoscroll_position(started.elapsed());
                let moved = this.update(cx, |view, cx| {
                    // 0.0 is the oldest message at the top, 1.0 the newest
                    // at the bottom.
                    let range = view.list.max_offset_for_scrollbar().y;
                    view.list
                        .set_offset_from_scrollbar(point(px(0.0), -(range * position)));
                    cx.notify();
                });
                if moved.is_err() {
                    break;
                }
            }
        }));
    }

    fn type_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        match key.key.as_str() {
            // Nothing is sent.
            "enter" => self.draft.clear(),
            "backspace" => {
                self.draft.pop();
            }
            _ => {
                let m = &key.modifiers;
                if m.control || m.alt || m.platform {
                    return;
                }
                let Some(text) = &key.key_char else { return };
                self.draft.push_str(text);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// GPUI's lists draw no scroll bar (Zed draws its own), so this draws
    /// the thumb, from where the list was at its last layout. It can't be
    /// dragged.
    fn scroll_thumb(&self) -> Option<impl IntoElement + use<>> {
        let screen = self.list.viewport_bounds().size.height;
        let range = self.list.max_offset_for_scrollbar().y;
        if range <= px(0.0) || screen <= px(0.0) {
            return None;
        }
        let scrolled = -self.list.scroll_px_offset_for_scrollbar().y;
        let height = (screen * (screen / (screen + range))).max(px(24.0));
        let top = (screen - height) * (scrolled / range).clamp(0.0, 1.0);
        Some(
            div()
                .absolute()
                .top(top)
                .right(px(2.0))
                .w(px(6.0))
                .h(height)
                .rounded(px(3.0))
                .bg(color(colors::SELECTED)),
        )
    }

    fn chat_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let chat = &self.chats[ix];
        let selected = self.selected.as_deref() == Some(chat.id.as_str());
        let preview = chat.preview.lines().next().unwrap_or_default().to_owned();
        let mut bottom = div().flex().items_center().gap_2().child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(color(colors::DIM))
                .child(preview),
        );
        if !chat.unread.is_empty() {
            bottom = bottom.child(
                div()
                    .flex_none()
                    .px(px(7.0))
                    .rounded(px(9.0))
                    .bg(color(colors::UNREAD))
                    .text_size(px(12.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(color(colors::ON_ACCENT))
                    .child(chat.unread.clone()),
            );
        }
        let id = chat.id.clone();
        div()
            .id(ix)
            .w_full()
            .px(px(14.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .cursor_pointer()
            .when(selected, |row| row.bg(color(colors::SELECTED)))
            .when(!selected, |row| {
                row.hover(|style| style.bg(color(colors::SELECTED).opacity(0.5)))
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.open(id.clone(), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::BOLD)
                            .child(chat.title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.0))
                            .text_color(color(colors::DIM))
                            .child(chat.time.clone()),
                    ),
            )
            .child(bottom)
            .into_any_element()
    }
}

impl Render for Comrade {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The list was laid out at a new width (the first time, or the
        // window was resized), which made it forget the estimated heights.
        if self.list.viewport_bounds().size.width != self.estimated_at {
            self.estimate_heights(0);
        }

        let sidebar = div()
            .flex_none()
            .w(px(320.0))
            .h_full()
            .bg(color(colors::SIDEBAR))
            .child(
                uniform_list(
                    "chats",
                    self.chats.len(),
                    cx.processor(|this, range: Range<usize>, _window, cx| {
                        range.map(|ix| this.chat_row(ix, cx)).collect::<Vec<_>>()
                    }),
                )
                .size_full(),
            );

        let title = self
            .selected
            .as_ref()
            .and_then(|id| self.chats.iter().find(|c| &c.id == id))
            .map_or(SharedString::default(), |c| c.title.clone().into());
        let header = div()
            .flex_none()
            .px(px(20.0))
            .py(px(14.0))
            .bg(color(colors::SIDEBAR))
            .text_size(px(16.0))
            .font_weight(FontWeight::BOLD)
            .child(title);

        let messages = {
            let items = self.messages.clone();
            let fonts = self.fonts.clone();
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    list(self.list.clone(), move |ix, _window, _cx| {
                        match items.get(ix) {
                            Some(item) => message(ix, item, &fonts),
                            None => div().into_any_element(),
                        }
                    })
                    .size_full()
                    .py(px(10.0)),
                )
                .children(self.scroll_thumb())
        };

        let focused = self.compose.is_focused(window);
        let caret = || div().w(px(1.0)).h(px(18.0)).bg(color(colors::TEXT));
        let field = if self.draft.is_empty() {
            div()
                .flex()
                .items_center()
                .when(focused, |field| field.child(caret()))
                .child(
                    div()
                        .text_color(color(colors::DIM))
                        .child("Write a message"),
                )
        } else {
            div()
                .flex()
                .items_center()
                .child(self.draft.clone())
                .when(focused, |field| field.child(caret()))
        };
        let compose = div()
            .flex_none()
            .px(px(20.0))
            .pt(px(12.0))
            .pb(px(16.0))
            .child(
                div()
                    .id("compose")
                    .track_focus(&self.compose)
                    .cursor_text()
                    .bg(color(colors::SELECTED))
                    .rounded(px(6.0))
                    .p(px(10.0))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        window.focus(&this.compose, cx);
                    }))
                    .on_key_down(cx.listener(Self::type_key))
                    .child(field),
            );

        // Painted with every frame, to count them for measure.sh.
        let frame_counter = canvas(
            |_, _, _| (),
            |_, _, window, _| {
                frame_drawn();
                let scale = window.scale_factor();
                let size = window.viewport_size();
                window_size(
                    (size.width.as_f32() * scale).round() as u32,
                    (size.height.as_f32() * scale).round() as u32,
                    scale,
                );
            },
        )
        .absolute()
        .size(px(1.0));

        div()
            .size_full()
            .flex()
            .bg(color(colors::BACKGROUND))
            .text_color(color(colors::TEXT))
            .font_family(self.fonts.sans.clone())
            .text_size(px(14.0))
            .line_height(px(20.0))
            .child(frame_counter)
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(messages)
                    .child(compose),
            )
    }
}

/// One message: the header line, if any, then a block per paragraph.
fn message(ix: usize, item: &MessageItem, fonts: &Fonts) -> AnyElement {
    // A gap above each sender's run of messages.
    let top = if item.header.is_some() { 12.0 } else { 2.0 };
    let mut row = div()
        .w_full()
        .px(px(20.0))
        .pt(px(top))
        .pb(px(2.0))
        .flex()
        .flex_col();
    if let Some(header) = &item.header {
        row = row.child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.0))
                .child(
                    div()
                        .font_weight(FontWeight::BOLD)
                        .text_color(color(header.color))
                        .child(header.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(color(colors::DIM))
                        .child(header.time.clone()),
                ),
        );
    }
    for (p, pieces) in item.paragraphs.iter().enumerate() {
        row = row.child(paragraph(ix, p, pieces, fonts));
    }
    row.into_any_element()
}

/// A paragraph is one `StyledText`, wrapped to the width, with a run per
/// piece. An empty one is a blank line.
fn paragraph(ix: usize, p: usize, pieces: &[Piece], fonts: &Fonts) -> AnyElement {
    let mut text = String::new();
    let mut runs = Vec::with_capacity(pieces.len());
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    for piece in pieces.iter().filter(|piece| !piece.text.is_empty()) {
        let start = text.len();
        text.push_str(&piece.text);
        runs.push(run(piece, fonts));
        if let Some(url) = &piece.style.link {
            links.push((start..text.len(), url.clone()));
        }
    }
    if text.is_empty() {
        return div().h(px(20.0)).into_any_element();
    }
    let styled = StyledText::new(text).with_runs(runs);
    if links.is_empty() {
        return styled.into_any_element();
    }
    let (ranges, urls): (Vec<_>, Vec<_>) = links.into_iter().unzip();
    // Unique within the list, which gives its rows no IDs of their own.
    let id = ElementId::NamedInteger("text".into(), ((ix as u64) << 16) | p as u64);
    InteractiveText::new(id, styled)
        .on_click(ranges, move |i, _window, _cx| {
            eprintln!("link: {}", urls[i])
        })
        .into_any_element()
}

fn run(piece: &Piece, fonts: &Fonts) -> TextRun {
    let style = &piece.style;
    let mut font = font(if style.code {
        fonts.mono.clone()
    } else {
        fonts.sans.clone()
    });
    if style.bold || style.mention || style.mention_you {
        font.weight = FontWeight::BOLD;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }
    let text = if style.mention_you {
        colors::ON_ACCENT
    } else if style.mention {
        colors::ACCENT
    } else if style.link.is_some() {
        colors::LINK
    } else if style.code {
        colors::CODE
    } else if style.dim {
        colors::DIM
    } else {
        colors::TEXT
    };
    let background = if style.mention_you {
        Some(colors::ACCENT)
    } else if style.code {
        Some(colors::CODE_BACKGROUND)
    } else {
        None
    };
    TextRun {
        len: piece.text.len(),
        font,
        color: color(text),
        background_color: background.map(color),
        underline: style.link.is_some().then_some(UnderlineStyle {
            thickness: px(1.0),
            color: None,
            wavy: false,
        }),
        strikethrough: style.strike.then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: None,
        }),
    }
}

fn color(Rgb(r, g, b): Rgb) -> Hsla {
    gpui::rgb(u32::from_be_bytes([0, r, g, b])).into()
}
