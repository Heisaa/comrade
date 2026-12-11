//! Drawing the chat view.

use std::hash::{Hash, Hasher};
use std::num::NonZeroU16;

use comrade_core::api::{
    Message, Person, PresenceStatus, QUICK_REACTIONS, Quoted, Reactions, SearchResult, SyncStatus,
    can_react_with,
};
use comrade_core::graph::models::{ChatType, Sender};
use comrade_core::html::{self, RunStyle};
use comrade_core::open::web_url;
use comrade_core::push::PushStatus;
use comrade_core::store::{
    AttachmentKind, ChatSummary, HIGHLIGHT_END, HIGHLIGHT_START, Importance, MessageRow,
};
use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui_image::sliced::{SignedPosition, SlicedImage};
use time::{Date, OffsetDateTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::LOCAL_OFFSET;
use crate::clipboard;
use crate::images::{Images, Want};
use crate::keys::{Action, Context, Keymap};
use crate::view::{Focus, LinkItem, Pending, StatusItem, Ui};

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

/// Where the last draw put things, for the mouse.
#[derive(Debug, Clone, Default)]
pub struct Areas {
    /// The chat list's pane, and its chats.
    pub chats: Option<Rect>,
    pub chat_list: Option<ListArea>,
    /// The search pane, its query line and its results.
    pub search: Option<Rect>,
    pub search_input: Option<Rect>,
    pub search_list: Option<ListArea>,
    /// The messages' pane, with the compose box in it.
    pub messages: Option<Rect>,
    pub message_lines: Option<MessageLines>,
    pub compose: Option<Rect>,
    /// The list of links over the messages, and its items.
    pub links: Option<Rect>,
    pub link_list: Option<ListArea>,
    /// The quick reactions under the messages, while you pick one.
    pub picker: Option<Picker>,
    /// The people picker for a new chat, and the people in it.
    pub people: Option<Rect>,
    pub people_list: Option<ListArea>,
    /// The list of statuses over the messages, and its items.
    pub statuses: Option<Rect>,
    pub status_list: Option<ListArea>,
}

/// The quick reactions' line, and the columns of each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    pub area: Rect,
    /// From and to (exclusive), by reaction.
    spots: Vec<(u16, u16)>,
}

impl Picker {
    /// The quick reaction drawn at `at`.
    pub fn index_at(&self, at: Position) -> Option<usize> {
        if !self.area.contains(at) {
            return None;
        }
        self.spots
            .iter()
            .position(|&(from, to)| (from..to).contains(&at.x))
    }
}

/// A drawn list: which item each row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListArea {
    area: Rect,
    /// The first item shown.
    offset: usize,
    /// Each item's rows.
    heights: Vec<usize>,
}

impl ListArea {
    /// The item drawn at `at`.
    pub fn index_at(&self, at: Position) -> Option<usize> {
        if !self.area.contains(at) {
            return None;
        }
        let row = usize::from(at.y - self.area.y);
        let mut top = 0;
        for (i, height) in self.heights.iter().enumerate().skip(self.offset) {
            if row < top + height {
                return Some(i);
            }
            top += height;
        }
        None
    }
}

/// The rows the messages were drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageLines {
    area: Rect,
    /// The first of the drawn lines shown (the one above the messages
    /// comes first).
    start: usize,
}

impl MessageLines {
    /// The rendered line drawn at `at`, and the column in it.
    pub fn line_at(&self, at: Position) -> Option<(usize, usize)> {
        if !self.area.contains(at) {
            return None;
        }
        let line = (self.start + usize::from(at.y - self.area.y)).checked_sub(1)?;
        Some((line, usize::from(at.x - self.area.x)))
    }

    /// The last rendered line drawn.
    pub fn last_line(&self) -> Option<usize> {
        (self.start + usize::from(self.area.height)).checked_sub(2)
    }

    /// Where the lines are on screen.
    pub fn area(&self) -> Rect {
        self.area
    }

    /// The rendered line and column nearest `at`, of `count` rendered
    /// lines, for a selection: above the lines it's the start of the first
    /// one shown, below them (or on a message still being sent) the end of
    /// the last.
    pub fn spot_near(&self, at: Position, count: usize) -> Option<Spot> {
        let last = count.checked_sub(1)?;
        let area = self.area;
        let bottom = area.height.checked_sub(1)?;
        let (row, col) = if at.y < area.y {
            (0, 0)
        } else if at.y > area.y + bottom {
            (bottom, usize::MAX)
        } else {
            (at.y - area.y, usize::from(at.x.saturating_sub(area.x)))
        };
        Some(match (self.start + usize::from(row)).checked_sub(1) {
            // The line above the messages.
            None => (0, 0),
            Some(line) if line > last => (last, usize::MAX),
            Some(line) => (line, col),
        })
    }
}

/// A place in the rendered lines: a line, and a column from the pane's
/// left edge.
pub type Spot = (usize, usize);

/// Text selected in the messages with the mouse, from where the drag
/// started to where it is; the cells at both ends are in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Spot,
    pub head: Spot,
}

impl Selection {
    /// Its ends, the earlier first.
    fn ends(&self) -> (Spot, Spot) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// Something in the messages that a click opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Link(String),
    Image(String),
    /// A reaction under a message: add yours (`on`), or take it away.
    Reaction {
        message_id: String,
        emoji: String,
        on: bool,
    },
}

/// A reaction under a message, among the rendered lines.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReactionSpot {
    line: usize,
    col: usize,
    width: usize,
    message_id: String,
    emoji: String,
    mine: bool,
}

/// Messages as lines, and where things are in them.
struct Content {
    lines: Vec<Line<'static>>,
    /// Each message's first line.
    starts: Vec<(String, usize)>,
    links: Vec<LineLink>,
    images: Vec<ImageSlot>,
    reactions: Vec<ReactionSpot>,
}

/// Message lines for one width and one version of the messages.
pub struct Rendered {
    width: u16,
    version: u64,
    highlight: Option<String>,
    oldest_id: Option<String>,
    lines: Vec<Line<'static>>,
    /// Each message's first line.
    starts: Vec<(String, usize)>,
    links: Vec<LineLink>,
    /// The images' layout these lines were made with.
    layout: u64,
    images: Vec<ImageSlot>,
    reactions: Vec<ReactionSpot>,
}

/// The rows an image is drawn in, among the rendered lines; or where its
/// "[image]" is, when images aren't drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSlot {
    /// Its first line, and its column.
    line: usize,
    col: usize,
    rows: u16,
    url: String,
    want: Want,
}

impl Rendered {
    /// Each message's first line, oldest first.
    pub fn starts(&self) -> &[(String, usize)] {
        &self.starts
    }

    /// The message rendered line `line` belongs to (a gap above one
    /// belongs to the one before).
    pub fn message_at(&self, line: usize) -> Option<&str> {
        let after = self.starts.partition_point(|(_, first)| *first <= line);
        after.checked_sub(1).map(|i| self.starts[i].0.as_str())
    }

    /// The lines of a message: its first, and the next message's.
    fn lines_of(&self, id: &str) -> Option<(usize, usize)> {
        let i = self.starts.iter().position(|(m, _)| m == id)?;
        let end = self.starts.get(i + 1).map_or(self.lines.len(), |s| s.1);
        Some((self.starts[i].1, end))
    }

    /// How many lines there are.
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The columns of rendered line `line` that `selection` takes, from
    /// and to (exclusive): only its text, without an empty gutter or the
    /// space after it.
    fn selected_cols(&self, line: usize, selection: &Selection) -> Option<(usize, usize)> {
        let (first, last) = selection.ends();
        if !(first.0..=last.0).contains(&line) {
            return None;
        }
        let (start, end) = text_cols(self.lines.get(line)?);
        let from = if line == first.0 {
            first.1.max(start)
        } else {
            start
        };
        let to = if line == last.0 {
            last.1.saturating_add(1).min(end)
        } else {
            end
        };
        (from < to).then_some((from, to))
    }

    /// The text `selection` takes, a line for each line: message text
    /// without the indent before it (times and names stay), a day's
    /// heading without its rule, and an image as "[image]".
    pub fn selected_text(&self, selection: &Selection) -> String {
        let (first, last) = selection.ends();
        let last = last.0.min(self.lines.len().saturating_sub(1));
        let mut out: Vec<String> = Vec::new();
        for line in first.0..=last {
            let blank = {
                let (start, end) = text_cols(&self.lines[line]);
                start == end
            };
            let image = self
                .images
                .iter()
                .find(|i| (i.line..i.line + usize::from(i.rows)).contains(&line));
            if let Some(image) = image
                && blank
            {
                if line == image.line {
                    out.push("[image]".into());
                }
                continue;
            }
            out.push(
                self.selected_cols(line, selection)
                    .map(|(from, to)| line_text(&self.lines[line], from, to))
                    .unwrap_or_default(),
            );
        }
        out.join("\n").trim_matches('\n').to_owned()
    }

    /// `selection` in `other`, these messages rendered again at the same
    /// width: each end keeps its place in its message. `None` if one's
    /// message is gone.
    pub fn carry(&self, selection: &Selection, other: &Rendered) -> Option<Selection> {
        let carry = |(line, col): Spot| {
            // The message the line is in, or the first, for the day
            // above it.
            let i = self
                .starts
                .partition_point(|(_, first)| *first <= line)
                .saturating_sub(1);
            let (id, first) = self.starts.get(i)?;
            let (_, now) = other.starts.iter().find(|(m, _)| m == id)?;
            let line = (now + line).checked_sub(*first)?;
            (line < other.lines.len()).then_some((line, col))
        };
        Some(Selection {
            anchor: carry(selection.anchor)?,
            head: carry(selection.head)?,
        })
    }

    /// The link, image or reaction at column `col` of rendered line
    /// `line`.
    pub fn target_at(&self, line: usize, col: usize) -> Option<Target> {
        let reaction = self
            .reactions
            .iter()
            .find(|r| r.line == line && (r.col..r.col + r.width).contains(&col));
        if let Some(r) = reaction {
            return Some(Target::Reaction {
                message_id: r.message_id.clone(),
                emoji: r.emoji.clone(),
                on: !r.mine,
            });
        }
        let link = self
            .links
            .iter()
            .find(|l| l.line == line && (l.col..l.col + l.width).contains(&col));
        if let Some(link) = link {
            return Some(Target::Link(link.url.clone()));
        }
        self.images
            .iter()
            .find(|i| {
                (i.line..i.line + usize::from(i.rows)).contains(&line)
                    && (i.col..i.col + usize::from(i.want.cols())).contains(&col)
            })
            .map(|i| Target::Image(i.url.clone()))
    }
}

/// A link in the rendered lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineLink {
    line: usize,
    /// Columns from the pane's left edge.
    col: usize,
    width: usize,
    url: String,
    /// The same for every piece of one link, so the terminal treats a
    /// wrapped link as one.
    id: u64,
}

pub fn draw(frame: &mut Frame, ui: &mut Ui) {
    ui.areas = Areas::default();
    let [main, status] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
    let messages = if main.width < 70 {
        // Too narrow for two panes: show the one in focus.
        match ui.focus {
            Focus::Chats => draw_chats(frame, main, ui),
            Focus::Search => draw_search(frame, main, ui),
            Focus::People => draw_people(frame, main, ui),
            Focus::Messages | Focus::Compose | Focus::Links | Focus::React | Focus::Status => {
                draw_messages(frame, main, ui)
            }
        }
        main
    } else {
        let list_width = (main.width * 3 / 10).clamp(28, 44);
        let [left, right] =
            Layout::horizontal([Constraint::Length(list_width), Constraint::Fill(1)]).areas(main);
        if ui.new_chat.is_some() {
            draw_people(frame, left, ui);
        } else if ui.search.is_some() {
            draw_search(frame, left, ui);
        } else {
            draw_chats(frame, left, ui);
        }
        draw_messages(frame, right, ui);
        right
    };
    if ui.links.is_some() {
        draw_links(frame, messages, ui);
    }
    if ui.statuses.is_some() {
        draw_statuses(frame, messages, ui);
    }
    draw_status(frame, status, ui);
    if let Some(PushStatus::ApproveFunnel { url }) = &ui.push {
        draw_approval(frame, main, url);
    }
    if let Some((text, url)) = &ui.sign_in {
        draw_sign_in(frame, main, text, url, ui.hyperlinks);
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
    ui.areas.chats = Some(area);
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
    let inner = block.inner(area);
    let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
    let list = List::new(items).block(block).highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut ui.list);
    ui.areas.chat_list = Some(ListArea {
        area: inner,
        offset: ui.list.offset(),
        heights,
    });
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
    ui.areas.search = Some(area);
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
    ui.areas.search_input = Some(input);
    let width = usize::from(inner.width);
    // Show the end of a long query, where you're typing.
    let query = tail(&search.query, width.saturating_sub(3));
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
    let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
    frame.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        list_area,
        &mut search.list,
    );
    ui.areas.search_list = Some(ListArea {
        area: list_area,
        offset: search.list.offset(),
        heights,
    });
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
    ui.areas.messages = Some(area);
    let focused = ui.focus != Focus::Chats;
    let hyperlinks = ui.hyperlinks;
    let title = ui.open_title().unwrap_or("comrade").to_owned();
    let block = pane(&title, focused);
    let mut inner = block.inner(area);
    frame.render_widget(block, area);
    if ui.open.is_some() {
        let extras = compose_extras(ui, usize::from(inner.width));
        let compose_height = compose_height(ui, inner.width);
        let extras_height = u16::try_from(extras.len())
            .unwrap_or(u16::MAX)
            .min(inner.height.saturating_sub(compose_height + 2));
        let [messages, above, compose] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(extras_height),
            Constraint::Length(compose_height),
        ])
        .areas(inner);
        frame.render_widget(Paragraph::new(extras), above);
        draw_compose(frame, compose, ui);
        ui.areas.compose = Some(compose);
        inner = messages;
    }
    // Picking a message: the reactions and what else you can do, on lines
    // of their own under the messages.
    let picked = ui.picking.as_ref().map(|p| p.message_id.clone());
    if let Some(id) = &picked
        && inner.height > 3
    {
        let [messages, lines] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(2)]).areas(inner);
        draw_picker(frame, lines, ui, id);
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
                .map(|p| pending_line(p, usize::from(inner.width)))
                .collect()
        })
        .unwrap_or_default();
    let pick = match ui.keys.first(Context::Panes, Action::Open) {
        Some(key) => format!("Pick a chat and press {}.", key.label(true)),
        None => "Pick a chat.".to_owned(),
    };
    let images = ui.images.as_mut();
    let layout = images.as_ref().map_or(0, |i| i.layout);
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

    // The picked message gets the bar a search hit has, while it's picked.
    let highlight = picked.clone().or_else(|| open.highlight.clone());
    let stale = open.rendered.as_ref().is_none_or(|r| {
        r.width != inner.width
            || r.version != open.version
            || r.highlight != highlight
            || r.layout != layout
    });
    if stale {
        let Content {
            lines,
            starts,
            links,
            images: slots,
            reactions,
        } = render_with_images(
            &open.messages,
            usize::from(inner.width),
            highlight.as_deref(),
            images.as_deref(),
        );
        let oldest_id = open.messages.first().map(|m| m.row.id.clone());
        let rendered = Rendered {
            width: inner.width,
            version: open.version,
            highlight,
            oldest_id,
            lines,
            starts,
            links,
            layout,
            images: slots,
            reactions,
        };
        if let Some(old) = &open.rendered {
            // Scrolled up and new lines arrived at the bottom: keep the
            // view where it was. (Older messages arrive at the top, which
            // already leaves it in place, and so does an image growing
            // above.)
            if open.scroll > 0
                && old.width == rendered.width
                && old.version != rendered.version
                && old.oldest_id == rendered.oldest_id
            {
                open.scroll += rendered.lines.len().saturating_sub(old.lines.len());
            }
            // The selection stays on its text, unless that's wrapped anew.
            open.selection = open
                .selection
                .filter(|_| old.width == rendered.width)
                .and_then(|s| old.carry(&s, &rendered));
        }
        open.rendered = Some(rendered);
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
    // The picked message in view: as little scrolling as it takes.
    if let Some((first, end)) = picked.as_deref().and_then(|id| rendered.lines_of(id))
        && total > height
    {
        // Drawn lines are rendered ones + 1 (the line above them).
        let (first, end) = (first + 1, end + 1);
        let mut top = total - height - open.scroll.min(total - height);
        if end > top + height {
            top = end - height;
        }
        top = top.min(first);
        open.scroll = total - height - top.min(total - height);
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
    ui.areas.message_lines = Some(MessageLines { area, start });
    if let Some(selection) = &open.selection {
        // Drawn row n shows rendered line start + n - 1.
        for row in 0..shown {
            let Some((from, to)) = (start + usize::from(row))
                .checked_sub(1)
                .and_then(|line| rendered.selected_cols(line, selection))
            else {
                continue;
            };
            let to_u16 = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
            let x = area.x.saturating_add(to_u16(from));
            let right = area.x.saturating_add(to_u16(to)).min(area.right());
            let cells = Rect::new(x, area.y + row, right.saturating_sub(x), 1);
            frame
                .buffer_mut()
                .set_style(cells, Style::new().add_modifier(Modifier::REVERSED));
        }
    }
    if hyperlinks {
        // Rendered line n is line n + 1 of what's drawn (the top line
        // comes first), and `start` of those are scrolled off.
        let shown = usize::from(shown);
        for link in &rendered.links {
            let Some(row) = (link.line + 1)
                .checked_sub(start)
                .filter(|&row| row < shown)
            else {
                continue;
            };
            let y = area.y + u16::try_from(row).unwrap_or(u16::MAX);
            hyperlink(frame.buffer_mut(), area, y, link);
        }
    }
    if let Some(images) = images
        && area.width > INDENT as u16
    {
        // As with links: rendered line n is drawn at row n + 1 - start,
        // which for an image can be above the top, partly or wholly.
        let (start, shown) = (start as i64, i64::from(shown));
        for slot in &rendered.images {
            let row = slot.line as i64 + 1 - start;
            if row + i64::from(slot.rows) <= 0 || row >= shown {
                continue;
            }
            match images.get(&slot.url, slot.want) {
                Some(image) => {
                    let at = SignedPosition {
                        x: INDENT as i16,
                        y: i16::try_from(row).unwrap_or(i16::MIN),
                    };
                    frame.render_widget(SlicedImage::new(image, at), area);
                }
                None if row >= 0 => {
                    let y = area.y + u16::try_from(row).unwrap_or(u16::MAX);
                    let x = area.x + INDENT as u16;
                    frame
                        .buffer_mut()
                        .set_string(x, y, "[image]", Style::new().dim());
                }
                None => {}
            }
        }
    }
}

/// The quick reactions, numbered, for the picked message (yours in the
/// accent, as choosing one again takes it away); under them, what else
/// you can do with it.
fn draw_picker(frame: &mut Frame, area: Rect, ui: &mut Ui, message_id: &str) {
    let [first, second] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let Some(m) = ui
        .open
        .as_ref()
        .and_then(|open| open.messages.iter().find(|m| m.row.id == message_id))
    else {
        return;
    };
    let deleted = m.row.deleted_at.is_some();
    let mut spots = Vec::new();
    if deleted {
        frame.render_widget(
            Paragraph::new(Span::styled(" Deleted", Style::new().dim().italic())),
            first,
        );
    } else {
        let mine: Vec<&str> = m
            .reactions
            .iter()
            .filter(|r| r.mine)
            .map(|r| r.emoji.as_str())
            .collect();
        let mut spans = vec![Span::styled(" React ", Style::new().dim())];
        let mut x = first.x + 7;
        for (i, (emoji, _)) in QUICK_REACTIONS.iter().enumerate() {
            let text = format!(" {} {emoji} ", i + 1);
            let width = u16::try_from(text.width()).unwrap_or(0);
            spots.push((x, x + width));
            x += width;
            let style = if mine.contains(emoji) {
                Style::new().fg(Color::Black).bg(ACCENT)
            } else {
                Style::new()
            };
            spans.push(Span::styled(text, style));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), first);
    }
    // Only what this message allows.
    let keys = &ui.keys;
    let key = |action| keys.first(Context::React, action).map(|k| k.to_string());
    let parts: Vec<String> = [
        (key(Action::PickReply).filter(|_| !deleted), "reply"),
        (key(Action::PickEdit).filter(|_| m.can_edit), "edit"),
        (key(Action::PickDelete).filter(|_| m.can_delete), "delete"),
        (
            key(Action::PickDelete).filter(|_| deleted && m.mine),
            "bring back",
        ),
        (
            keys.pair(Context::React, Action::PickOlder, Action::PickNewer),
            "message",
        ),
        (key(Action::CloseReact), "cancel"),
    ]
    .into_iter()
    .filter_map(|(key, what)| key.map(|k| format!("{k} {what}")))
    .collect();
    frame.render_widget(
        Paragraph::new(Span::styled(
            format!(" {}", parts.join("  ")),
            Style::new().dim(),
        )),
        second,
    );
    ui.areas.picker = Some(Picker { area: first, spots });
}

/// Make a link's cells an OSC 8 hyperlink. Each cell carries the codes
/// around its own character (and its real width, so ratatui isn't misled by
/// their length): the terminal gets them whenever the cell is redrawn, and
/// the same character under another link, or none, counts as a change.
fn hyperlink(buffer: &mut Buffer, area: Rect, y: u16, link: &LineLink) {
    let to_u16 = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    let start = area.x.saturating_add(to_u16(link.col));
    let end = start.saturating_add(to_u16(link.width)).min(area.right());
    let mut x = start;
    while x < end {
        let cell = &mut buffer[(x, y)];
        let symbol = cell.symbol().to_owned();
        let width = NonZeroU16::new(to_u16(symbol.width())).unwrap_or(NonZeroU16::MIN);
        cell.set_symbol(&format!(
            "\x1b]8;id={:x};{}\x1b\\{symbol}\x1b]8;;\x1b\\",
            link.id, link.url
        ))
        .set_diff_option(CellDiffOption::ForcedWidth(width));
        x = x.saturating_add(width.get());
    }
}

fn link_id(message_id: &str, url: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    (message_id, url).hash(&mut hasher);
    hasher.finish()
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

/// Above the compose box: the edit or reply under way, the images to
/// send, and the people for the `@name` being typed.
fn compose_extras(ui: &Ui, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let writing = &ui.writing;
    let cancel = ui
        .keys
        .first(Context::Compose, Action::ComposeBack)
        .map(|k| format!(" · {k} cancels"))
        .unwrap_or_default();
    let accent = Style::new().fg(ACCENT).bold();
    if writing.editing.is_some() {
        lines.push(Line::from(vec![
            Span::styled(" ✎ Editing", accent),
            Span::styled(cancel.clone(), Style::new().dim()),
        ]));
    } else if let Some(quote) = &writing.reply {
        let name = match (&quote.sender, quote.mine) {
            (_, true) => "yourself",
            (Some(name), false) => name.as_str(),
            (None, false) => "Unknown",
        };
        let head = format!(" ↩ Replying to {name}");
        let room = width.saturating_sub(head.width() + cancel.width() + 2);
        let mut spans = vec![Span::styled(head, accent)];
        if room > 1 && !quote.preview.is_empty() {
            spans.push(Span::styled(
                format!("  {}", fit(&quote.preview, room)),
                Style::new().dim(),
            ));
        }
        spans.push(Span::styled(cancel, Style::new().dim()));
        lines.push(Line::from(spans));
    }
    if !writing.pictures.is_empty() {
        let list: Vec<String> = writing.pictures.iter().map(clipboard::describe).collect();
        let mut spans = vec![
            Span::styled(" ▣ ", Style::new().fg(ACCENT)),
            Span::raw(list.join(" · ")),
        ];
        if ui.focus == Focus::Compose && ui.compose.is_empty() {
            spans.push(Span::styled(" · Backspace drops it", Style::new().dim()));
        }
        lines.push(Line::from(spans));
    }
    if ui.focus == Focus::Compose
        && let Some(mention) = &ui.mention
    {
        for (i, person) in mention.people.iter().enumerate() {
            let chosen = i == mention.selected;
            let name = format!(" @{}", person.name);
            let mut spans = vec![Span::styled(name.clone(), Style::new().bold())];
            let mut used = name.width();
            if let Some(email) = &person.email {
                let email = format!("  {}", fit(email, width.saturating_sub(used + 2)));
                used += email.width();
                spans.push(Span::styled(email, Style::new().dim()));
            }
            if chosen {
                let hint = "  Tab mentions ";
                if used + hint.width() <= width {
                    spans.push(Span::raw(" ".repeat(width - used - hint.width())));
                    spans.push(Span::styled(hint, Style::new().dim()));
                }
            }
            let style = if chosen {
                Style::new().bg(Color::DarkGray)
            } else {
                Style::new()
            };
            lines.push(Line::from(spans).style(style));
        }
    }
    lines
}

fn draw_compose(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let focused = ui.focus == Focus::Compose;
    let keys = &ui.keys;
    let editing = ui.writing.editing.is_some();
    let back = if editing || ui.writing.reply.is_some() {
        "cancel"
    } else {
        "chats"
    };
    let (rule, title) = if focused {
        let title = hints(
            &[
                (
                    keys.first(Context::Compose, Action::Send),
                    if editing { "save" } else { "send" },
                ),
                (keys.first(Context::Compose, Action::Newline), "new line"),
                (keys.first(Context::Compose, Action::ComposeBack), back),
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

/// A message (or an edit) still on its way to Graph.
fn pending_line(pending: &Pending, width: usize) -> Line<'static> {
    let label = if pending.writing.editing.is_some() {
        "saving edit… "
    } else {
        "sending… "
    };
    let mut what = pending.text.lines().next().unwrap_or("").to_owned();
    let images = match pending.writing.pictures.len() {
        0 => None,
        1 => Some("an image".to_owned()),
        n => Some(format!("{n} images")),
    };
    if let Some(images) = images {
        what = if what.is_empty() {
            images
        } else {
            format!("{what} + {images}")
        };
    }
    Line::from(vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(label, Style::new().dim().italic()),
        Span::styled(
            fit(&what, width.saturating_sub(INDENT + label.width())),
            Style::new().dim(),
        ),
    ])
}

/// All messages as lines `width` columns wide: day separators, one header
/// per run of messages from the same person, system events on one line.
/// Also returns where each message starts, and where the links are;
/// `highlight` gets a bar beside it.
#[cfg(test)]
pub fn render_messages(
    messages: &[Message],
    width: usize,
    highlight: Option<&str>,
) -> (Vec<Line<'static>>, Vec<(String, usize)>, Vec<LineLink>) {
    let content = render_with_images(messages, width, highlight, None);
    (content.lines, content.starts, content.links)
}

/// [`render_messages`], with rows left for images when the terminal can
/// draw them, and where those rows are.
fn render_with_images(
    messages: &[Message],
    width: usize,
    highlight: Option<&str>,
    images: Option<&Images>,
) -> Content {
    let today = today();
    let body_width = width.saturating_sub(INDENT).max(10);
    let indent = || Span::raw(" ".repeat(INDENT));
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut starts = Vec::with_capacity(messages.len());
    let mut links = Vec::new();
    let mut slots = Vec::new();
    let mut reactions = Vec::new();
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

        if row.deleted_at.is_none() {
            let label = match row.importance {
                Importance::Normal => None,
                Importance::High => Some("IMPORTANT!"),
                Importance::Urgent => Some("URGENT!"),
            };
            if let Some(label) = label {
                lines.push(Line::from(vec![
                    indent(),
                    Span::styled(label, Style::new().bold().fg(Color::Red)),
                ]));
            }
            if let Some(quote) = &m.quote {
                lines.push(quote_line(quote, body_width));
            }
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
                let mut col = INDENT;
                let mut image = false;
                for run in runs {
                    if let (None, Some(inline)) = (images, &run.style.image) {
                        // Not drawn: its "[image]" still opens it.
                        slots.push(ImageSlot {
                            line: lines.len(),
                            col,
                            rows: 1,
                            url: inline.url.clone(),
                            want: Want::Fit { max_cols: 0 },
                        });
                    }
                    if let (Some(images), Some(inline)) = (images, &run.style.image) {
                        // Rows of its own, after any text before it.
                        if spans.len() > 1 {
                            lines.push(Line::from(std::mem::replace(&mut spans, vec![indent()])));
                        }
                        col = INDENT;
                        let want =
                            images.want(inline, u16::try_from(body_width).unwrap_or(u16::MAX));
                        let rows = match want {
                            _ if images.failed(&inline.url) => 1,
                            Want::Exact(size) => size.height,
                            // "[image]" until it's here and its size known.
                            Want::Fit { .. } => 1,
                        };
                        slots.push(ImageSlot {
                            line: lines.len(),
                            col: INDENT,
                            rows,
                            url: inline.url.clone(),
                            want,
                        });
                        lines.extend((0..rows).map(|_| Line::from(vec![indent()])));
                        image = true;
                        continue;
                    }
                    let mut run = run;
                    if image && spans.len() == 1 {
                        // Text after an image starts at the edge, as above it.
                        run.text = run.text.trim_start().to_owned();
                    }
                    let width = run.text.width();
                    if let Some(url) = run.style.link.as_deref().and_then(web_url) {
                        links.push(LineLink {
                            line: lines.len(),
                            col,
                            width,
                            id: link_id(&row.id, &url),
                            url,
                        });
                    }
                    col += width;
                    spans.push(Span::styled(run.text, run_style(&run.style)));
                }
                let blank = spans[1..].iter().all(|s| s.content.trim().is_empty());
                if !(image && blank) {
                    lines.push(Line::from(spans));
                }
            }
            for attachment in &row.attachments {
                let Some(placeholder) = attachment.placeholder() else {
                    continue;
                };
                let url = attachment.url.as_deref().and_then(web_url);
                if attachment.kind == AttachmentKind::File
                    && let Some(url) = url
                {
                    links.push(LineLink {
                        line: lines.len(),
                        col: INDENT,
                        width: placeholder.width(),
                        id: link_id(&row.id, &url),
                        url,
                    });
                }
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
            if !m.reactions.is_empty() {
                let line = reaction_line(&m.reactions);
                // Each "👍 2" after the indent, two columns apart.
                let mut col = INDENT;
                for (span, r) in line.spans.iter().skip(1).step_by(2).zip(&m.reactions) {
                    let width = span.content.width();
                    if can_react_with(&r.emoji) {
                        reactions.push(ReactionSpot {
                            line: lines.len(),
                            col,
                            width,
                            message_id: row.id.clone(),
                            emoji: r.emoji.clone(),
                            mine: r.mine,
                        });
                    }
                    col += width + 2;
                }
                lines.push(line);
            }
        }
        finish(&mut lines, row, first);
        prev = Some(m);
    }
    Content {
        lines,
        starts,
        links,
        images: slots,
        reactions,
    }
}

/// A message's reactions, under it: "👍 2  🎉 1", yours in the accent.
fn reaction_line(reactions: &[Reactions]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ".repeat(INDENT))];
    for (i, r) in reactions.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        let style = if r.mine {
            Style::new().fg(ACCENT)
        } else {
            Style::new().dim()
        };
        spans.push(Span::styled(
            format!("{} {}", r.emoji, r.names.len()),
            style,
        ));
    }
    Line::from(spans)
}

/// What a reply quotes, on one line above it: "│ Robin Kline  the plan…".
fn quote_line(quote: &Quoted, width: usize) -> Line<'static> {
    const BAR: &str = "│ ";
    let name = match (&quote.sender, quote.mine) {
        (_, true) => "You",
        (Some(name), false) => name.as_str(),
        (None, false) => "Unknown",
    };
    let name = fit(name, width.saturating_sub(BAR.width()));
    let mut spans = vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(BAR, Style::new().dim()),
        Span::styled(name.clone(), Style::new().dim().bold()),
    ];
    let room = width.saturating_sub(BAR.width() + name.width() + 2);
    if room > 1 && !quote.preview.is_empty() {
        spans.push(Span::styled(
            format!("  {}", fit(&quote.preview, room)),
            Style::new().dim(),
        ));
    }
    Line::from(spans)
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

/// Where a rendered line's text is, from and to (exclusive) columns: after
/// a gutter with nothing but space in it (or a highlighted message's bar),
/// and for a day's heading, its rule and words.
fn text_cols(line: &Line) -> (usize, usize) {
    let (mut col, mut end) = (0, 0);
    let (mut lead, mut gutter_blank, mut rule) = (None, true, false);
    for g in line.styled_graphemes(Style::default()) {
        let blank = g.symbol.trim().is_empty();
        if col < INDENT && !blank && g.symbol != "▎" {
            gutter_blank = false;
        }
        if lead.is_none() && !blank {
            lead = Some(col);
            rule = g.symbol == "─";
        }
        col += g.symbol.width();
        if !blank {
            end = col;
        }
    }
    let start = match lead {
        None => 0,
        Some(lead) if rule => lead,
        Some(_) if gutter_blank => INDENT,
        Some(_) => 0,
    };
    (start.min(end), end)
}

/// The text in columns `from..to` of a rendered line, as copied: a
/// highlighted message's bar in the gutter left out, and a day's rule
/// leaving only its words.
fn line_text(line: &Line, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for g in line.styled_graphemes(Style::default()) {
        let width = g.symbol.width();
        if col < to && col + width.max(1) > from {
            out.push_str(if col < INDENT && g.symbol == "▎" {
                " "
            } else {
                g.symbol
            });
        }
        col += width;
    }
    if out.trim_start().starts_with('─') {
        out.trim_matches(|c| c == '─' || c == ' ').to_owned()
    } else {
        out.trim_end().to_owned()
    }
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
    if s.image.is_some() {
        style = style.add_modifier(Modifier::DIM | Modifier::ITALIC);
    }
    if s.site {
        style = style.add_modifier(Modifier::DIM);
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
    if ui.picking.as_ref().is_some_and(|p| p.confirm_delete) {
        add(Span::styled(
            "Delete this message? y deletes it, any other key keeps it",
            Style::new().fg(Color::Yellow).bold(),
        ));
    }
    if let Some(error) = &ui.error {
        add(Span::styled(error.clone(), Style::new().fg(Color::Red)));
    }
    if let Some(notice) = &ui.notice {
        add(Span::styled(notice.clone(), Style::new().dim()));
    }
    if let Some((_, what)) = &ui.opening {
        add(Span::styled(format!("opening {what}…"), Style::new().dim()));
    }
    if let Some(presence) = &ui.presence {
        add(presence_span(presence));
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

/// Your presence: "● Available", in its colour.
fn presence_span(presence: &PresenceStatus) -> Span<'static> {
    match presence {
        PresenceStatus::NeedsSignIn => {
            Span::styled("status: sign in again", Style::new().fg(Color::Yellow))
        }
        PresenceStatus::Failed { reason } => Span::styled(
            format!("✗ status: {}", fit(reason, 40)),
            Style::new().fg(Color::Red),
        ),
        set => {
            let label = set.label().unwrap_or("Available");
            Span::styled(format!("● {label}"), Style::new().fg(status_color(label)))
        }
    }
}

/// Green for Available, red for Busy, yellow for Away…
fn status_color(label: &str) -> Color {
    match label {
        "Available" => Color::Green,
        "Busy" | "Do not disturb" => Color::Red,
        "Be right back" | "Away" | "Appear away" => Color::Yellow,
        _ => Color::DarkGray,
    }
}

/// What the keys do where you are, from your bindings: "↑↓ move  ⏎ open…".
fn status_hints(keys: &Keymap, focus: Focus) -> String {
    let first = |context, action| keys.first(context, action).map(|k| k.to_string());
    let (panes, compose, search, links) = (
        Context::Panes,
        Context::Compose,
        Context::Search,
        Context::Links,
    );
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
            (first(panes, Action::NewChat), "new chat"),
            (first(panes, Action::Status), "status"),
            (first(panes, Action::Quit), "quit"),
        ],
        Focus::Messages => vec![
            (scroll(), "scroll"),
            (first(panes, Action::Write), "write"),
            (first(panes, Action::OpenLink), "links"),
            (first(panes, Action::React), "react"),
            (first(panes, Action::MarkUnread), "unread"),
            (first(panes, Action::Back), "chats"),
        ],
        Focus::Compose => vec![
            (
                keys.pair(compose, Action::ScrollUp, Action::ScrollDown),
                "scroll",
            ),
            (first(compose, Action::PasteImage), "image"),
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
        Focus::Links => vec![
            (keys.pair(links, Action::LinkUp, Action::LinkDown), "move"),
            (first(links, Action::Follow), "open"),
            (first(links, Action::CloseLinks), "close"),
        ],
        Focus::People => vec![
            (
                keys.pair(search, Action::ResultUp, Action::ResultDown),
                "move",
            ),
            (first(search, Action::SearchToMessages), "add"),
            (first(search, Action::Show), "start chat"),
            (first(search, Action::CloseSearch), "close"),
        ],
        Focus::Status => vec![
            (keys.pair(links, Action::LinkUp, Action::LinkDown), "move"),
            (first(links, Action::Follow), "choose"),
            (first(links, Action::CloseLinks), "close"),
        ],
        Focus::React => vec![
            (Some("1-6".to_owned()), "react"),
            (
                keys.pair(Context::React, Action::PickOlder, Action::PickNewer),
                "message",
            ),
            (first(Context::React, Action::CloseReact), "cancel"),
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

/// The open chat's links, files and images, over the messages.
fn draw_links(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let Some(links) = &mut ui.links else {
        return;
    };
    let width = area.width.saturating_sub(4).min(100);
    let rows = u16::try_from(links.items.len().max(1)).unwrap_or(u16::MAX);
    let height = rows.saturating_add(2).min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    ui.areas.links = Some(popup);
    let block = pane("Links, files and images", true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if links.items.is_empty() {
        frame.render_widget(
            Paragraph::new("Nothing to open in the messages loaded.".dim()),
            inner,
        );
        return;
    }
    let today = today();
    let items: Vec<ListItem> = links
        .items
        .iter()
        .map(|item| link_item(item, usize::from(inner.width), today))
        .collect();
    let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
    frame.render_stateful_widget(
        List::new(items).highlight_style(Style::new().bg(Color::DarkGray)),
        inner,
        &mut links.list,
    );
    ui.areas.link_list = Some(ListArea {
        area: inner,
        offset: links.list.offset(),
        heights,
    });
}

/// " the PR  github.com ……… Robin  14:02"
fn link_item(item: &LinkItem, width: usize, today: Date) -> ListItem<'static> {
    let right = format!("{}  {} ", item.from, list_time(item.at, today));
    let right = fit(&right, width / 3);
    // A space before the label, two after it and two before `right`.
    let room = width.saturating_sub(right.width() + 5);
    let detail = fit(&item.detail, room / 3);
    let label = fit(&item.label, room.saturating_sub(detail.width()).max(1));
    let used = 1 + label.width() + 2 + detail.width() + right.width();
    ListItem::new(Line::from(vec![
        Span::raw(" "),
        Span::raw(label),
        Span::raw("  "),
        Span::styled(detail, Style::new().fg(ACCENT)),
        Span::raw(" ".repeat(width.saturating_sub(used))),
        Span::styled(right, Style::new().dim()),
    ]))
}

// ---------------------------------------------------------------- new chat

/// Finding people for a new chat, in the chat list's place: those added
/// ("To:"), the name being typed, and the people found.
fn draw_people(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    ui.areas.people = Some(area);
    let focused = ui.focus == Focus::People;
    let block = pane("New chat", focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let start = ui
        .keys
        .first(Context::Search, Action::Show)
        .map(|k| k.label(true));
    let Some(new_chat) = &mut ui.new_chat else {
        return;
    };
    let width = usize::from(inner.width);
    let to: Vec<Line> = if new_chat.to.is_empty() {
        Vec::new()
    } else {
        let names: Vec<&str> = new_chat.to.iter().map(|p| p.name.as_str()).collect();
        wrap(&format!("To: {}", names.join(", ")), width)
            .into_iter()
            .take(3)
            .enumerate()
            .map(
                |(i, line)| match line.strip_prefix("To: ").filter(|_| i == 0) {
                    Some(rest) => Line::from(vec![
                        Span::styled("To: ", Style::new().dim()),
                        Span::styled(rest.to_owned(), Style::new().bold()),
                    ]),
                    None => Line::from(Span::styled(line, Style::new().bold())),
                },
            )
            .collect()
    };
    let to_height = u16::try_from(to.len()).unwrap_or(0);
    let [to_area, input, _, list_area] = Layout::vertical([
        Constraint::Length(to_height),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    frame.render_widget(Paragraph::new(to), to_area);
    let cursor = if focused {
        Span::styled("▏", Style::new().fg(ACCENT))
    } else {
        Span::raw("")
    };
    let query = tail(&new_chat.query, width.saturating_sub(3));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("> ", Style::new().fg(ACCENT)),
            Span::raw(query),
            cursor,
        ])),
        input,
    );
    let searching = new_chat.query.trim().is_empty();
    let message = if new_chat.starting {
        Some(("Starting the chat…".to_owned(), Style::new().dim()))
    } else if searching && new_chat.to.is_empty() {
        Some((
            "Type a name to find someone.".to_owned(),
            Style::new().dim(),
        ))
    } else if searching {
        let start = start.map_or(String::new(), |k| {
            format!(", or press {k} to start the chat")
        });
        Some((
            format!("Type another name to add someone{start}."),
            Style::new().dim(),
        ))
    } else if let Some(error) = &new_chat.error {
        Some((
            format!("Couldn't search your organization: {error}"),
            Style::new().fg(Color::Red),
        ))
    } else if !new_chat.complete {
        Some(("Searching…".to_owned(), Style::new().dim()))
    } else if new_chat.people.is_empty() {
        Some(("Nobody by that name.".to_owned(), Style::new().dim()))
    } else {
        None
    };
    // The people found so far, with a line under them while there's more
    // to say.
    let list_area = match &message {
        Some((text, style)) => {
            let rows = if new_chat.people.is_empty() || searching {
                list_area.height
            } else {
                1
            };
            let [list, below] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(rows)]).areas(list_area);
            frame.render_widget(
                Paragraph::new(Span::styled(text.clone(), *style)).wrap(Wrap { trim: true }),
                below,
            );
            list
        }
        None => list_area,
    };
    if searching || new_chat.people.is_empty() {
        return;
    }
    let items: Vec<ListItem> = new_chat
        .people
        .iter()
        .map(|p| person_item(p, width))
        .collect();
    let highlight = if focused {
        Style::new().bg(Color::DarkGray)
    } else {
        Style::new().bg(Color::Indexed(236))
    };
    let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
    frame.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        list_area,
        &mut new_chat.list,
    );
    ui.areas.people_list = Some(ListArea {
        area: list_area,
        offset: new_chat.list.offset(),
        heights,
    });
}

/// "Megan Bowen  megan@contoso.com"
fn person_item(person: &Person, width: usize) -> ListItem<'static> {
    let name = fit(&person.name, width);
    let mut spans = vec![Span::raw(name.clone())];
    let room = width.saturating_sub(name.width() + 2);
    if let Some(email) = person.email.as_deref().filter(|_| room > 4) {
        spans.push(Span::styled(
            format!("  {}", fit(email, room)),
            Style::new().dim(),
        ));
    }
    ListItem::new(Line::from(spans))
}

/// The end of `s` that fits in `width` columns: where you're typing.
fn tail(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut used = 0;
    let mut start = chars.len();
    while start > 0 && used + chars[start - 1].width().unwrap_or(0) <= width {
        start -= 1;
        used += chars[start].width().unwrap_or(0);
    }
    chars[start..].iter().collect()
}

// ---------------------------------------------------------------- status

/// Your status to choose, over the messages; the one chosen ticked.
fn draw_statuses(frame: &mut Frame, area: Rect, ui: &mut Ui) {
    let Some(statuses) = &mut ui.statuses else {
        return;
    };
    let width = area.width.saturating_sub(4).min(30);
    let rows = u16::try_from(statuses.items.len()).unwrap_or(u16::MAX);
    let height = rows.saturating_add(2).min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    ui.areas.statuses = Some(popup);
    let block = pane("Your status", true);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let items: Vec<ListItem> = statuses
        .items
        .iter()
        .map(|&item| {
            let tick = if statuses.current == Some(item) {
                Span::styled(" ✓ ", Style::new().fg(ACCENT))
            } else {
                Span::raw("   ")
            };
            let dot = match item {
                StatusItem::Status(status) => {
                    Span::styled("● ", Style::new().fg(status_color(status.label())))
                }
                StatusItem::Automatic => Span::styled("◌ ", Style::new().dim()),
                StatusItem::SignIn => Span::raw("  "),
            };
            ListItem::new(Line::from(vec![tick, dot, Span::raw(item.label())]))
        })
        .collect();
    let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
    frame.render_stateful_widget(
        List::new(items).highlight_style(Style::new().bg(Color::DarkGray)),
        inner,
        &mut statuses.list,
    );
    ui.areas.status_list = Some(ListArea {
        area: inner,
        offset: statuses.list.offset(),
        heights,
    });
}

/// Where to sign in again, over everything until a key hides it.
fn draw_sign_in(frame: &mut Frame, area: Rect, text: &str, url: &str, hyperlinks: bool) {
    let width = area.width.saturating_sub(4).min(84);
    let room = usize::from(width.saturating_sub(2)).max(1);
    let mut lines: Vec<Line> = wrap(text, room).into_iter().map(Line::from).collect();
    lines.push(Line::default());
    let url_from = lines.len();
    let url_lines = wrap(url, room);
    let url_widths: Vec<usize> = url_lines.iter().map(|l| l.width()).collect();
    lines.extend(
        url_lines
            .into_iter()
            .map(|l| Line::from(Span::styled(l, Style::new().fg(ACCENT)))),
    );
    lines.push(Line::default());
    lines.push(Line::from("Any key hides this; signing in goes on.".dim()));
    let height = u16::try_from(lines.len() + 2)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 3,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let block = pane("Sign in", true);
    let inner = block.inner(popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
    if hyperlinks {
        // The address over several rows is still one link.
        let id = link_id("sign-in", url);
        for (row, width) in url_widths.into_iter().enumerate() {
            let Ok(y) = u16::try_from(url_from + row) else {
                break;
            };
            if y >= inner.height {
                break;
            }
            let link = LineLink {
                line: 0,
                col: 0,
                width,
                url: url.to_owned(),
                id,
            };
            hyperlink(frame.buffer_mut(), inner, inner.y + y, &link);
        }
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
                importance: Default::default(),
                reactions: Vec::new(),
            },
            event_text: Some("Robin added Megan".into()),
            mine: false,
            mentions_you: Vec::new(),
            quote: None,
            reactions: Vec::new(),
            can_edit: false,
            can_delete: false,
        }
    }

    /// The links in a drawn buffer, by row: their text and address.
    fn buffer_links(buffer: &Buffer) -> Vec<(u16, String, String)> {
        let mut found: Vec<(u16, String, String)> = Vec::new();
        for y in 0..buffer.area.height {
            let mut last_x = None;
            for x in 0..buffer.area.width {
                let symbol = buffer[(x, y)].symbol();
                let Some(rest) = symbol.strip_prefix("\x1b]8;id=") else {
                    continue;
                };
                let (_, rest) = rest.split_once(';').unwrap();
                let (url, rest) = rest.split_once("\x1b\\").unwrap();
                let shown = rest.strip_suffix("\x1b]8;;\x1b\\").unwrap();
                match found.last_mut() {
                    Some((row, text, u))
                        if *row == y && u == url && last_x == Some(x.saturating_sub(1)) =>
                    {
                        text.push_str(shown)
                    }
                    _ => found.push((y, shown.to_owned(), url.to_owned())),
                }
                last_x = Some(x);
            }
        }
        found
    }

    /// Bytes for a terminal, applied the way one would: cursor moves,
    /// OSC 8 links and characters; colours ignored.
    struct Emulator {
        cells: Vec<Vec<(char, Option<String>)>>,
        x: usize,
        y: usize,
        link: Option<String>,
    }

    impl Emulator {
        fn new(width: usize, height: usize) -> Self {
            Self {
                cells: vec![vec![(' ', None); width]; height],
                x: 0,
                y: 0,
                link: None,
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                if c != '\x1b' {
                    self.cells[self.y][self.x] = (c, self.link.clone());
                    self.x += c.width().unwrap_or(1).max(1);
                    continue;
                }
                match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        for p in chars.by_ref() {
                            if p.is_ascii_alphabetic() {
                                if p == 'H' {
                                    let (row, col) = params.split_once(';').unwrap();
                                    self.y = row.parse::<usize>().unwrap() - 1;
                                    self.x = col.parse::<usize>().unwrap() - 1;
                                }
                                if p == 'J' {
                                    for row in &mut self.cells {
                                        row.fill((' ', None));
                                    }
                                }
                                break;
                            }
                            params.push(p);
                        }
                    }
                    Some(']') => {
                        let mut body = String::new();
                        while let Some(p) = chars.next() {
                            if p == '\x07' {
                                break;
                            }
                            if p == '\x1b' {
                                chars.next();
                                break;
                            }
                            body.push(p);
                        }
                        if let Some(rest) = body.strip_prefix("8;") {
                            let (_, url) = rest.split_once(';').unwrap();
                            self.link = (!url.is_empty()).then(|| url.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }

        /// Linked text by row, like `buffer_links`.
        fn links(&self) -> Vec<(u16, String, String)> {
            let mut found: Vec<(u16, String, String)> = Vec::new();
            for (y, row) in self.cells.iter().enumerate() {
                let mut previous: Option<&String> = None;
                for (c, link) in row {
                    match (link, previous) {
                        (Some(url), Some(p)) if p == url => found.last_mut().unwrap().1.push(*c),
                        (Some(url), _) => found.push((y as u16, c.to_string(), url.clone())),
                        _ => {}
                    }
                    previous = link.as_ref();
                }
            }
            found
        }

        fn row(&self, y: usize) -> String {
            self.cells[y].iter().map(|(c, _)| c).collect()
        }
    }

    #[test]
    fn links_reach_the_terminal_and_follow_the_scroll() {
        use crate::view::OpenChat;
        use ratatui::backend::CrosstermBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let mut ui = Ui::new();
        ui.hyperlinks = true;
        let mut open = OpenChat::new("c".into());
        let base = 1_700_000_000_000;
        open.messages = (0..12)
            .map(|i| {
                let html = match i {
                    // Same text as the link, just above it, unlinked.
                    5 => "<p>see the PR</p>".to_owned(),
                    6 => r#"<p>see <a href="https://github.com/o/r/pull/1">the PR</a></p>"#
                        .to_owned(),
                    _ => format!("<p>message {i}</p>"),
                };
                message(&i.to_string(), robin(), base + i * 1000, &html)
            })
            .collect();
        open.messages[9].row.attachments = vec![comrade_core::store::AttachmentRow {
            kind: AttachmentKind::File,
            name: Some("report.pdf".into()),
            url: Some("https://contoso.sharepoint.com/r/report.pdf".into()),
            quote: None,
        }];
        ui.open = Some(open);
        ui.focus = Focus::Messages;

        /// What the backend writes, kept where the test can read it.
        #[derive(Clone, Default)]
        struct Output(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
        impl std::io::Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Output::default();
        let written = || std::mem::take(&mut *output.0.borrow_mut());

        let area = Rect::new(0, 0, 60, 14);
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        let mut screen = Emulator::new(60, 14);
        let pr = "https://github.com/o/r/pull/1";
        let file = "https://contoso.sharepoint.com/r/report.pdf";

        let mut previous_row = None;
        for scroll in [0, 1, 2, 5] {
            ui.open.as_mut().unwrap().scroll = scroll;
            let drawn = buffer_links(terminal.draw(|f| draw(f, &mut ui)).unwrap().buffer);
            screen.feed(&written());
            // What the terminal shows is what was drawn, links included.
            assert_eq!(screen.links(), drawn, "scrolled {scroll}");
            let pr_rows: Vec<u16> = drawn
                .iter()
                .filter(|(_, text, url)| text == "the PR" && url == pr)
                .map(|(row, _, _)| *row)
                .collect();
            assert_eq!(pr_rows.len(), 1, "{drawn:?}");
            assert!(screen.row(usize::from(pr_rows[0])).contains("see the PR"));
            if let Some(previous) = previous_row {
                assert!(
                    pr_rows[0] > previous,
                    "the link moves down as you scroll up"
                );
            }
            previous_row = Some(pr_rows[0]);
            if scroll < 3 {
                assert!(
                    drawn.contains(&(
                        drawn[drawn.len() - 1].0,
                        "[file: report.pdf]".into(),
                        file.into()
                    )),
                    "{drawn:?}"
                );
            }
            // The site after the link isn't part of it.
            assert!(
                drawn
                    .iter()
                    .all(|(_, text, _)| !text.contains("github.com"))
            );
        }

        // Turned off: the next frame takes them away again.
        ui.hyperlinks = false;
        terminal.draw(|f| draw(f, &mut ui)).unwrap();
        screen.feed(&written());
        assert_eq!(screen.links(), []);
    }

    #[test]
    fn link_list() {
        use crate::view::{LinkItem, LinkKind, Links, OpenChat};

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let now = comrade_core::timestamp::now_ms();
        let mut ui = Ui::new();
        let mut open = OpenChat::new("c".into());
        open.messages = vec![message(
            "1",
            robin(),
            now,
            r#"<p>See <a href="https://www.github.com/o/r/pull/1">the PR</a> and https://example.com/x</p>"#,
        )];
        ui.open = Some(open);
        let item = |kind, label: &str, detail: &str, from: &str| LinkItem {
            kind,
            label: label.into(),
            detail: detail.into(),
            url: "https://example.com".into(),
            from: from.into(),
            at: now,
        };
        let mut list = ratatui::widgets::ListState::default();
        list.select(Some(1));
        ui.links = Some(Links::new(
            vec![
                item(LinkKind::Image, "Image", "image", "You"),
                item(LinkKind::Link, "the PR", "github.com", "Robin Kline"),
                item(
                    LinkKind::File,
                    "Quarterly numbers with a very long name.xlsx",
                    "file",
                    "Robin Kline",
                ),
            ],
            Focus::Messages,
        ));
        ui.focus = Focus::Links;
        let shown = screen(&mut ui, 100, 16);
        assert!(
            shown.contains("See the PR (github.com) and https://example.com/x"),
            "{shown}"
        );
        assert!(shown.contains("Links, files and images"), "{shown}");
        assert!(shown.contains("the PR  github.com"), "{shown}");
        assert!(shown.contains("Robin Kline"), "{shown}");
        assert!(shown.contains("Esc close"), "{shown}");
        assert!(shown.contains("…  file  Robin Kline"), "{shown}");

        ui.links = Some(Links::new(Vec::new(), Focus::Messages));
        assert!(screen(&mut ui, 100, 16).contains("Nothing to open in the messages loaded."));
    }

    #[test]
    fn images_take_rows_of_their_own() {
        use crate::images::Images;
        use ratatui_image::picker::Picker;

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let now = comrade_core::timestamp::now_ms();
        let html =
            r#"<p>Look:<img src="https://example.com/a.png" width="80" height="80">nice</p>"#;
        let messages = [message("1", robin(), now, html)];
        let (images, _done) = Images::new(Picker::halfblocks());

        // Without images: as before.
        let (lines, _, _) = render_messages(&messages, 60, None);
        assert!(text(&lines).iter().any(|l| l.contains("Look:[image]nice")));

        // 80×80 px in 10×20 px cells: 8 columns, 4 rows.
        let Content {
            lines,
            images: slots,
            ..
        } = render_with_images(&messages, 60, None, Some(&images));
        let shown = text(&lines);
        let look = shown.iter().position(|l| l.trim() == "Look:").unwrap();
        assert_eq!(
            slots,
            [ImageSlot {
                line: look + 1,
                col: INDENT,
                rows: 4,
                url: "https://example.com/a.png".into(),
                want: Want::Exact(ratatui::layout::Size::new(8, 4)),
            }]
        );
        assert!(
            shown[look + 1..look + 5]
                .iter()
                .all(|l| l.trim().is_empty())
        );
        assert_eq!(shown[look + 5].trim(), "nice");

        // Wider than the messages: made smaller to fit.
        let wide = [message(
            "1",
            robin(),
            now,
            r#"<img src="https://example.com/b.png" width="2000" height="1000">"#,
        )];
        let slots = render_with_images(&wide, 47, None, Some(&images)).images;
        assert_eq!(
            slots[0].want,
            Want::Exact(ratatui::layout::Size::new(40, 10))
        );
    }

    #[test]
    fn images_are_drawn_and_cut_at_the_top() {
        use crate::images::{Images, tests::png};
        use crate::view::OpenChat;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui_image::picker::Picker;

        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let now = comrade_core::timestamp::now_ms();
        let dir = tempfile::tempdir().unwrap();
        let url = "https://example.com/a.png";
        let html = format!(r#"<p>Look:</p><img src="{url}" width="80" height="80"><p>nice</p>"#);
        let mut ui = Ui::new();
        let mut open = OpenChat::new("c".into());
        open.messages = vec![message("1", robin(), now, &html)];
        ui.open = Some(open);
        ui.focus = Focus::Messages;
        let (images, _done) = Images::new(Picker::halfblocks());
        ui.images = Some(images);

        // Not here yet: a placeholder, and it's asked for.
        let shown = screen(&mut ui, 110, 16);
        assert!(shown.contains("[image]"), "{shown}");
        let images = ui.images.as_mut().unwrap();
        assert_eq!(images.wanted(), [url]);

        let want = Want::Exact(ratatui::layout::Size::new(8, 4));
        images.ready_now(url, png(dir.path(), 80, 80), want);
        // How many cells of each row are the image's colours, and its text.
        let draw = |ui: &mut Ui| {
            let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
            terminal.draw(|f| draw(f, ui)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let coloured = |c: &ratatui::buffer::Cell| {
                [c.fg, c.bg].iter().any(|c| matches!(c, Color::Rgb(..)))
            };
            (0..16)
                .map(|y| {
                    let cells = (0..110).map(|x| &buffer[(x, y)]);
                    let image = cells.clone().filter(|c| coloured(c)).count();
                    let text: String = cells.map(|c| c.symbol()).collect();
                    (image, text)
                })
                .collect::<Vec<_>>()
        };
        // More messages below, so that it can be scrolled past.
        let open = ui.open.as_mut().unwrap();
        for i in 2..20 {
            let id = i.to_string();
            open.messages
                .push(message(&id, robin(), now + i, &format!("<p>more {i}</p>")));
        }
        open.version += 1;
        draw(&mut ui);
        // Scrolled so that rendered line `line` is at the top.
        let scroll_to = |ui: &mut Ui, line: usize| {
            let height = ui.page_height;
            let open = ui.open.as_mut().unwrap();
            let total = open.rendered.as_ref().unwrap().lines.len() + 1;
            open.scroll = total - height - (line + 1);
        };
        let line = ui.open.as_ref().unwrap().rendered.as_ref().unwrap().images[0].line;

        scroll_to(&mut ui, line - 1);
        let rows = draw(&mut ui);
        let image: Vec<usize> = rows.iter().map(|r| r.0).filter(|&n| n > 0).collect();
        assert_eq!(image, [8, 8, 8, 8], "{rows:#?}");
        let first = rows.iter().position(|r| r.0 > 0).unwrap();
        assert!(rows[first - 1].1.contains("Look:"), "{rows:#?}");
        assert!(rows[first + 4].1.contains("nice"), "{rows:#?}");
        assert!(!rows.iter().any(|r| r.1.contains("[image]")));

        // Half of it above the top: its lower half.
        scroll_to(&mut ui, line + 2);
        let rows = draw(&mut ui);
        let image: Vec<usize> = rows.iter().map(|r| r.0).filter(|&n| n > 0).collect();
        assert_eq!(image, [8, 8], "{rows:#?}");
        assert!(!rows.iter().any(|r| r.1.contains("Look:")), "{rows:#?}");
        let first = rows.iter().position(|r| r.0 > 0).unwrap();
        assert_eq!(first, 1, "just below the border: {rows:#?}");
        assert!(rows[first + 2].1.contains("nice"), "{rows:#?}");

        // Wholly above: gone.
        scroll_to(&mut ui, line + 5);
        assert!(draw(&mut ui).iter().all(|r| r.0 == 0));
    }

    #[test]
    fn what_the_mouse_is_over() {
        let list = ListArea {
            area: Rect::new(2, 1, 20, 6),
            offset: 1,
            heights: vec![2, 2, 1, 3, 2],
        };
        let at = |y| list.index_at(Position::new(5, y));
        // Item 0 is scrolled off: 1 is on rows 1-2, 2 on 3, 3 on 4-6.
        assert_eq!(
            (1..8).map(at).collect::<Vec<_>>(),
            [Some(1), Some(1), Some(2), Some(3), Some(3), Some(3), None]
        );
        assert_eq!(list.index_at(Position::new(0, 2)), None, "left of it");

        // Without images drawn, "[image]" opens the image.
        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let html = r#"<p>See <a href="https://example.com/">this</a> and <img src="https://example.com/a.png"></p>"#;
        let messages = [message(
            "1",
            robin(),
            comrade_core::timestamp::now_ms(),
            html,
        )];
        let Content {
            lines,
            links,
            images,
            reactions,
            ..
        } = render_with_images(&messages, 60, None, None);
        let rendered = Rendered {
            width: 60,
            version: 0,
            highlight: None,
            oldest_id: None,
            lines,
            starts: Vec::new(),
            links,
            layout: 0,
            images,
            reactions,
        };
        let shown = text(&rendered.lines);
        let line = shown.iter().position(|l| l.contains("[image]")).unwrap();
        let col = |s: &str| shown[line].find(s).unwrap();
        assert_eq!(
            rendered.target_at(line, col("this") + 1),
            Some(Target::Link("https://example.com/".into()))
        );
        assert_eq!(
            rendered.target_at(line, col("[image]") + 6),
            Some(Target::Image("https://example.com/a.png".into()))
        );
        assert_eq!(rendered.target_at(line, col("and")), None);
        assert_eq!(rendered.target_at(line + 1, col("this")), None);
    }

    fn rendered(content: Content, width: u16) -> Rendered {
        Rendered {
            width,
            version: 0,
            highlight: None,
            oldest_id: None,
            lines: content.lines,
            starts: content.starts,
            links: content.links,
            layout: 0,
            images: content.images,
            reactions: content.reactions,
        }
    }

    #[test]
    fn selections_copy_the_text_without_the_indent() {
        let _ = LOCAL_OFFSET.set(time::UtcOffset::UTC);
        let day = 1_764_590_400_000; // 2025-12-01 12:00 UTC
        let messages = vec![
            message("1", robin(), day, "<p>first</p>"),
            message("2", robin(), day + 60_000, "<p>日本語 wide</p><p>two</p>"),
            message("3", Sender::System, day + 120_000, ""),
            message("4", robin(), day + 86_400_000, "<p>next day</p>"),
        ];
        let all = rendered(render_with_images(&messages, 60, Some("2"), None), 60);
        let lines = text(&all.lines);
        let at = |s: &str| {
            let line = lines.iter().position(|l| l.contains(s)).unwrap();
            (line, lines[line][..lines[line].find(s).unwrap()].width())
        };
        let select = |anchor, head| all.selected_text(&Selection { anchor, head });

        // Everything: times and names stay, the indent and the bar beside
        // the highlighted message go, and a day's rule leaves its words.
        let end = (lines.len() - 1, usize::MAX);
        assert_eq!(
            select((0, 0), end),
            "Monday 1 December 2025\n\
             12:00  Robin Kline\n\
             first\n\
             日本語 wide\n\
             two\n\
             \n\
             12:02  · Robin added Megan\n\
             \n\
             Tuesday 2 December 2025\n\
             12:00  Robin Kline\n\
             next day",
            "{lines:#?}"
        );
        // Both ends' cells are in it, either way round, and a wide
        // character is in it from either of its two.
        let (line, col) = at("本");
        assert_eq!(select((line, col + 1), at("wide")), "本語 w");
        assert_eq!(select(at("wide"), (line, col + 1)), "本語 w");
        assert_eq!(select((line, col + 1), (line, col + 3)), "本語");
        // From past a line's end: the next starts at its text.
        assert_eq!(select((at("first").0, 50), at("日本")), "日");
        // Nothing but space selected: nothing.
        assert_eq!(select((at("first").0, 50), (at("first").0, 55)), "");

        // Older messages load above: the selection stays on its text.
        let newer = rendered(render_with_images(&messages[2..], 60, None, None), 60);
        let selection = Selection {
            anchor: (
                text(&newer.lines)
                    .iter()
                    .position(|l| l.contains("next"))
                    .unwrap(),
                7,
            ),
            head: (newer.lines.len() - 1, 10),
        };
        assert_eq!(newer.selected_text(&selection), "next");
        let carried = newer.carry(&selection, &all).unwrap();
        assert_eq!(all.selected_text(&carried), "next");
        assert_eq!(carried.anchor, (at("next").0, 7));
    }

    #[test]
    fn images_drawn_in_rows_copy_as_one_line() {
        let line =
            |s: &str| Line::from(vec![Span::raw(" ".repeat(INDENT)), Span::raw(s.to_owned())]);
        let rendered = Rendered {
            width: 40,
            version: 0,
            highlight: None,
            oldest_id: None,
            lines: vec![line("above"), line(""), line(""), line(""), line("below")],
            starts: vec![("1".into(), 0)],
            links: Vec::new(),
            layout: 0,
            images: vec![ImageSlot {
                line: 1,
                col: INDENT,
                rows: 3,
                url: "https://example.com/a.png".into(),
                want: Want::Fit { max_cols: 0 },
            }],
            reactions: Vec::new(),
        };
        let all = Selection {
            anchor: (0, 0),
            head: (4, usize::MAX),
        };
        assert_eq!(rendered.selected_text(&all), "above\n[image]\nbelow");
    }

    #[test]
    fn spots_near_the_lines() {
        // Rows 5 to 9 show rendered lines 2 to 6 (the line above the
        // messages is drawn line 0).
        let lines = MessageLines {
            area: Rect::new(10, 5, 30, 5),
            start: 3,
        };
        let near = |x, y| lines.spot_near(Position::new(x, y), 6);
        assert_eq!(near(14, 6), Some((3, 4)));
        assert_eq!(near(14, 2), Some((2, 0)), "above: the first line's start");
        assert_eq!(
            near(14, 12),
            Some((5, usize::MAX)),
            "below: the last line's end"
        );
        assert_eq!(near(2, 6), Some((3, 0)), "left of it");
        assert_eq!(lines.spot_near(Position::new(14, 6), 0), None);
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
            writing: Default::default(),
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
        let (lines, starts, _) = render_messages(&messages, 60, Some("2"));
        let lines = text(&lines);
        let starts: Vec<(&str, usize)> = starts.iter().map(|(id, l)| (id.as_str(), *l)).collect();
        assert_eq!(starts, [("1", 1), ("2", 3), ("3", 6)], "{lines:#?}");
        assert_eq!(lines[2], "       first");
        assert_eq!(lines[3], "     ▎ second");
        assert_eq!(lines[4], "     ▎ more");

        // A message with a header gets the bar beside its time.
        let (lines, _, _) = render_messages(&messages, 60, Some("1"));
        let lines = text(&lines);
        assert_eq!(lines[1], "12:00▎ Robin Kline");
        assert_eq!(lines[2], "     ▎ first");
        assert_eq!(lines[3], "       second");
    }

    #[test]
    fn replies_show_what_they_quote() {
        let mut m = message(
            "2",
            robin(),
            0,
            r#"<attachment id="1"></attachment><p>yes</p>"#,
        );
        m.quote = Some(Quoted {
            message_id: Some("1".into()),
            sender: Some("Megan Bowen".into()),
            mine: false,
            preview: "Shall we move the release to Thursday afternoon?".into(),
        });
        let lines = text(&render_messages(&[m.clone()], 40, None).0);
        assert_eq!(
            lines[2..],
            ["       │ Megan Bowen  Shall we move the…", "       yes"]
        );
        m.quote.as_mut().unwrap().mine = true;
        let lines = text(&render_messages(&[m], 40, None).0);
        assert!(lines[2].starts_with("       │ You  Shall"), "{lines:?}");
    }

    #[test]
    fn urgent_and_reactions() {
        let mut m = message("1", robin(), 0, "<p>the build is down</p>");
        m.row.importance = Importance::Urgent;
        let reactions = |emoji: &str, names: &[&str], mine| Reactions {
            emoji: emoji.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
            mine,
        };
        m.reactions = vec![
            reactions("👀", &["Megan Bowen", "You"], true),
            reactions("👍", &["Adele Vance"], false),
        ];
        let (lines, _, _) = render_messages(&[m], 40, None);
        assert_eq!(
            text(&lines)[2..],
            [
                "       URGENT!",
                "       the build is down",
                "       👀 2  👍 1"
            ]
        );
        let yours = lines[4].spans.iter().find(|s| s.content == "👀 2").unwrap();
        assert_eq!(yours.style.fg, Some(ACCENT));
    }

    #[test]
    fn mentions_of_you_stand_out() {
        let html = r#"<p><at id="0">Megan</at> and <at id="1">Kim</at></p>"#;
        let mut m = message("1", robin(), 0, html);
        m.mentions_you = vec![0];
        let (lines, _, _) = render_messages(&[m], 60, None);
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
            "↑↓ move  ⏎ open  u unread  / search  n new chat  S status  q quit "
        );
        assert_eq!(
            status_hints(&keys, Focus::Compose),
            "PgUp/PgDn scroll  Ctrl+V image  Tab messages  Ctrl+C quit "
        );
        assert_eq!(
            status_hints(&keys, Focus::People),
            "↑↓ move  Tab add  ⏎ start chat  Esc close "
        );
        let mut bindings = KeyBindings::default();
        let list = |keys: &[&str]| KeyList(keys.iter().map(|k| k.to_string()).collect());
        bindings.main.insert("quit".into(), list(&["x", "ctrl+q"]));
        bindings.main.insert("up".into(), list(&["w"]));
        bindings.main.insert("find".into(), list(&[]));
        bindings.main.insert("new_chat".into(), list(&[]));
        bindings.main.insert("status".into(), list(&["ctrl+s"]));
        let keys = Keymap::new(&bindings).unwrap();
        assert_eq!(
            status_hints(&keys, Focus::Chats),
            "w/↓ move  ⏎ open  u unread  Ctrl+S status  x quit "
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
