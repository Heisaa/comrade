//! comrade's window in iced 0.14, as a prototype: see ../README.md for what
//! it shows and how it's measured.
//!
//! The message list isn't virtual: iced 0.14 has no virtual list. A
//! `scrollable` lays out all of its content, and the `sensor` widget only
//! reports rows that have already been laid out, so there's no way to build
//! just the rows on screen without measuring the rest. The cheapest honest
//! option is a widget per message, built once per load of the chat inside
//! `lazy`, which keeps the widgets from one update to the next while the
//! messages don't change. Every update still lays out every message, but
//! that's cheap when nothing changed (the text was shaped once and is
//! reused), and drawing skips what's off screen.
//!
//! The renderer is picked by iced at start from `ICED_BACKEND`: `wgpu` or
//! `tiny-skia`. Without it, iced tries wgpu and falls back to tiny-skia;
//! with it, there's no fallback: if that renderer can't start, iced exits
//! with an error. wgpu reads `WGPU_BACKEND` (`vulkan`, `gl`) too.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use comrade_proto::{
    AUTOSCROLL_TICK, ChatItem, Core, CoreEvent, MessageItem, Options, Piece, Rgb,
    autoscroll_position, chat_items, colors, frame_drawn, message_items, window_size,
};
use iced::advanced::widget::Tree;
use iced::advanced::{Layout, Widget, layout, renderer};
use iced::font::{Style as FontStyle, Weight};
use iced::futures::channel::mpsc;
use iced::theme::Palette;
use iced::widget::operation::{RelativeOffset, snap_to};
use iced::widget::text::{Span, Wrapping};
use iced::widget::{
    Id, Text, button, column, container, lazy, rich_text, row, scrollable, span, text, text_input,
};
use iced::{
    Border, Center, Color, Element, Fill, Font, Length, Padding, Rectangle, Size, Subscription,
    Task, Theme, event, mouse, window,
};

const BOLD: Font = Font {
    weight: Weight::Bold,
    ..Font::DEFAULT
};

fn main() -> iced::Result {
    let options = Options::from_args();
    use_desktop_fonts();
    let (width, height) = options.window;
    iced::application(move || App::boot(&options), App::update, App::view)
        .title("comrade (iced)")
        .window(iced::window::Settings {
            size: iced::Size::new(width as f32, height as f32),
            // The app ID a window manager matches windows by (Wayland's
            // app_id, X11's WM_CLASS); iced sends none unless told.
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: "comrade-iced".into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .settings(iced::Settings {
            default_text_size: iced::Pixels(14.0),
            ..Default::default()
        })
        .theme(theme())
        .subscription(App::subscription)
        .run()
}

/// iced's text engine, cosmic-text, doesn't ask fontconfig for the desktop's
/// fonts: it looks for "Open Sans" and "Noto Sans Mono" by name, and when
/// they're missing it takes the first font of the right weight it finds,
/// which can make bold text monospace. Use the fonts fontconfig picks, as the
/// other toolkits do.
fn use_desktop_fonts() {
    let family = |pattern| {
        let output = std::process::Command::new("fc-match")
            .args(["-f", "%{family[0]}", pattern])
            .output()
            .ok()?;
        let name = String::from_utf8(output.stdout).ok()?;
        (output.status.success() && !name.is_empty()).then_some(name)
    };
    let mut fonts = iced::advanced::graphics::text::font_system()
        .write()
        .expect("the font system");
    let fonts = fonts.raw().db_mut();
    if let Some(name) = family("sans-serif") {
        fonts.set_sans_serif_family(name);
    }
    if let Some(name) = family("monospace") {
        fonts.set_monospace_family(name);
    }
}

struct App {
    core: Core,
    autoscroll: bool,
    chats: Versioned<Vec<ChatItem>>,
    /// The open chat. None until the core opens the most recent one.
    selected: Option<String>,
    messages: Versioned<Vec<MessageItem>>,
    draft: String,
    /// When `--autoscroll` started: once the first messages were on screen.
    scrolling_since: Option<Instant>,
    /// The window's size in logical pixels and its scale factor, for
    /// measure.sh.
    window: Size,
    scale: Option<f32>,
}

#[derive(Clone)]
enum Message {
    Chats(Arc<Vec<ChatItem>>),
    /// A chat's ID and its messages, oldest first.
    Messages(String, Arc<Vec<MessageItem>>),
    Open(String),
    Link(String),
    Draft(String),
    Send,
    Tick(Instant),
    WindowOpened(window::Id, Size),
    Resized(Size),
    Rescaled(f32),
}

/// Data that `lazy` builds widgets from. Only the version is hashed, so
/// telling whether it changed costs nothing.
#[derive(Clone, Default)]
struct Versioned<T> {
    version: u64,
    data: Arc<T>,
}

impl<T> Versioned<T> {
    fn replace(&mut self, data: Arc<T>) {
        self.version += 1;
        self.data = data;
    }
}

impl<T> Hash for Versioned<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.version.hash(state);
    }
}

impl App {
    fn boot(options: &Options) -> (Self, Task<Message>) {
        // The core calls this on one of its threads: turn its events into
        // what to draw there, off the UI thread, and send that over.
        let (sender, receiver) = mpsc::unbounded();
        let core = Core::start(options, move |event| {
            let message = match event {
                CoreEvent::Chats(chats) => Message::Chats(Arc::new(chat_items(&chats))),
                CoreEvent::Messages(m) => {
                    Message::Messages(m.chat_id, Arc::new(message_items(&m.messages)))
                }
                _ => return,
            };
            let _ = sender.unbounded_send(message);
        })
        .unwrap_or_else(|e| {
            eprintln!("comrade-iced: {e}");
            std::process::exit(1);
        });
        let app = Self {
            core,
            autoscroll: options.autoscroll,
            chats: Versioned::default(),
            selected: None,
            messages: Versioned::default(),
            draft: String::new(),
            scrolling_since: None,
            window: Size::ZERO,
            scale: None,
        };
        (app, Task::stream(receiver))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Chats(chats) => self.chats.replace(chats),
            Message::Messages(chat_id, items) => {
                // The core opens the most recent chat by itself: follow it.
                let selected = self.selected.get_or_insert_with(|| chat_id.clone());
                if *selected != chat_id {
                    return Task::none();
                }
                if self.autoscroll && self.scrolling_since.is_none() && !items.is_empty() {
                    self.scrolling_since = Some(Instant::now());
                }
                self.messages.replace(items);
            }
            Message::Open(chat_id) => {
                if self.selected.as_ref() == Some(&chat_id) {
                    return Task::none();
                }
                self.core.open_chat(&chat_id);
                self.selected = Some(chat_id);
                // Not the old chat's messages under the new chat's title.
                self.messages.replace(Arc::default());
                return scroll_messages(1.0);
            }
            Message::Link(url) => eprintln!("link: {url}"),
            Message::Draft(draft) => self.draft = draft,
            Message::Send => self.draft.clear(),
            Message::Tick(now) => {
                if let Some(since) = self.scrolling_since {
                    return scroll_messages(autoscroll_position(now - since));
                }
            }
            // The scale isn't in the window's events until it changes.
            Message::WindowOpened(id, size) => {
                self.window = size;
                return window::scale_factor(id).map(Message::Rescaled);
            }
            Message::Resized(size) => {
                self.window = size;
                self.report_window();
            }
            Message::Rescaled(scale) => {
                self.scale = Some(scale);
                self.report_window();
            }
        }
        Task::none()
    }

    fn report_window(&self) {
        if let Some(scale) = self.scale {
            window_size(
                (self.window.width * scale).round() as u32,
                (self.window.height * scale).round() as u32,
                scale,
            );
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        // No timer at all unless autoscrolling, so idle stays idle.
        let ticks = if self.scrolling_since.is_some() {
            iced::time::every(AUTOSCROLL_TICK).map(Message::Tick)
        } else {
            Subscription::none()
        };
        let window = event::listen_with(|event, _status, id| match event {
            iced::Event::Window(window::Event::Opened { size, .. }) => {
                Some(Message::WindowOpened(id, size))
            }
            iced::Event::Window(window::Event::Resized(size)) => Some(Message::Resized(size)),
            iced::Event::Window(window::Event::Rescaled(scale)) => Some(Message::Rescaled(scale)),
            _ => None,
        });
        Subscription::batch([ticks, window])
    }

    fn view(&self) -> Element<'_, Message> {
        let chats = lazy(
            (self.chats.clone(), self.selected.clone()),
            |(chats, selected)| chat_list(&chats.data, selected.as_deref()),
        );
        let sidebar = container(scrollable(chats).height(Fill))
            .width(320)
            .height(Fill)
            .style(|_| container::background(rgb(colors::SIDEBAR)));

        let title = self
            .selected
            .as_ref()
            .and_then(|id| self.chats.data.iter().find(|c| &c.id == id))
            .map_or("", |c| c.title.as_str());
        let header = container(
            row![
                text(title).font(BOLD).size(16).width(Fill),
                Element::from(FrameCounter)
            ]
            .align_y(Center),
        )
        .padding([14, 20])
        .width(Fill)
        .style(|_| container::background(rgb(colors::SIDEBAR)));

        // Anchored to the bottom: the scroll offset counts from the newest
        // message, so the list starts there and stays put when older ones
        // load above.
        let messages = scrollable(lazy(self.messages.clone(), |messages| {
            message_list(&messages.data)
        }))
        .id(MESSAGES)
        .anchor_bottom()
        .width(Fill)
        .height(Fill);

        let compose = container(
            text_input("Write a message", &self.draft)
                .on_input(Message::Draft)
                .on_submit(Message::Send)
                .padding(10)
                .style(compose_style),
        )
        .padding([12, 20]);

        row![sidebar, column![header, messages, compose]].into()
    }
}

const MESSAGES: Id = Id::new("messages");

/// Scrolls the message list to `position`: 1.0 is the newest message, 0.0
/// the oldest. The list is anchored to the bottom, where its offsets start.
fn scroll_messages(position: f32) -> Task<Message> {
    snap_to(
        MESSAGES,
        RelativeOffset {
            x: None,
            y: Some(1.0 - position),
        },
    )
}

fn chat_list(chats: &[ChatItem], selected: Option<&str>) -> Element<'static, Message> {
    column(
        chats
            .iter()
            .map(|chat| chat_row(chat, selected == Some(chat.id.as_str()))),
    )
    .into()
}

fn chat_row(chat: &ChatItem, selected: bool) -> Element<'static, Message> {
    let top = row![
        one_line(text(chat.title.clone()).font(BOLD)),
        text(chat.time.clone()).size(12).color(rgb(colors::DIM)),
    ]
    .spacing(8)
    .align_y(Center);
    let preview = chat.preview.lines().next().unwrap_or_default().to_owned();
    let mut bottom = row![one_line(text(preview).color(rgb(colors::DIM)))]
        .spacing(8)
        .align_y(Center);
    if !chat.unread.is_empty() {
        let pill = container(
            text(chat.unread.clone())
                .size(12)
                .font(BOLD)
                .color(rgb(colors::ON_ACCENT)),
        )
        .padding([1, 7])
        .style(|_| container::Style {
            background: Some(rgb(colors::UNREAD).into()),
            border: Border::default().rounded(9),
            ..Default::default()
        });
        bottom = bottom.push(pill);
    }
    button(column![top, bottom].spacing(3))
        .on_press(Message::Open(chat.id.clone()))
        .width(Fill)
        .padding([8, 14])
        .style(move |_, status| button::Style {
            background: match (selected, status) {
                (true, _) => Some(rgb(colors::SELECTED).into()),
                (false, button::Status::Hovered | button::Status::Pressed) => {
                    Some(rgb(colors::SELECTED).scale_alpha(0.5).into())
                }
                (false, _) => None,
            },
            text_color: rgb(colors::TEXT),
            ..Default::default()
        })
        .into()
}

/// A line of text cut off at the edge instead of wrapped (iced can't
/// ellipsize).
fn one_line(text: Text<'static>) -> Element<'static, Message> {
    container(text.wrapping(Wrapping::None))
        .width(Fill)
        .clip(true)
        .into()
}

fn message_list(messages: &[MessageItem]) -> Element<'static, Message> {
    column(messages.iter().map(message))
        .padding([10, 0])
        .width(Fill)
        .into()
}

/// A message is one rich text: the header line, if any, then a line per
/// paragraph. One widget per message keeps the tree small.
fn message(item: &MessageItem) -> Element<'static, Message> {
    let mut lines: Vec<Vec<Span<'static, String>>> = Vec::new();
    if let Some(header) = &item.header {
        lines.push(vec![
            span(header.name.clone())
                .font(BOLD)
                .color(rgb(header.color)),
            span(format!("  {}", header.time))
                .size(12)
                .color(rgb(colors::DIM)),
        ]);
    }
    lines.extend(
        item.paragraphs
            .iter()
            .map(|paragraph| paragraph.iter().map(piece).collect()),
    );
    let mut spans = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        if i > 0 {
            spans.push(span("\n"));
        }
        spans.extend(line);
    }
    // A gap above each sender's run of messages.
    let top = if item.header.is_some() { 12.0 } else { 2.0 };
    container(rich_text(spans).on_link_click(Message::Link))
        .padding(Padding {
            top,
            right: 20.0,
            bottom: 2.0,
            left: 20.0,
        })
        .width(Fill)
        .into()
}

fn piece(piece: &Piece) -> Span<'static, String> {
    let style = &piece.style;
    let mut font = if style.code {
        Font::MONOSPACE
    } else {
        Font::DEFAULT
    };
    if style.bold || style.mention || style.mention_you {
        font.weight = Weight::Bold;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }
    let color = if style.mention_you {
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
    let mut span = span(piece.text.clone())
        .font(font)
        .color(rgb(color))
        .underline(style.link.is_some())
        .strikethrough(style.strike)
        .link_maybe(style.link.clone());
    if let Some(background) = background {
        span = span
            .background(rgb(background))
            .border(Border::default().rounded(3));
    }
    span
}

fn compose_style(_: &Theme, _: text_input::Status) -> text_input::Style {
    text_input::Style {
        background: rgb(colors::SELECTED).into(),
        border: Border::default().rounded(6),
        icon: rgb(colors::DIM),
        placeholder: rgb(colors::DIM),
        value: rgb(colors::TEXT),
        selection: rgb(colors::ACCENT).scale_alpha(0.4),
    }
}

fn theme() -> Theme {
    Theme::custom(
        "comrade",
        Palette {
            background: rgb(colors::BACKGROUND),
            text: rgb(colors::TEXT),
            primary: rgb(colors::ACCENT),
            success: rgb(colors::NAMES[0]),
            warning: rgb(colors::NAMES[1]),
            danger: rgb(colors::UNREAD),
        },
    )
}

/// Draws nothing, but iced draws it with every frame (it's in the header,
/// always on screen), so it counts the frames for measure.sh.
struct FrameCounter;

impl<Message, Theme, Renderer: iced::advanced::Renderer> Widget<Message, Theme, Renderer>
    for FrameCounter
{
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(1.0), Length::Fixed(1.0))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        _limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(Size::new(1.0, 1.0))
    }

    fn draw(
        &self,
        _tree: &Tree,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        frame_drawn();
    }
}

impl<Message, Theme, Renderer: iced::advanced::Renderer> From<FrameCounter>
    for Element<'_, Message, Theme, Renderer>
{
    fn from(counter: FrameCounter) -> Self {
        Element::new(counter)
    }
}

fn rgb(Rgb(r, g, b): Rgb) -> Color {
    Color::from_rgb8(r, g, b)
}
