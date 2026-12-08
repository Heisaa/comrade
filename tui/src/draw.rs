//! Drawing the chat view.

use comrade_core::api::{Message, SearchResult, SyncStatus};
use comrade_core::graph::models::{ChatType, Sender};
use comrade_core::html::{self, RunStyle};
use comrade_core::push::PushStatus;
use comrade_core::store::{ChatSummary, HIGHLIGHT_END, HIGHLIGHT_START, MessageRow};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use time::{Date, OffsetDateTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::LOCAL_OFFSET;
use crate::keys::{Action, Context, Keymap};
use crate::view::{Focus, Ui};

/// Message bodies start after "HH:MM  ".
const INDENT: usize = 7;
/// Messages from the same person this close together share one header.
const GROUP_GAP_MS: i64 = 5 * 60 * 1000;
const ACCENT: Color = Color::Cyan;
const NAME_COLORS: [Color; 6] = [
    Color::Green,
    Color::Yellow,
    Color::Magenta,
    Color::Blue,
    Color::LightRed,
    Color::LightCyan,
];

/// Message lines for one width and one version of the messages.
pub struct Rendered {
    width: u16,
    version: u64,
    highlight: Option<String>,
    oldest_id: Option<String>,
    lines: Vec<Line<'static>>,
    /// Each message's first line.
    starts: Vec<(String, usize)>,
}

pub fn draw(frame: &mut Frame, ui: &mut Ui) {
    let [main, status] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
    if main.width < 70 {
        // Too narrow for two panes: show the one in focus.
        match ui.focus {
            Focus::Chats => draw_chats(frame, main, ui),
            Focus::Search => draw_search(frame, main, ui),
            Focus::Messages | Focus::Compose => draw_messages(frame, main, ui),
        }
    } else {
        let list_width = (main.width * 3 / 10).clamp(28, 44);
        let [left, right] =
            Layout::horizontal([Constraint::Length(list_width), Constraint::Fill(1)]).areas(main);
        if ui.search.is_some() {
            draw_search(frame, left, ui);
        } else {
            draw_chats(frame, left, ui);
        }
        draw_messages(frame, right, ui);
    }
    draw_status(frame, status, ui);
    if let Some(PushStatus::ApproveFunnel { url }) = &ui.push {
        draw_approval(frame, main, url);
    }
}

fn pane(title: &str, focused: bool) -> Block<'static> {
    let border = if focused {
        Style::new().fg(ACCENT)
    } else {
        Style::new().dim()
    };
    Block::bordered()
        .border_style(border)
        .title(Span::styled(format!(" {title} "), Style::new().bold()))
}

// ---------------------------------------------------------------- chat list

fn draw_chats(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let focused = ui.focus == Focus::Chats;
    let block = pane("Chats", focused);
    if ui.chats.is_empty() {
        let text = match &ui.sync {
            Some(SyncStatus::Failed { .. }) => "No chats yet. Press r to try again.",
            _ => "Loading your chats…",
        };
        frame.render_widget(
            Paragraph::new(text.dim())
                .block(block)
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let width = usize::from(area.width.saturating_sub(2));
    let today = today();
    let items: Vec<ListItem> = ui
        .chats
        .iter()
        .map(|c| chat_item(c, width, today))
        .collect();
    let highlight = if focused {
        Style::new().bg(Color::DarkGray)
    } else {
        Style::new().bg(Color::Indexed(236))
    };
    ui.page_height = usize::from(area.height.saturating_sub(2));
    let list = List::new(items).block(block).highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut ui.list);
}

fn chat_item(c: &ChatSummary, width: usize, today: Date) -> ListItem<'static> {
    let unread = c.is_unread();
    let dot = if unread {
        Span::styled("●", Style::new().fg(ACCENT))
    } else {
        Span::raw(" ")
    };
    let glyph = match c.chat_type {
        ChatType::Group => "◆ ",
        ChatType::Meeting => "▷ ",
        _ => "  ",
    };
    let time = c
        .last_message_at
        .map(|t| list_time(t, today))
        .unwrap_or_default();
    let title_width = width.saturating_sub(3 + 1 + time.width());
    let title = fit(&c.title, title_width);
    let pad = width.saturating_sub(3 + title.width() + time.width());
    let title_style = if unread {
        Style::new().bold()
    } else {
        Style::new()
    };
    let first = Line::from(vec![
        dot,
        Span::styled(glyph, Style::new().dim()),
        Span::styled(title, title_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(
            time,
            if unread {
                Style::new().fg(ACCENT)
            } else {
                Style::new().dim()
            },
        ),
    ]);

    let mut badge = match (c.unread, c.unread_more) {
        (0, _) => String::new(),
        (n, false) => n.to_string(),
        (n, true) => format!("{n}+"),
    };
    if c.mentioned {
        badge.insert_str(0, "@ ");
    }
    let preview_width = width.saturating_sub(
        3 + if badge.is_empty() {
            0
        } else {
            badge.width() + 1
        },
    );
    let preview = fit(c.preview.as_deref().unwrap_or(""), preview_width);
    let pad = width.saturating_sub(3 + preview.width() + badge.width());
    let second = Line::from(vec![
        Span::raw("   "),
        Span::styled(preview, Style::new().dim()),
        Span::raw(" ".repeat(pad)),
        Span::styled(badge, Style::new().fg(ACCENT).bold()),
    ]);
    ListItem::new(vec![first, second])
}

// ---------------------------------------------------------------- search

fn draw_search(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let focused = ui.focus == Focus::Search;
    let block = pane("Search", focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(search) = &mut ui.search else {
        return;
    };
    let [input, _, list_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let width = usize::from(inner.width);
    // Show the end of a long query, where you're typing.
    let room = width.saturating_sub(3);
    let query: String = {
        let chars: Vec<char> = search.query.chars().collect();
        let mut used = 0;
        let mut start = chars.len();
        while start > 0 && used + chars[start - 1].width().unwrap_or(0) <= room {
            start -= 1;
            used += chars[start].width().unwrap_or(0);
        }
        chars[start..].iter().collect()
    };
    let cursor = if focused {
        Span::styled("▏", Style::new().fg(ACCENT))
    } else {
        Span::raw("")
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("/ ", Style::new().fg(ACCENT)),
            Span::raw(query),
            cursor,
        ])),
        input,
    );
    let empty = if search.query.trim().is_empty() {
        Some("Type to search the messages comrade has cached.")
    } else if search.results.is_empty() {
        Some("No matches in the cached messages.")
    } else {
        None
    };
    if let Some(text) = empty {
        frame.render_widget(
            Paragraph::new(text.dim()).wrap(Wrap { trim: true }),
            list_area,
        );
        return;
    }
    let today = today();
    let items: Vec<ListItem> = search
        .results
        .iter()
        .map(|r| result_item(r, width, today))
        .collect();
    let highlight = if focused {
        Style::new().bg(Color::DarkGray)
    } else {
        Style::new().bg(Color::Indexed(236))
    };
    frame.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        list_area,
        &mut search.list,
    );
}

fn result_item(result: &SearchResult, width: usize, today: Date) -> ListItem<'static> {
    let hit = &result.hit;
    let time = list_time(hit.created_at, today);
    let title = fit(&result.chat_title, width.saturating_sub(time.width() + 2));
    let pad = width.saturating_sub(title.width() + time.width());
    let first = Line::from(vec![
        Span::styled(title, Style::new().bold()),
        Span::raw(" ".repeat(pad)),
        Span::styled(time, Style::new().dim()),
    ]);

    // "Megan: …the build is green again…", matches highlighted, on up to
    // two lines.
    let mut pieces: Vec<(String, Style)> = Vec::new();
    let name = if result.mine {
        Some("You")
    } else {
        hit.from_name
            .as_deref()
            .and_then(|n| n.split_whitespace().next())
    };
    if let Some(name) = name {
        pieces.push((format!("{name}: "), Style::new().dim()));
    }
    let snippet = hit.snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut matched = false;
    for part in snippet.split([HIGHLIGHT_START, HIGHLIGHT_END]) {
        let style = if matched {
            Style::new().fg(ACCENT).bold()
        } else {
            Style::new().dim()
        };
        if !part.is_empty() {
            pieces.push((part.to_owned(), style));
        }
        matched = !matched;
    }
    let mut lines = vec![first];
    lines.extend(
        wrap_spans(pieces, width.saturating_sub(2), 2)
            .into_iter()
            .map(|mut spans| {
                spans.insert(0, Span::raw("  "));
                Line::from(spans)
            }),
    );
    ListItem::new(lines)
}

/// Word-wrap styled pieces to `width` columns, at most `max` lines; if
/// that cuts the text, the last line ends in "…".
fn wrap_spans(pieces: Vec<(String, Style)>, width: usize, max: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(2);
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0;
    let mut cut = false;
    'pieces: for (text, style) in pieces {
        for word in text.split_inclusive(' ') {
            let mut rest = word;
            while !rest.is_empty() {
                let room = width - used;
                let bare = rest.trim_end_matches(' ');
                let line = lines.last_mut().expect("a line");
                if rest.width() <= room {
                    line.push(Span::styled(rest.to_owned(), style));
                    used += rest.width();
                    break;
                }
                if bare.width() <= room {
                    // The space falls at the end of the line.
                    line.push(Span::styled(bare.to_owned(), style));
                    used = width;
                    break;
                }
                if used == 0 {
                    // Longer than a line: break it where the line ends.
                    let (head, tail) = split_at_width(rest, room);
                    line.push(Span::styled(head.to_owned(), style));
                    rest = tail;
                }
                if lines.len() == max {
                    cut = true;
                    break 'pieces;
                }
                trim_end(lines.last_mut().expect("a line"));
                lines.push(Vec::new());
                used = 0;
            }
        }
    }
    let last = lines.last_mut().expect("a line");
    trim_end(last);
    if cut {
        // Make room for the "…".
        let used: usize = last.iter().map(|s| s.content.width()).sum();
        let mut over = (used + 1).saturating_sub(width);
        while over > 0 {
            let Some(span) = last.pop() else { break };
            let w = span.content.width();
            if w > over {
                let (head, _) = split_at_width(&span.content, w - over);
                last.push(Span::styled(head.to_owned(), span.style));
            }
            over = over.saturating_sub(w);
        }
        last.push(Span::styled("…", Style::new().dim()));
    }
    lines
}

/// Drop spaces at the end of a line.
fn trim_end(line: &mut Vec<Span<'static>>) {
    while let Some(span) = line.last_mut() {
        let trimmed = span.content.trim_end();
        if trimmed.is_empty() {
            line.pop();
        } else {
            if trimmed.len() < span.content.len() {
                span.content = trimmed.to_owned().into();
            }
            break;
        }
    }
}

/// `s` split after `width` columns (and after at least one character).
fn split_at_width(s: &str, width: usize) -> (&str, &str) {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += c.width().unwrap_or(0);
        if used > width && i > 0 {
            return s.split_at(i);
        }
    }
    (s, "")
}

// ---------------------------------------------------------------- messages

fn draw_messages(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let focused = ui.focus != Focus::Chats;
    let title = ui.open_title().unwrap_or("comrade").to_owned();
    let block = pane(&title, focused);
    let mut inner = block.inner(area);
    frame.render_widget(block, area);
    if ui.open.is_some() {
        let [messages, compose] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(compose_height(ui, inner.width)),
        ])
        .areas(inner);
        draw_compose(frame, compose, ui);
        inner = messages;
    }
    let height = usize::from(inner.height);
    ui.page_height = height;
    let pending: Vec<Line> = ui
        .open
        .as_ref()
        .map(|open| {
            ui.pending
                .iter()
                .filter(|p| p.chat_id == open.id)
                .map(|p| pending_line(&p.text, usize::from(inner.width)))
                .collect()
        })
        .unwrap_or_default();
    let pick = match ui.keys.first(Context::Panes, Action::Open) {
        Some(key) => format!("Pick a chat and press {}.", key.label(true)),
        None => "Pick a chat.".to_owned(),
    };
    let Some(open) = &mut ui.open else {
        let hint = Paragraph::new(pick.dim()).alignment(Alignment::Center);
        let [_, middle, _] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(inner);
        frame.render_widget(hint, middle);
        return;
    };

    let stale = open.rendered.as_ref().is_none_or(|r| {
        r.width != inner.width || r.version != open.version || r.highlight != open.highlight
    });
    if stale {
        let (lines, starts) = render_messages(
            &open.messages,
            usize::from(inner.width),
            open.highlight.as_deref(),
        );
        let oldest_id = open.messages.first().map(|m| m.row.id.clone());
        // Scrolled up and new lines arrived at the bottom: keep the view
        // where it was. (Older messages arrive at the top, which already
        // leaves it in place.)
        if let Some(old) = &open.rendered
            && open.scroll > 0
            && old.width == inner.width
            && old.oldest_id == oldest_id
        {
            open.scroll += lines.len().saturating_sub(old.lines.len());
        }
        open.rendered = Some(Rendered {
            width: inner.width,
            version: open.version,
            highlight: open.highlight.clone(),
            oldest_id,
            lines,
            starts,
        });
    }
    let Some(rendered) = &open.rendered else {
        return;
    };
    let total = rendered.lines.len() + 1 + pending.len();
    // A search hit: put it near the top, once it's there to show.
    if let Some(target) = &open.jump_to
        && let Some((_, line)) = rendered.starts.iter().find(|(id, _)| id == target)
    {
        // +1 for the line above the messages; two lines of air above it.
        let first_visible = (line + 1).saturating_sub(2);
        open.scroll = total.saturating_sub(height + first_visible);
        open.jump_to = None;
    }

    let top = if open.at_start {
        centered("Start of the conversation", usize::from(inner.width))
    } else if open.loading_older {
        centered("Loading older messages…", usize::from(inner.width))
    } else {
        Line::default()
    };
    open.scroll = open.scroll.min(total.saturating_sub(height));
    let start = total.saturating_sub(height + open.scroll);
    if start == 0 && !open.messages.is_empty() {
        open.wants_older = true;
    }
    let visible: Vec<Line> = std::iter::once(top)
        .chain(rendered.lines.iter().cloned())
        .chain(pending)
        .skip(start)
        .take(height)
        .collect();
    // Like any chat: a short conversation sits at the bottom.
    let shown = u16::try_from(visible.len()).unwrap_or(inner.height);
    let area = Rect {
        y: inner.y + inner.height.saturating_sub(shown),
        height: shown.min(inner.height),
        ..inner
    };
    frame.render_widget(Paragraph::new(visible), area);
}

/// The compose box: a rule, then up to six lines of text.
fn compose_height(ui: &Ui, width: u16) -> u16 {
    let width = usize::from(width).max(1);
    let rows: usize = ui
        .compose
        .lines()
        .iter()
        .map(|line| line.width().div_ceil(width).max(1))
        .sum();
    u16::try_from(rows.clamp(1, 6)).unwrap_or(6) + 1
}

fn draw_compose(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let focused = ui.focus == Focus::Compose;
    let keys = &ui.keys;
    let (rule, title) = if focused {
        let title = hints(
            &[
                (keys.first(Context::Compose, Action::Send), "send"),
                (keys.first(Context::Compose, Action::Newline), "new line"),
                (keys.first(Context::Compose, Action::ComposeBack), "chats"),
            ],
            " · ",
        );
        (Style::new().fg(ACCENT), title)
    } else {
        let write: Vec<String> = keys
            .keys(Context::Panes, Action::Write)
            .iter()
            .take(2)
            .map(ToString::to_string)
            .collect();
        let title = if write.is_empty() {
            String::new()
        } else {
            format!(" {} to write ", write.join(" or "))
        };
        (Style::new().dim(), title)
    };
    let title = title.dim();
    ui.compose.set_block(
        Block::new()
            .borders(Borders::TOP)
            .border_style(rule)
            .title(title),
    );
    ui.compose.set_cursor_style(if focused {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new()
    });
    frame.render_widget(&ui.compose, area);
}

/// A message still on its way to Graph.
fn pending_line(text: &str, width: usize) -> Line<'static> {
    let label = "sending… ";
    let first = text.lines().next().unwrap_or("");
    Line::from(vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(label, Style::new().dim().italic()),
        Span::styled(
            fit(first, width.saturating_sub(INDENT + label.width())),
            Style::new().dim(),
        ),
    ])
}

/// All messages as lines `width` columns wide: day separators, one header
/// per run of messages from the same person, system events on one line.
/// Also returns where each message starts; `highlight` gets a bar beside it.
pub fn render_messages(
    messages: &[Message],
    width: usize,
    highlight: Option<&str>,
) -> (Vec<Line<'static>>, Vec<(String, usize)>) {
    let today = today();
    let body_width = width.saturating_sub(INDENT).max(10);
    let indent = || Span::raw(" ".repeat(INDENT));
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut starts = Vec::with_capacity(messages.len());
    let mut prev: Option<&Message> = None;
    let mut finish = |lines: &mut Vec<Line<'static>>, row: &MessageRow, first: usize| {
        starts.push((row.id.clone(), first));
        if highlight == Some(row.id.as_str()) {
            lines[first..].iter_mut().for_each(mark);
        }
    };
    for m in messages {
        let row = &m.row;
        let day = local(row.created_at).date();
        let new_day = prev.is_none_or(|p| local(p.row.created_at).date() != day);
        if new_day {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.push(centered(&day_label(day, today), width));
        }
        let system = row.sender == Sender::System;
        let prev_system = prev.is_some_and(|p| p.row.sender == Sender::System);

        if system {
            if !new_day && !prev_system {
                lines.push(Line::default());
            }
            let first = lines.len();
            let text = m.event_text.as_deref().unwrap_or("System event");
            let style = Style::new().dim().italic();
            for (i, part) in wrap(&format!("· {text}"), body_width)
                .into_iter()
                .enumerate()
            {
                let lead = if i == 0 {
                    Span::styled(
                        format!("{:<INDENT$}", clock(row.created_at)),
                        Style::new().dim(),
                    )
                } else {
                    indent()
                };
                lines.push(Line::from(vec![lead, Span::styled(part, style)]));
            }
            finish(&mut lines, row, first);
            prev = Some(m);
            continue;
        }

        let continues = !new_day
            && prev.is_some_and(|p| {
                p.row.sender != Sender::System
                    && same_sender(&p.row.sender, &row.sender)
                    && row.created_at - p.row.created_at < GROUP_GAP_MS
            });
        if !continues && !new_day {
            lines.push(Line::default());
        }
        let first = lines.len();
        if !continues {
            let (name, style) = if m.mine {
                ("You".to_owned(), Style::new().bold())
            } else {
                let name = row.sender.name().unwrap_or("Unknown").to_owned();
                (name, Style::new().bold().fg(name_color(&row.sender)))
            };
            let mut header = vec![
                Span::styled(
                    format!("{:<INDENT$}", clock(row.created_at)),
                    Style::new().dim(),
                ),
                Span::styled(fit(&name, body_width), style),
            ];
            if matches!(row.sender, Sender::Application { .. }) {
                header.push(Span::styled(" (app)", Style::new().dim()));
            }
            lines.push(Line::from(header));
        }

        let start = lines.len();
        if row.deleted_at.is_some() {
            lines.push(Line::from(vec![
                indent(),
                Span::styled("Message deleted", Style::new().dim().italic()),
            ]));
        } else {
            for runs in html::styled_lines(&row.body_html, body_width, &m.mentions_you) {
                let mut spans = vec![indent()];
                spans.extend(
                    runs.into_iter()
                        .map(|r| Span::styled(r.text, run_style(&r.style))),
                );
                lines.push(Line::from(spans));
            }
            for placeholder in row.attachments.iter().filter_map(|a| a.placeholder()) {
                lines.push(Line::from(vec![
                    indent(),
                    Span::styled(placeholder, Style::new().dim()),
                ]));
            }
            if lines.len() == start {
                lines.push(Line::from(vec![
                    indent(),
                    Span::styled("(no text)", Style::new().dim()),
                ]));
            }
            if row.edited_at.is_some()
                && let Some(last) = lines.last_mut()
            {
                last.spans
                    .push(Span::styled(" (edited)", Style::new().dim()));
            }
        }
        finish(&mut lines, row, first);
        prev = Some(m);
    }
    (lines, starts)
}

/// A bar in the gutter, beside a highlighted message's lines.
fn mark(line: &mut Line<'static>) {
    let Some(first) = line.spans.first() else {
        return;
    };
    if first.content.chars().count() != INDENT {
        return;
    }
    let head: String = first.content.chars().take(INDENT - 2).collect();
    let style = first.style;
    line.spans.splice(
        0..1,
        [
            Span::styled(head, style),
            Span::styled("▎", Style::new().fg(ACCENT)),
            Span::raw(" "),
        ],
    );
}

fn same_sender(a: &Sender, b: &Sender) -> bool {
    a.kind() == b.kind() && a.id().is_some() && a.id() == b.id()
}

fn name_color(sender: &Sender) -> Color {
    let key = sender.id().or(sender.name()).unwrap_or("");
    let hash = key
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    NAME_COLORS[hash as usize % NAME_COLORS.len()]
}

fn run_style(s: &RunStyle) -> Style {
    let mut style = Style::new();
    if s.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if s.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if s.strike {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    if s.code || s.pre {
        style = style.fg(Color::LightYellow);
    }
    if s.link.is_some() {
        style = style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
    }
    if s.mention_of_you {
        style = style
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD);
    } else if s.mention {
        style = style.fg(ACCENT).add_modifier(Modifier::BOLD);
    }
    if s.image {
        style = style.add_modifier(Modifier::DIM | Modifier::ITALIC);
    }
    style
}

fn centered(text: &str, width: usize) -> Line<'static> {
    let label = format!(" {text} ");
    let side = width.saturating_sub(label.width()) / 2;
    let rule = "─".repeat(side.min(20));
    let pad = " ".repeat(side.saturating_sub(rule.chars().count()));
    Line::from(vec![
        Span::raw(pad),
        Span::styled(format!("{rule}{label}{rule}"), Style::new().dim()),
    ])
}

// ---------------------------------------------------------------- status bar

fn draw_status(frame: &mut Frame, area: Rect, ui: &Ui) {
    let mut left: Vec<Span> = vec![Span::raw(" ")];
    let mut add = |span: Span<'static>| {
        if left.len() > 1 {
            left.push(Span::styled("  ·  ", Style::new().dim()));
        }
        left.push(span);
    };
    // First: it's about what you just did, and goes with your next key.
    if let Some(error) = &ui.error {
        add(Span::styled(error.clone(), Style::new().fg(Color::Red)));
    }
    if let Some(push) = &ui.push {
        add(match push {
            PushStatus::Connecting => Span::styled("◌ connecting", Style::new().fg(Color::Yellow)),
            PushStatus::ApproveFunnel { .. } => {
                Span::styled("! approve Funnel", Style::new().fg(Color::Yellow))
            }
            PushStatus::Live { .. } => Span::styled("● live", Style::new().fg(Color::Green)),
            PushStatus::Down { reason } => Span::styled(
                format!("✗ no live updates: {reason}"),
                Style::new().fg(Color::Red),
            ),
            PushStatus::Sleeping => Span::styled("◌ sleeping", Style::new().dim()),
        });
    }
    match &ui.sync {
        Some(SyncStatus::Running { total: 0, .. }) => {
            add(Span::styled("syncing…", Style::new().dim()))
        }
        Some(SyncStatus::Running { done, total }) => add(Span::styled(
            format!("syncing {done}/{total}"),
            Style::new().dim(),
        )),
        Some(SyncStatus::Done { at, failed: 0 }) => add(Span::styled(
            format!("synced {}", clock(*at)),
            Style::new().dim(),
        )),
        Some(SyncStatus::Done { at, failed }) => add(Span::styled(
            format!(
                "synced {}, {failed} chat{} failed",
                clock(*at),
                if *failed == 1 { "" } else { "s" }
            ),
            Style::new().fg(Color::Yellow),
        )),
        Some(SyncStatus::Failed { reason }) => add(Span::styled(
            format!("sync failed: {reason}"),
            Style::new().fg(Color::Red),
        )),
        None => {}
    }

    let hints = status_hints(&ui.keys, ui.focus);
    let hints_width = u16::try_from(hints.width()).unwrap_or(u16::MAX);
    let left_width: usize = left.iter().map(|s| s.content.width()).sum();
    if usize::from(area.width) >= left_width + usize::from(hints_width) + 2 {
        let [l, r] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(hints_width)]).areas(area);
        frame.render_widget(Paragraph::new(Line::from(left)), l);
        frame.render_widget(Paragraph::new(hints.dim()), r);
    } else {
        frame.render_widget(Paragraph::new(Line::from(left)), area);
    }
}

/// What the keys do where you are, from your bindings: "↑↓ move  ⏎ open…".
fn status_hints(keys: &Keymap, focus: Focus) -> String {
    let first = |context, action| keys.first(context, action).map(|k| k.to_string());
    let (panes, compose, search) = (Context::Panes, Context::Compose, Context::Search);
    let scroll = || {
        let parts: Vec<String> = [
            keys.pair(panes, Action::Up, Action::Down),
            first(panes, Action::PageUp),
            first(panes, Action::PageDown),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    };
    let list: Vec<(Option<String>, &str)> = match focus {
        Focus::Chats => vec![
            (keys.pair(panes, Action::Up, Action::Down), "move"),
            (first(panes, Action::Open), "open"),
            (first(panes, Action::MarkUnread), "unread"),
            (first(panes, Action::Search), "search"),
            (first(panes, Action::Quit), "quit"),
        ],
        Focus::Messages => vec![
            (scroll(), "scroll"),
            (first(panes, Action::Write), "write"),
            (first(panes, Action::MarkUnread), "unread"),
            (first(panes, Action::Back), "chats"),
        ],
        Focus::Compose => vec![
            (
                keys.pair(compose, Action::ScrollUp, Action::ScrollDown),
                "scroll",
            ),
            (first(compose, Action::ComposeToMessages), "messages"),
            (
                keys.first_while_typing(Action::Quit).map(|k| k.to_string()),
                "quit",
            ),
        ],
        Focus::Search => vec![
            (
                keys.pair(search, Action::ResultUp, Action::ResultDown),
                "move",
            ),
            (first(search, Action::Show), "show"),
            (first(search, Action::CloseSearch), "close"),
        ],
    };
    let parts: Vec<String> = list
        .into_iter()
        .filter_map(|(key, what)| key.map(|k| format!("{k} {what}")))
        .collect();
    format!("{} ", parts.join("  "))
}

/// " ⏎ send · Alt+⏎ new line " from keys that may be unbound.
fn hints(list: &[(Option<crate::keys::Key>, &str)], separator: &str) -> String {
    let parts: Vec<String> = list
        .iter()
        .filter_map(|(key, what)| key.map(|k| format!("{k} {what}")))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {} ", parts.join(separator))
    }
}

fn draw_approval(frame: &mut Frame, area: Rect, url: &str) {
    let width = area.width.saturating_sub(4).min(84);
    let text = vec![
        Line::from("Tailscale needs you to allow Funnel for this machine. Open:"),
        Line::default(),
        Line::from(Span::styled(url.to_owned(), Style::new().fg(ACCENT))),
        Line::default(),
        Line::from("Live updates start once it's approved.".dim()),
    ];
    let height = 7u16.min(area.height);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 3,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(pane("Live updates", true)),
        popup,
    );
}

// ---------------------------------------------------------------- time

fn local(ms: i64) -> OffsetDateTime {
    let offset = LOCAL_OFFSET.get().copied().unwrap_or(time::UtcOffset::UTC);
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .to_offset(offset)
}

fn today() -> Date {
    local(comrade_core::timestamp::now_ms()).date()
}

fn clock(ms: i64) -> String {
    let t = local(ms);
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// "14:05" today, "Mon" this week, "7 Dec" this year, else "2025-12-07".
fn list_time(ms: i64, today: Date) -> String {
    let t = local(ms);
    let date = t.date();
    let days = (today - date).whole_days();
    if days <= 0 {
        clock(ms)
    } else if days < 7 {
        short(&date.weekday().to_string())
    } else if date.year() == today.year() {
        format!("{} {}", date.day(), short(&date.month().to_string()))
    } else {
        format!(
            "{}-{:02}-{:02}",
            date.year(),
            u8::from(date.month()),
            date.day()
        )
    }
}

/// "Today", "Yesterday", "Monday 7 December", "Monday 7 December 2025".
fn day_label(date: Date, today: Date) -> String {
    match (today - date).whole_days() {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        _ if date.year() == today.year() => {
            format!("{} {} {}", date.weekday(), date.day(), date.month())
        }
        _ => format!(
            "{} {} {} {}",
            date.weekday(),
            date.day(),
            date.month(),
            date.year()
        ),
    }
}

fn short(name: &str) -> String {
    name.chars().take(3).collect()
}

// ---------------------------------------------------------------- text

/// Cut `s` to `width` columns, ending in "…" if it was cut.
fn fit(s: &str, width: usize) -> String {
    let s = s.lines().next().unwrap_or("");
    if s.width() <= width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Greedy word wrap to `width` columns; words longer than a line are split.
fn wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split_whitespace() {
        let needed = if line.is_empty() {
            word.width()
        } else {
            line.width() + 1 + word.width()
        };
        if needed <= width {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for c in word.chars() {
            if line.width() + c.width().unwrap_or(0) > width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use comrade_core::store::MessageRow;

    fn message(id: &str, sender: Sender, at: i64, html: &str) -> Message {
        Message {
            row: MessageRow {
                chat_id: "c".into(),
                id: id.into(),
                message_type: if sender == Sender::System {
                    "systemEventMessage".into()
                } else {
                    "message".into()
                },
                sender,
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
            },
            event_text: Some("Robin added Megan".into()),
            mine: false,
            mentions_you: Vec::new(),
        }
    }

    fn robin() -> Sender {
        Sender::User {
            id: Some("u1".into()),
            name: Some("Robin Kline".into()),
        }
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn groups_messages_and_marks_days() {
        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let day = 1_764_590_400_000; // 2025-12-01 12:00 UTC
        let mut edited = message("3", robin(), day + 120_000, "<p>third</p>");
        edited.row.edited_at = Some(day + 130_000);
        let messages = vec![
            message("1", robin(), day, "<p>first</p>"),
            message("2", robin(), day + 60_000, "<p>second</p>"),
            edited,
            message("4", Sender::System, day + 180_000, ""),
            message("5", robin(), day + 86_400_000, "<p>next day</p>"),
        ];
        let lines = text(&render_messages(&messages, 60, None).0);
        let expected = [
            "Monday 1 December 2025",
            "12:00  Robin Kline",
            "       first",
            "       second",
            "       third (edited)",
            "",
            "12:03  · Robin added Megan",
            "",
            "Tuesday 2 December 2025",
            "12:00  Robin Kline",
            "       next day",
        ];
        let trimmed: Vec<String> = lines
            .iter()
            .map(|l| l.trim_matches(|c| c == ' ' || c == '─').to_owned())
            .collect();
        // Day separators are centered rules; compare their text only.
        let expected: Vec<String> = expected
            .iter()
            .map(|l| l.trim_matches(|c| c == ' ' || c == '─').to_owned())
            .collect();
        assert_eq!(trimmed, expected, "{lines:#?}");
    }

    /// Draws the whole view with sample data; run with `--nocapture` to
    /// look at it.
    #[test]
    fn whole_view() {
        use crate::view::OpenChat;

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let now = comrade_core::timestamp::now_ms();
        let chat = |id: &str, kind, title: &str, unread, more, preview: &str, ago| ChatSummary {
            id: id.into(),
            chat_type: kind,
            title: title.into(),
            last_message_at: Some(now - ago),
            unread,
            unread_more: more,
            mentioned: false,
            preview: Some(preview.into()),
        };
        let mut ui = Ui::new();
        ui.chats = vec![
            chat(
                "a",
                ChatType::OneOnOne,
                "Robin Kline",
                2,
                false,
                "see you at the release review then",
                60_000,
            ),
            chat(
                "b",
                ChatType::Group,
                "Release planning",
                0,
                false,
                "Megan: build 42 is green",
                3_600_000,
            ),
            chat(
                "c",
                ChatType::Meeting,
                "Weekly sync",
                0,
                true,
                "You: notes are in the wiki",
                3 * 86_400_000,
            ),
            chat(
                "d",
                ChatType::OneOnOne,
                "Notes to self",
                0,
                false,
                "groceries",
                40 * 86_400_000,
            ),
        ];
        ui.chats[0].mentioned = true;
        ui.list.select(Some(0));
        ui.push = Some(PushStatus::Live {
            public_url: "https://x".into(),
        });
        ui.sync = Some(SyncStatus::Done { at: now, failed: 0 });
        let mut open = OpenChat::new("a".into());
        let mut mine = message(
            "3",
            Sender::User {
                id: Some("me".into()),
                name: Some("Megan".into()),
            },
            now - 90_000,
            "<p>Sounds good. I'll bring the <strong>release notes</strong>.</p>",
        );
        mine.mine = true;
        open.messages = vec![
            message(
                "1",
                robin(),
                now - 26 * 3_600_000,
                "<p>Morning! Did you see <a href=\"https://example.com\">the build</a>?</p>",
            ),
            message(
                "2",
                robin(),
                now - 120_000,
                "<p>Hi <at id=\"0\">Megan Bowen</at>, the review is at 15:00 <emoji alt=\"🙂\"></emoji></p><p>Bring:</p><ul><li>notes</li><li>the demo</li></ul><pre><code>cargo run --release</code></pre>",
            ),
            mine,
            message("4", Sender::System, now - 60_000, ""),
        ];
        open.messages[1].mentions_you = vec![0];
        open.at_start = true;
        open.version = 1;
        ui.open = Some(open);
        ui.focus = Focus::Compose;
        ui.compose.insert_str("On my way, see you\nin five");
        ui.pending.push(crate::view::Pending {
            local_id: 1,
            chat_id: "a".into(),
            text: "Running late".into(),
        });

        let screen = screen(&mut ui, 110, 30);
        println!("{screen}");
        for expected in [
            "sending… Running late",
            "in five",
            "⏎ send",
            "Robin Kline",
            "◆ Release planning",
            "▷ Weekly sync",
            "● live",
            "Megan Bowen",
            "🙂",
            "release notes",
            "Start of the conversation",
            "@ 2",
        ] {
            assert!(screen.contains(expected), "{expected:?} missing");
        }
    }

    #[test]
    fn highlights_a_message_and_knows_where_each_starts() {
        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let day = 1_764_590_400_000;
        let messages = vec![
            message("1", robin(), day, "<p>first</p>"),
            message("2", robin(), day + 60_000, "<p>second</p><p>more</p>"),
            message("3", Sender::System, day + 120_000, ""),
        ];
        let (lines, starts) = render_messages(&messages, 60, Some("2"));
        let lines = text(&lines);
        let starts: Vec<(&str, usize)> = starts.iter().map(|(id, l)| (id.as_str(), *l)).collect();
        assert_eq!(starts, [("1", 1), ("2", 3), ("3", 6)], "{lines:#?}");
        assert_eq!(lines[2], "       first");
        assert_eq!(lines[3], "     ▎ second");
        assert_eq!(lines[4], "     ▎ more");

        // A message with a header gets the bar beside its time.
        let (lines, _) = render_messages(&messages, 60, Some("1"));
        let lines = text(&lines);
        assert_eq!(lines[1], "12:00▎ Robin Kline");
        assert_eq!(lines[2], "     ▎ first");
        assert_eq!(lines[3], "       second");
    }

    #[test]
    fn mentions_of_you_stand_out() {
        let html = r#"<p><at id="0">Megan</at> and <at id="1">Kim</at></p>"#;
        let mut m = message("1", robin(), 0, html);
        m.mentions_you = vec![0];
        let (lines, _) = render_messages(&[m], 60, None);
        let body = &lines[2];
        let style_of = |text: &str| {
            body.spans
                .iter()
                .find(|s| s.content == text)
                .unwrap_or_else(|| panic!("{text} in {body:?}"))
                .style
        };
        assert_eq!(style_of("Megan").bg, Some(ACCENT));
        assert_eq!(style_of("Kim").bg, None);
        assert_eq!(style_of("Kim").fg, Some(ACCENT));
    }

    #[test]
    fn search_pane() {
        use crate::view::Search;
        use comrade_core::store::SearchHit;

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let now = comrade_core::timestamp::now_ms();
        let mut ui = Ui::new();
        let mut search = Search {
            query: "build gre".into(),
            ..Search::default()
        };
        search.results = vec![SearchResult {
            hit: SearchHit {
                chat_id: "b".into(),
                message_id: "m1".into(),
                created_at: now - 60_000,
                from_id: Some("u2".into()),
                from_name: Some("Megan Bowen".into()),
                snippet: format!(
                    "…the {HIGHLIGHT_START}build{HIGHLIGHT_END} is\n{HIGHLIGHT_START}green{HIGHLIGHT_END} again"
                ),
            },
            chat_title: "Release planning".into(),
            mine: false,
        }];
        search.list.select(Some(0));
        ui.search = Some(search);
        ui.focus = Focus::Search;

        for width in [110, 50] {
            let screen = screen(&mut ui, width, 12);
            println!("{screen}");
            for expected in [
                "/ build gre",
                "Release planning",
                "Megan: …the build",
                "⏎ show",
            ] {
                assert!(screen.contains(expected), "{expected:?} missing at {width}");
            }
            assert!(!screen.contains(HIGHLIGHT_START));
        }

        ui.search.as_mut().unwrap().results.clear();
        assert!(screen(&mut ui, 110, 12).contains("No matches"));
        ui.search.as_mut().unwrap().query.clear();
        assert!(screen(&mut ui, 110, 12).contains("Type to search"));
    }

    fn screen(ui: &mut Ui, width: u16, height: u16) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, ui)).unwrap();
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

    #[test]
    fn wraps_styled_pieces() {
        let plain = |lines: Vec<Vec<Span>>| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        let bold = Style::new().bold();
        let pieces = || {
            vec![
                ("Megan: ".to_owned(), Style::new()),
                ("the ".to_owned(), Style::new()),
                ("build".to_owned(), bold),
                (" is green again today".to_owned(), Style::new()),
            ]
        };
        assert_eq!(
            plain(wrap_spans(pieces(), 16, 5)),
            ["Megan: the build", "is green again", "today"]
        );
        assert_eq!(
            plain(wrap_spans(pieces(), 16, 2)),
            ["Megan: the build", "is green again…"]
        );
        assert_eq!(
            plain(wrap_spans(pieces(), 12, 2)),
            ["Megan: the", "build is…"]
        );
        // Longer than a line.
        assert_eq!(
            plain(wrap_spans(vec![("abcdefghij".into(), bold)], 4, 2)),
            ["abcd", "efg…"]
        );
    }

    #[test]
    fn hints_follow_your_keys() {
        use comrade_core::config::{KeyBindings, KeyList};
        let keys = Keymap::default();
        assert_eq!(
            status_hints(&keys, Focus::Chats),
            "↑↓ move  ⏎ open  u unread  / search  q quit "
        );
        assert_eq!(
            status_hints(&keys, Focus::Compose),
            "PgUp/PgDn scroll  Tab messages  Ctrl+C quit "
        );
        let mut bindings = KeyBindings::default();
        let list = |keys: &[&str]| KeyList(keys.iter().map(|k| k.to_string()).collect());
        bindings.main.insert("quit".into(), list(&["x", "ctrl+q"]));
        bindings.main.insert("up".into(), list(&["w"]));
        bindings.main.insert("find".into(), list(&[]));
        let keys = Keymap::new(&bindings).unwrap();
        assert_eq!(
            status_hints(&keys, Focus::Chats),
            "w/↓ move  ⏎ open  u unread  x quit "
        );
        assert!(status_hints(&keys, Focus::Compose).ends_with("Ctrl+Q quit "));
    }

    #[test]
    fn fit_and_wrap() {
        assert_eq!(fit("Release planning", 8), "Release…");
        assert_eq!(fit("short", 8), "short");
        assert_eq!(fit("two\nlines", 8), "two");
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("", 4), [""]);
    }

    #[test]
    fn list_times() {
        let today = Date::from_calendar_date(2026, time::Month::December, 8).unwrap();
        let ms = |y, m, d, h| {
            Date::from_calendar_date(y, m, d)
                .unwrap()
                .with_hms(h, 5, 0)
                .unwrap()
                .assume_utc()
                .unix_timestamp()
                * 1000
        };
        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        assert_eq!(
            list_time(ms(2026, time::Month::December, 8, 14), today),
            "14:05"
        );
        assert_eq!(
            list_time(ms(2026, time::Month::December, 7, 9), today),
            "Mon"
        );
        assert_eq!(
            list_time(ms(2026, time::Month::November, 2, 9), today),
            "2 Nov"
        );
        assert_eq!(
            list_time(ms(2025, time::Month::March, 1, 9), today),
            "2025-03-01"
        );
    }
}
