//! comrade's GUI prototype in Slint: the window is in ui/app.slint, this
//! feeds it. `SLINT_BACKEND=winit-software` or `winit-femtovg` picks the
//! renderer (Slint reads it itself).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use comrade_proto::{
    AUTOSCROLL_TICK, ChatItem, Core, CoreEvent, MessageItem, Options, Piece, Rgb, Style,
    autoscroll_position, chat_items, colors, frame_drawn, message_items, window_size,
};
use slint::{ComponentHandle, Model, ModelRc, StyledText, Timer, TimerMode, VecModel};

slint::include_modules!();

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::from_args();
    let ui = AppWindow::new()?;
    // The app ID a window manager matches windows by (Wayland's app_id,
    // X11's WM_CLASS). It needs the platform, which exists once there's a
    // window, and must be set before the window is shown.
    slint::set_xdg_app_id("comrade-slint")?;
    let (width, height) = options.window;
    ui.window()
        .set_size(slint::LogicalSize::new(width as f32, height as f32));
    set_colors(&ui);
    count_frames(&ui);

    // The chat on screen. The core thread reads it too, to skip converting
    // other chats' messages.
    let selected: Arc<Mutex<Option<String>>> = Arc::default();

    // Events come on a core thread: convert them there, then hand the rows
    // to the UI thread, which puts them in models (those aren't Send).
    let core = Core::start(&options, {
        let ui = ui.as_weak();
        let selected = selected.clone();
        move |event| match event {
            CoreEvent::Chats(chats) => {
                let rows: Vec<ChatRow> = chat_items(&chats).into_iter().map(chat_row).collect();
                let selected = selected.clone();
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    ui.set_chats(ModelRc::new(VecModel::from(rows)));
                    if let Some(id) = selected.lock().unwrap().as_deref() {
                        show_title(&ui, id);
                    }
                });
            }
            CoreEvent::Messages(m) => {
                {
                    // The core opens the most recent chat by itself: adopt it.
                    let mut selected = selected.lock().unwrap();
                    match selected.as_deref() {
                        None => *selected = Some(m.chat_id.clone()),
                        Some(id) if id != m.chat_id => return,
                        Some(_) => {}
                    }
                }
                let rows: Vec<MessageRow> =
                    message_items(&m.messages).iter().map(message_row).collect();
                let selected = selected.clone();
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    // The user may have opened another chat since.
                    if selected.lock().unwrap().as_deref() != Some(m.chat_id.as_str()) {
                        return;
                    }
                    if ui.get_selected_id() != m.chat_id.as_str() {
                        ui.set_selected_id(m.chat_id.as_str().into());
                        show_title(&ui, &m.chat_id);
                    }
                    ui.set_messages(ModelRc::new(VecModel::from(rows)));
                });
            }
            _ => {}
        }
    })?;

    // The window keeps this callback and the core in it; a weak handle, so
    // that they all go (and the core deletes its copy) when it closes.
    ui.on_chat_clicked({
        let ui = ui.as_weak();
        move |id| {
            let Some(ui) = ui.upgrade() else { return };
            *selected.lock().unwrap() = Some(id.to_string());
            ui.set_selected_id(id.clone());
            ui.set_follow(true);
            show_title(&ui, &id);
            core.open_chat(&id);
        }
    });
    ui.on_link_clicked(|url| eprintln!("link: {url}"));

    // Kept alive until the window closes.
    let _autoscroll = options.autoscroll.then(|| autoscroll(&ui));

    ui.run()?;
    Ok(())
}

/// Scrolls the messages down and up by themselves, for `measure.sh`, from
/// when the first ones are on screen.
fn autoscroll(ui: &AppWindow) -> Timer {
    let timer = Timer::default();
    let ui = ui.as_weak();
    let mut started: Option<Instant> = None;
    timer.start(TimerMode::Repeated, AUTOSCROLL_TICK, move || {
        let Some(ui) = ui.upgrade() else { return };
        if ui.get_messages().row_count() == 0 {
            return;
        }
        let started = *started.get_or_insert_with(Instant::now);
        ui.invoke_scroll_to(autoscroll_position(started.elapsed()));
    });
    timer
}

/// Counts frames for measure.sh. Slint draws a frame for each of winit's
/// `RedrawRequested`, which reach this filter just before it does, with
/// either renderer.
fn count_frames(ui: &AppWindow) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    ui.window().on_winit_window_event(|window, event| {
        if matches!(event, WindowEvent::RedrawRequested) {
            frame_drawn();
            let size = window.size();
            window_size(size.width, size.height, window.scale_factor());
        }
        EventResult::Propagate
    });
}

fn show_title(ui: &AppWindow, chat_id: &str) {
    if let Some(chat) = ui.get_chats().iter().find(|c| c.id == chat_id) {
        ui.set_chat_title(chat.title);
    }
}

fn set_colors(ui: &AppWindow) {
    let c = ui.global::<Colors>();
    c.set_background(color(colors::BACKGROUND));
    c.set_sidebar(color(colors::SIDEBAR));
    c.set_selected(color(colors::SELECTED));
    c.set_text(color(colors::TEXT));
    c.set_dim(color(colors::DIM));
    c.set_link(color(colors::LINK));
    c.set_unread(color(colors::UNREAD));
    c.set_on_accent(color(colors::ON_ACCENT));
}

fn color(Rgb(r, g, b): Rgb) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}

fn chat_row(c: ChatItem) -> ChatRow {
    ChatRow {
        id: c.id.into(),
        title: c.title.into(),
        preview: c.preview.into(),
        time: c.time.into(),
        unread: c.unread.into(),
    }
}

fn message_row(m: &MessageItem) -> MessageRow {
    let header = m.header.as_ref();
    MessageRow {
        has_header: header.is_some(),
        name: header.map(|h| h.name.as_str()).unwrap_or_default().into(),
        name_color: header.map_or(color(colors::TEXT), |h| color(h.color)),
        time: header.map(|h| h.time.as_str()).unwrap_or_default().into(),
        body: styled_text(&m.paragraphs),
    }
}

/// A message's paragraphs as one `StyledText`, which Slint only makes from
/// markdown.
fn styled_text(paragraphs: &[Vec<Piece>]) -> StyledText {
    let markdown = markdown(paragraphs);
    StyledText::from_markdown(&markdown).unwrap_or_else(|e| {
        eprintln!("comrade-slint: unexpected markdown error ({e}) in {markdown:?}");
        StyledText::from_plain_text(&markdown)
    })
}

/// The paragraphs as the markdown Slint takes: CommonMark, plus
/// `<font color>` and `<u>`.
fn markdown(paragraphs: &[Vec<Piece>]) -> String {
    let mut markdown = String::new();
    for (i, pieces) in paragraphs.iter().enumerate() {
        if i > 0 {
            // A single line break starts a new paragraph in a StyledText.
            markdown.push('\n');
        }
        let line = markdown.len();
        for piece in pieces {
            push_piece(&mut markdown, piece);
        }
        // Markdown drops spaces at the start of a line, and a line with
        // nothing on it (a blank line) ends the paragraph instead of showing:
        // no-break spaces stay.
        let indent = markdown.len() - line - markdown[line..].trim_start_matches(' ').len();
        markdown.replace_range(line..line + indent, &"\u{a0}".repeat(indent));
        if markdown.len() == line {
            markdown.push('\u{a0}');
        }
    }
    markdown
}

/// One piece as markdown. `**` and the like only count next to punctuation
/// or letters, not spaces, so a styled piece goes in a `<font color>` tag
/// (whose `>` and `<` are punctuation) with its outer spaces outside it.
fn push_piece(markdown: &mut String, piece: &Piece) {
    let style = &piece.style;
    let text = piece.text.trim();
    if *style == Style::default() || text.is_empty() {
        push_escaped(markdown, &piece.text);
        return;
    }
    let lead = &piece.text[..piece.text.len() - piece.text.trim_start().len()];
    let trail = &piece.text[lead.len() + text.len()..];

    // The markup around the text, outermost first, as (open, close).
    let mut markup: Vec<(String, String)> = Vec::new();
    let tag = |open: &str, close: &str| (open.to_owned(), close.to_owned());
    if style.link.is_some() {
        // Links take the element's link colour, so no `<font>`; `<u>` does
        // its job here, and links are underlined anyway.
        markup.push(tag("<u>", "</u>"));
    } else {
        let Rgb(r, g, b) = if style.mention || style.mention_you {
            colors::ACCENT
        } else if style.code {
            colors::CODE
        } else if style.dim {
            colors::DIM
        } else {
            colors::TEXT
        };
        markup.push((
            format!("<font color=\"#{r:02x}{g:02x}{b:02x}\">"),
            "</font>".into(),
        ));
    }
    if style.mention_you {
        markup.push(tag("<u>", "</u>"));
    }
    if style.strike {
        markup.push(tag("~~", "~~"));
    }
    if style.bold || style.mention || style.mention_you {
        markup.push(tag("**", "**"));
    }
    if style.italic {
        markup.push(tag("*", "*"));
    }
    if let Some(url) = &style.link {
        let mut close = String::from("](<");
        for c in clean(url) {
            if matches!(c, '<' | '>' | '\\') {
                close.push('\\');
            }
            close.push(c);
        }
        close.push_str(">)");
        markup.push(("[".into(), close));
    }

    push_escaped(markdown, lead);
    for (open, _) in &markup {
        markdown.push_str(open);
    }
    if style.code {
        push_code(markdown, text);
    } else {
        push_escaped(markdown, text);
    }
    for (_, close) in markup.iter().rev() {
        markdown.push_str(close);
    }
    push_escaped(markdown, trail);
}

/// Text that markdown shows as it is: a backslash before every ASCII
/// punctuation mark turns off all markup, HTML and entities.
fn push_escaped(markdown: &mut String, text: &str) {
    for c in clean(text) {
        if c.is_ascii_punctuation() {
            markdown.push('\\');
        }
        markdown.push(c);
    }
}

/// A code span: escapes don't work in one, so it's fenced with more
/// backticks than it contains.
fn push_code(markdown: &mut String, code: &str) {
    let mut longest = 0;
    let mut run = 0;
    for c in code.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    // A backtick at either end would join the fence; a space keeps it apart
    // and is taken off again.
    let pad = if code.starts_with('`') || code.ends_with('`') {
        " "
    } else {
        ""
    };
    markdown.push_str(&fence);
    markdown.push_str(pad);
    markdown.extend(clean(code));
    markdown.push_str(pad);
    markdown.push_str(&fence);
}

/// Tabs as spaces, without line breaks and other control characters, and
/// without the character Slint's markdown parser takes for an argument.
fn clean(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter_map(|c| match c {
        '\t' => Some(' '),
        '\u{e541}' => Some('\u{fffd}'),
        c if c.is_control() => None,
        c => Some(c),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(text: &str, style: Style) -> Piece {
        Piece {
            text: text.into(),
            style,
        }
    }

    #[test]
    fn awkward_text_survives_markdown() {
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        let link = Style {
            link: Some("https://example.com/a b?c=<d>\\".into()),
            italic: true,
            ..Style::default()
        };
        let paragraphs = vec![
            vec![
                piece("a", Style::default()),
                piece("(bold) ", bold.clone()),
                piece("b*c_d `e` <f> &amp; [g](h) \\", Style::default()),
            ],
            vec![],
            vec![piece("    1. # > - indented", Style::default())],
            vec![piece("`tick`", Style { code: true, ..bold })],
            vec![piece("a link", link)],
        ];
        let text = StyledText::from_markdown(&markdown(&paragraphs)).unwrap();
        let debug = format!("{text:?}");
        for expected in [
            r"a(bold) b*c_d `e` <f> &amp; [g](h) \\",
            r"\u{a0}\u{a0}\u{a0}\u{a0}1. # > - indented",
            "`tick`",
            r"https://example.com/a b?c=<d>\\",
            "Strong",
            "Code",
            "Emphasis",
        ] {
            assert!(debug.contains(expected), "{expected} isn't in {debug}");
        }
    }
}
