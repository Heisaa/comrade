//! Teams message HTML: plain text for search and previews, and styled runs
//! for drawing.
//!
//! Teams writes each line as its own `<p>` and an empty line as
//! `<p>&nbsp;</p>`, so paragraphs are drawn without gaps between them. Two
//! Teams tags need help before `html2text` sees them: `<at>` (a mention)
//! and `<emoji alt="😄">`, which has no text of its own.
//!
//! Drawn links name their site after them unless their text already does:
//! "the build (github.com)". Bare `https://` addresses become links too.

use std::fmt::Write as _;

use html2text::render::RichAnnotation;

/// Link targets given to mentions in [`styled_lines`].
const MENTION_LINK: &str = "comrade:mention";
const MENTION_OF_YOU_LINK: &str = "comrade:mention-of-you";
/// The link target given to the site named after a link.
const SITE_LINK: &str = "comrade:site";

/// A piece of text with one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub style: RunStyle,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunStyle {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    /// Preformatted block (code block).
    pub pre: bool,
    /// `@Name`
    pub mention: bool,
    /// A mention of you, or of everyone.
    pub mention_of_you: bool,
    /// An inline image, drawn as `[image]`.
    pub image: Option<InlineImage>,
    pub link: Option<String>,
    /// "(github.com)" after a link.
    pub site: bool,
}

/// An `<img>` in a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    pub url: String,
    /// Width and height in CSS pixels, as the sender's client showed it,
    /// when the tag says.
    pub size: Option<(u32, u32)>,
}

/// Something in a message you can open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    /// The link's text, or the image's alt text.
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Link,
    Image,
}

/// One drawn line.
pub type StyledLine = Vec<Run>;

/// Plain text: for search, previews and notifications.
pub fn to_text(html: &str) -> String {
    let prepared = prepare(html, None);
    let text = html2text::config::plain_no_decorate()
        .string_from_read(prepared.as_bytes(), 10_000)
        .unwrap_or_default();
    tidy(text.lines().map(str::to_owned)).join("\n")
}

/// The message wrapped to `width` columns, with styles. `mentions_of_you`
/// are the `id`s of the `<at>` tags that mention you.
pub fn styled_lines(html: &str, width: usize, mentions_of_you: &[i64]) -> Vec<StyledLine> {
    let prepared = prepare(html, Some(mentions_of_you));
    // Images without alt text still show, as `[image]`.
    let Ok(lines) = html2text::config::rich()
        .empty_img_mode(html2text::config::ImageRenderMode::Replace("image"))
        .lines_from_read(prepared.as_bytes(), width.max(8))
    else {
        return to_text(html)
            .lines()
            .map(|l| {
                vec![Run {
                    text: l.to_owned(),
                    style: RunStyle::default(),
                }]
            })
            .collect();
    };
    let sizes = image_sizes(html);
    let lines: Vec<StyledLine> = lines
        .iter()
        .map(|line| {
            line.tagged_strings()
                .map(|ts| {
                    let mut style = run_style(&ts.tag);
                    if let Some(image) = &mut style.image {
                        image.size = sizes
                            .iter()
                            .find(|(url, _)| *url == image.url)
                            .map(|&(_, size)| size);
                    }
                    let text = if style.image.is_some() {
                        "[image]".to_owned()
                    } else {
                        ts.s.replace('\u{a0}', " ")
                    };
                    Run { text, style }
                })
                .filter(|run| !run.text.is_empty())
                .collect()
        })
        .collect();
    // Trim blank lines at the ends and collapse runs of them.
    let mut out: Vec<StyledLine> = Vec::with_capacity(lines.len());
    for line in lines {
        let blank = line.iter().all(|r| r.text.trim().is_empty());
        if blank {
            if out.last().is_some_and(|l: &StyledLine| !l.is_empty()) {
                out.push(Vec::new());
            }
        } else {
            out.push(line);
        }
    }
    while out.last().is_some_and(Vec::is_empty) {
        out.pop();
    }
    out
}

/// Escape text for an HTML body: `<`, `>`, `&`, and newlines as `<br>`.
pub fn text_to_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', "<br>")
}

/// The HTML for what you wrote, as [`text_to_html`] makes it, with each
/// `@Name` for one of `names` as a mention: `<at id="0">Name</at>`, without
/// the `@`, as Teams shows them. The longest name wins where several fit;
/// an `@` inside a word (an address) is left alone. Also returns, for each
/// `<at>` in order (its `id`), the index in `names` of who it mentions.
pub fn text_with_mentions(text: &str, names: &[&str]) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len() + 16);
    let mut found = Vec::new();
    let (mut plain_from, mut from) = (0, 0);
    while let Some(rel) = text[from..].find('@') {
        let at = from + rel;
        from = at + 1;
        if text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let after = &text[at + 1..];
        let best = names
            .iter()
            .enumerate()
            .filter(|(_, name)| {
                !name.is_empty()
                    && after.starts_with(*name)
                    && !after[name.len()..]
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric)
            })
            .max_by_key(|(_, name)| name.len());
        if let Some((who, name)) = best {
            out.push_str(&text_to_html(&text[plain_from..at]));
            let _ = write!(out, "<at id=\"{}\">{}</at>", found.len(), escape(name));
            found.push(who);
            from = at + 1 + name.len();
            plain_from = from;
        }
    }
    out.push_str(&text_to_html(&text[plain_from..]));
    (out, found)
}

/// An image sent with a message, for the body: it points at the hosted
/// content with this temporary id, and is shown at its own size, or
/// smaller to fit 500 by 400 pixels.
pub fn hosted_image(temporary_id: usize, size: Option<(u32, u32)>) -> String {
    let mut tag = format!("<img src=\"../hostedContents/{temporary_id}/$value\"");
    if let Some((w, h)) = size.filter(|&(w, h)| w > 0 && h > 0) {
        let scale = (500.0 / f64::from(w)).min(400.0 / f64::from(h)).min(1.0);
        let shown = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
        let _ = write!(tag, " width=\"{}\" height=\"{}\"", shown(w), shown(h));
    }
    tag.push_str(" alt=\"image\">");
    tag
}

/// A message's text to edit: plain, with its mentions written `@Name` as
/// you'd type them. Teams' newer clients mention someone with one `<at>`
/// per word of their name; those come together again as one. `mentioned`
/// says who each `<at>` (by `id`) mentions, if a person. Also returns those
/// people, by user ID with the name the text gives them.
pub fn to_editable(
    html: &str,
    mentioned: impl Fn(i64) -> Option<String>,
) -> (String, Vec<(String, String)>) {
    enum Piece<'a> {
        Html(&'a str),
        /// Who it mentions, if a person, and its text.
        At(Option<String>, String),
    }
    let mut pieces = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        let (before, tag_and_on) = rest.split_at(start);
        let Some(end) = tag_end(tag_and_on) else {
            break;
        };
        let tag = &tag_and_on[..=end];
        let is_at = tag.len() > 3
            && tag[1..3].eq_ignore_ascii_case("at")
            && tag[3..].starts_with(|c: char| c.is_ascii_whitespace() || c == '>');
        let close = tag_and_on.to_ascii_lowercase().find("</at>");
        pieces.push(Piece::Html(before));
        match (is_at, close) {
            (true, Some(close)) => {
                let name = to_text(&tag_and_on[end + 1..close]).trim().to_owned();
                let user = attribute(tag, "id")
                    .and_then(|id| id.trim().parse::<i64>().ok())
                    .and_then(&mentioned);
                pieces.push(Piece::At(user, name));
                rest = &tag_and_on[close + "</at>".len()..];
            }
            _ => {
                pieces.push(Piece::Html(tag));
                rest = &tag_and_on[end + 1..];
            }
        }
    }
    pieces.push(Piece::Html(rest));

    let blank = |html: &str| !html.contains('<') && decode(html).trim().is_empty();
    let mut rewritten = String::with_capacity(html.len());
    let mut people: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < pieces.len() {
        match &pieces[i] {
            Piece::Html(html) => rewritten.push_str(html),
            Piece::At(None, name) => rewritten.push_str(&escape(name)),
            Piece::At(Some(user), name) => {
                // Later `<at>`s for the same person, with only spaces
                // between, are more of their name.
                let mut name = name.clone();
                while let [Piece::Html(gap), Piece::At(Some(next), more), ..] = &pieces[i + 1..]
                    && next == user
                    && blank(gap)
                {
                    name.push(' ');
                    name.push_str(more);
                    i += 2;
                }
                rewritten.push('@');
                rewritten.push_str(&escape(&name));
                let person = (user.clone(), name);
                if !people.contains(&person) {
                    people.push(person);
                }
            }
        }
        i += 1;
    }
    (to_text(&rewritten), people)
}

fn run_style(tags: &[RichAnnotation]) -> RunStyle {
    let mut style = RunStyle::default();
    for tag in tags {
        match tag {
            RichAnnotation::Strong => style.bold = true,
            RichAnnotation::Emphasis => style.italic = true,
            RichAnnotation::Strikeout => style.strike = true,
            RichAnnotation::Code => style.code = true,
            RichAnnotation::Preformat(_) => style.pre = true,
            RichAnnotation::Image(src) => {
                style.image = Some(InlineImage {
                    url: src.trim().to_owned(),
                    size: None,
                })
            }
            RichAnnotation::Link(target) if target == MENTION_LINK => style.mention = true,
            RichAnnotation::Link(target) if target == MENTION_OF_YOU_LINK => {
                style.mention = true;
                style.mention_of_you = true;
            }
            RichAnnotation::Link(target) if target == SITE_LINK => style.site = true,
            RichAnnotation::Link(target) => style.link = Some(target.clone()),
            _ => {}
        }
    }
    style
}

/// Trim trailing spaces and blank lines at the ends; keep one blank line
/// where there were several.
fn tidy(lines: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in lines {
        let line = line.replace('\u{a0}', " ").trim_end().to_owned();
        if line.is_empty() {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(line);
            }
        } else {
            out.push(line);
        }
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// Rewrite the tags `html2text` would get wrong: `<p>` becomes `<div>`
/// (no gap between lines), `<emoji>` becomes its `alt` text, and `<at>`
/// becomes a link `styled_lines` recognizes, one kind for the `<at>`s
/// listed in `mention_links` and another for the rest (or plain text when
/// it's `None`). For drawing (`mention_links` given), links also get their
/// site after them, and bare addresses become links.
fn prepare(html: &str, mention_links: Option<&[i64]>) -> String {
    let drawing = mention_links.is_some();
    let mut out = String::with_capacity(html.len() + 32);
    let mut rest = html;
    // Inside an `<a>`: its site, if it has one, and its text so far.
    let mut anchor: Option<(Option<String>, String)> = None;
    let text =
        |out: &mut String, anchor: &mut Option<(Option<String>, String)>, t: &str| match anchor {
            Some((_, seen)) => {
                seen.push_str(t);
                out.push_str(t);
            }
            None if drawing => linkify(t, out),
            None => out.push_str(t),
        };
    while let Some(start) = rest.find('<') {
        text(&mut out, &mut anchor, &rest[..start]);
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        let closing = tag.starts_with("</");
        let name_start = if closing { 2 } else { 1 };
        let name_len = tag[name_start..]
            .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .unwrap_or(tag.len() - name_start);
        let name = tag[name_start..name_start + name_len].to_ascii_lowercase();
        let after_name = &tag[name_start + name_len..];
        match (name.as_str(), closing) {
            ("p", false) => {
                out.push_str("<div");
                out.push_str(after_name);
            }
            ("p", true) => out.push_str("</div>"),
            ("at", false) => match mention_links {
                Some(yours) => {
                    let id = attribute(tag, "id").and_then(|id| id.trim().parse::<i64>().ok());
                    let target = if id.is_some_and(|id| yours.contains(&id)) {
                        MENTION_OF_YOU_LINK
                    } else {
                        MENTION_LINK
                    };
                    out.push_str("<a href=\"");
                    out.push_str(target);
                    out.push_str("\">");
                }
                None => out.push_str("<span>"),
            },
            ("at", true) if mention_links.is_some() => out.push_str("</a>"),
            ("at", true) => out.push_str("</span>"),
            ("emoji", false) => {
                if let Some(alt) = attribute(tag, "alt") {
                    out.push_str(&alt.replace('<', "&lt;").replace('>', "&gt;"));
                }
            }
            ("emoji", true) => {}
            ("a", false) if drawing => {
                let site = attribute(tag, "href").and_then(|href| crate::open::site(&decode(href)));
                anchor = Some((site, String::new()));
                out.push_str(tag);
            }
            ("a", true) if drawing => {
                out.push_str(tag);
                if let Some((Some(site), seen)) = anchor.take()
                    && !seen.to_ascii_lowercase().contains(&site)
                {
                    let _ = write!(out, " <a href=\"{SITE_LINK}\">({})</a>", escape(&site));
                }
            }
            _ => out.push_str(tag),
        }
    }
    text(&mut out, &mut anchor, rest);
    out
}

/// The `id`s of the body's `<attachment>` tags, in order. Teams marks where
/// each file and quote goes with one; a quote's is the quoted message's id.
pub fn attachment_ids(html: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else { break };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        let name = tag[1..]
            .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("attachment")
            && let Some(id) = attribute(tag, "id")
        {
            ids.push(decode(id));
        }
    }
    ids
}

/// What you can open in a message, in order: its links (bare addresses
/// too) and inline images.
pub fn targets(html: &str) -> Vec<Target> {
    let mut out = Vec::new();
    let mut rest = html;
    // Inside an `<a href>`: its address and text so far.
    let mut anchor: Option<(String, String)> = None;
    let text = |out: &mut Vec<Target>, anchor: &mut Option<(String, String)>, t: &str| match anchor
    {
        Some((_, seen)) => seen.push_str(t),
        None => {
            for (_, url) in bare_urls(t) {
                let url = decode(url);
                out.push(Target {
                    kind: TargetKind::Link,
                    text: url.clone(),
                    url,
                });
            }
        }
    };
    while let Some(start) = rest.find('<') {
        text(&mut out, &mut anchor, &rest[..start]);
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        let closing = tag.starts_with("</");
        let name: String = tag[if closing { 2 } else { 1 }..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        match (name.as_str(), closing) {
            ("a", false) => {
                anchor = attribute(tag, "href")
                    .map(|href| (decode(href).trim().to_owned(), String::new()));
            }
            ("a", true) => {
                if let Some((url, seen)) = anchor.take() {
                    let words = decode(&seen);
                    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
                    out.push(Target {
                        kind: TargetKind::Link,
                        text: if words.is_empty() { url.clone() } else { words },
                        url,
                    });
                }
            }
            ("img", false) => {
                if let Some(src) = attribute(tag, "src") {
                    let alt = attribute(tag, "alt").map(decode).unwrap_or_default();
                    out.push(Target {
                        kind: TargetKind::Image,
                        text: if alt.trim().is_empty() {
                            "image".into()
                        } else {
                            alt.trim().to_owned()
                        },
                        url: decode(src).trim().to_owned(),
                    });
                }
            }
            ("emoji", false) => {
                if let (Some((_, seen)), Some(alt)) = (&mut anchor, attribute(tag, "alt")) {
                    seen.push_str(alt);
                }
            }
            ("br" | "p" | "div", _) => {
                if let Some((_, seen)) = &mut anchor {
                    seen.push(' ');
                }
            }
            _ => {}
        }
    }
    text(&mut out, &mut anchor, rest);
    out
}

/// The `<img>`s that say how big they are, by address. Teams writes both
/// `width="250" height="192.08"` and `style="width:250px; height:192px"`.
fn image_sizes(html: &str) -> Vec<(String, (u32, u32))> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        let is_img = tag
            .get(1..4)
            .is_some_and(|name| name.eq_ignore_ascii_case("img"))
            && tag[4..].starts_with(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>');
        if !is_img {
            continue;
        }
        let Some(src) = attribute(tag, "src") else {
            continue;
        };
        let style = attribute(tag, "style").map(decode).unwrap_or_default();
        let dimension = |name: &str| {
            attribute(tag, name)
                .and_then(css_pixels)
                .or_else(|| css_property(&style, name).and_then(css_pixels))
        };
        if let (Some(width), Some(height)) = (dimension("width"), dimension("height")) {
            out.push((decode(src).trim().to_owned(), (width, height)));
        }
    }
    out
}

/// `value` from `name: value` in a `style` attribute.
fn css_property<'a>(style: &'a str, name: &str) -> Option<&'a str> {
    style.split(';').find_map(|declaration| {
        let (property, value) = declaration.split_once(':')?;
        property
            .trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

/// `250`, `250px` or `192.083` as whole pixels; nothing for other units.
fn css_pixels(value: &str) -> Option<u32> {
    let value = value.trim();
    let number = value.strip_suffix("px").unwrap_or(value).trim();
    let pixels: f32 = number.parse().ok()?;
    (pixels.is_finite() && (1.0..=100_000.0).contains(&pixels)).then(|| pixels.round() as u32)
}

/// Bare addresses in text as links. `text` is still HTML-escaped.
fn linkify(text: &str, out: &mut String) {
    let mut done = 0;
    for (at, url) in bare_urls(text) {
        out.push_str(&text[done..at]);
        let _ = write!(out, "<a href=\"{}\">{url}</a>", url.replace('"', "&quot;"));
        done = at + url.len();
    }
    out.push_str(&text[done..]);
}

/// `http://` and `https://` addresses in HTML-escaped text, with where
/// each starts. An address ends at a space or a tag, and leaves out
/// punctuation that ends a sentence around it.
fn bare_urls(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| text[from..].find(scheme))
        .min()
        .map(|i| from + i)
    {
        let rest = &text[at..];
        let mut len = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\u{a0}'))
            .unwrap_or(rest.len());
        for stop in ["&nbsp;", "&lt;", "&gt;", "&quot;"] {
            if let Some(i) = rest[..len].find(stop) {
                len = i;
            }
        }
        let mut url = &rest[..len];
        loop {
            let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);
            let trimmed = if trimmed.ends_with(')')
                && trimmed.matches('(').count() < trimmed.matches(')').count()
            {
                &trimmed[..trimmed.len() - 1]
            } else {
                trimmed
            };
            if trimmed.len() == url.len() {
                break;
            }
            url = trimmed;
        }
        let preceded_by_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if url.len() > url.find("//").unwrap_or(0) + 2 && !preceded_by_word {
            found.push((at, url));
        }
        from = at + len.max(1);
    }
    found
}

/// Decode the entities Teams writes: `&amp;`, `&lt;`, `&gt;`, `&quot;`,
/// `&apos;`, `&nbsp;` and numeric ones.
fn decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let entity = rest[1..]
            .find(';')
            .filter(|&end| end <= 10)
            .map(|end| &rest[1..=end]);
        let decoded = entity.and_then(|e| match e {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => {
                let code = match e.strip_prefix('#')? {
                    hex if hex.starts_with(['x', 'X']) => {
                        u32::from_str_radix(&hex[1..], 16).ok()?
                    }
                    dec => dec.parse().ok()?,
                };
                char::from_u32(code)
            }
        });
        match (entity, decoded) {
            (Some(e), Some(c)) => {
                out.push(c);
                rest = &rest[e.len() + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Index of the `>` that ends the tag at the start of `s`, skipping quoted
/// attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate().skip(1) {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// The value of attribute `name` in a start tag, as written (entities
/// still encoded).
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let at = from + found;
        from = at + name.len();
        let before_ok = lower[..at].ends_with(|c: char| c.is_ascii_whitespace());
        let after = lower[from..].trim_start();
        if !before_ok || !after.starts_with('=') {
            continue;
        }
        let value_start = tag.len() - after.len() + 1;
        let value = tag[value_start..].trim_start();
        let quote = value.chars().next()?;
        if quote == '"' || quote == '\'' {
            let inner = &value[1..];
            return inner.find(quote).map(|end| &inner[..end]);
        }
        let end = value
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(value.len());
        return Some(&value[..end]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[StyledLine]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.iter().map(|r| r.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn mentions_in_what_you_write() {
        let names = ["Robin", "Robin Kline", "Megan Bowen"];
        let (html, who) = text_with_mentions(
            "@Robin Kline and @Megan Bowen: <ok>\n@Robin, mail robin@Robin Kline.com @Nobody @Robinson",
            &names,
        );
        assert_eq!(
            html,
            "<at id=\"0\">Robin Kline</at> and <at id=\"1\">Megan Bowen</at>: &lt;ok&gt;<br>\
             <at id=\"2\">Robin</at>, mail robin@Robin Kline.com @Nobody @Robinson"
        );
        assert_eq!(who, [1, 2, 0]);
        assert_eq!(
            text_with_mentions("a & b", &[]),
            ("a &amp; b".into(), vec![])
        );
        // Names are escaped too.
        let (html, _) = text_with_mentions("@A<b>", &["A<b>"]);
        assert_eq!(html, "<at id=\"0\">A&lt;b&gt;</at>");
    }

    #[test]
    fn images_you_send() {
        assert_eq!(
            hosted_image(1, Some((1920, 1080))),
            "<img src=\"../hostedContents/1/$value\" width=\"500\" height=\"281\" alt=\"image\">"
        );
        assert_eq!(
            hosted_image(2, Some((100, 900))),
            "<img src=\"../hostedContents/2/$value\" width=\"44\" height=\"400\" alt=\"image\">"
        );
        assert_eq!(
            hosted_image(3, Some((30, 20))),
            "<img src=\"../hostedContents/3/$value\" width=\"30\" height=\"20\" alt=\"image\">"
        );
        assert_eq!(
            hosted_image(4, None),
            "<img src=\"../hostedContents/4/$value\" alt=\"image\">"
        );
    }

    #[test]
    fn text_to_edit() {
        let who = |id: i64| match id {
            0 | 1 => Some("u-robin".to_owned()),
            2 => Some("u-megan".to_owned()),
            _ => None,
        };
        // Newer Teams: one `<at>` per word of a name.
        let (text, people) = to_editable(
            "<attachment id=\"17\"></attachment><p>Hi <at id=\"0\">Robin</at>&nbsp;<at id=\"1\">Kline</at> \
             and <at id=\"2\">Megan</at>, <at id=\"3\">everyone</at>: a &lt;b&gt;</p><p>two</p>",
            who,
        );
        assert_eq!(text, "Hi @Robin Kline and @Megan, everyone: a <b>\ntwo");
        assert_eq!(
            people,
            [
                ("u-robin".to_owned(), "Robin Kline".to_owned()),
                ("u-megan".to_owned(), "Megan".to_owned())
            ]
        );
        // Sent back, it's the same mentions.
        let names: Vec<&str> = people.iter().map(|(_, n)| n.as_str()).collect();
        let (html, mentioned) = text_with_mentions(&text, &names);
        assert_eq!(mentioned, [0, 1]);
        assert!(html.starts_with("Hi <at id=\"0\">Robin Kline</at> and <at id=\"1\">Megan</at>"));
        // Words between keep two mentions apart.
        let (text, people) = to_editable("<at id=\"0\">Robin</at> or <at id=\"1\">Robin</at>", who);
        assert_eq!(text, "@Robin or @Robin");
        assert_eq!(people.len(), 1);
    }

    #[test]
    fn paragraphs_have_no_gaps_but_empty_lines_stay() {
        let html = "<p>one</p><p>two</p><p>&nbsp;</p><p>three</p><p>&nbsp;</p>";
        assert_eq!(to_text(html), "one\ntwo\n\nthree");
        assert_eq!(
            plain(&styled_lines(html, 40, &[])),
            ["one", "two", "", "three"]
        );
    }

    #[test]
    fn plain_text_bodies_keep_their_lines() {
        let html = text_to_html("a <b> & c\n\nd");
        assert_eq!(html, "a &lt;b&gt; &amp; c<br><br>d");
        assert_eq!(to_text(&html), "a <b> & c\n\nd");
    }

    #[test]
    fn emoji_become_their_alt_text() {
        let html = r#"<p>nice <emoji id="smile" alt="😄" title="Smile"></emoji>!</p>"#;
        assert_eq!(to_text(html), "nice 😄!");
        let html = r#"<p><emoji alt='&lt;3' title="Heart"/></p>"#;
        assert_eq!(to_text(html), "<3");
        // data-alt isn't alt.
        assert_eq!(to_text(r#"<emoji data-alt="x"></emoji>y"#), "y");
    }

    #[test]
    fn mentions() {
        let html = r#"<p>Hi <at id="0">Robin Kline</at>, see this</p>"#;
        assert_eq!(to_text(html), "Hi Robin Kline, see this");
        let lines = styled_lines(html, 60, &[]);
        let mention = lines[0].iter().find(|r| r.style.mention).expect("mention");
        assert_eq!(mention.text, "Robin Kline");
        assert!(!mention.style.mention_of_you);
        assert!(lines[0].iter().all(|r| r.style.link.is_none()));
    }

    #[test]
    fn mentions_of_you() {
        // Teams writes a two-word name as two mentions.
        let html = r#"<p><at id="0">Robin</at>&nbsp;<at id="1">Kline</at> and <at id="2">Megan</at>&nbsp;<at id='3'>Bowen</at></p>"#;
        let lines = styled_lines(html, 60, &[2, 3]);
        let yours: Vec<&str> = lines[0]
            .iter()
            .filter(|r| r.style.mention_of_you)
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(yours, ["Megan", "Bowen"]);
        let others: Vec<&str> = lines[0]
            .iter()
            .filter(|r| r.style.mention && !r.style.mention_of_you)
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(others, ["Robin", "Kline"]);
    }

    #[test]
    fn styles_links_code_and_images() {
        let html = concat!(
            r#"<p><strong>bold</strong> <em>it</em> <a href="https://example.com">link</a> <code>x</code></p>"#,
            r#"<pre><code>fn main() {}</code></pre>"#,
            r#"<p><img src="https://graph.microsoft.com/v1.0/x/hostedContents/1/$value" alt="image"></p>"#,
        );
        let lines = styled_lines(html, 60, &[]);
        let find = |text: &str| {
            lines
                .iter()
                .flatten()
                .find(|r| r.text == text)
                .unwrap_or_else(|| panic!("{text} in {lines:?}"))
                .style
                .clone()
        };
        assert!(find("bold").bold);
        assert!(find("it").italic);
        assert_eq!(find("link").link.as_deref(), Some("https://example.com"));
        assert!(find("x").code);
        assert!(find("fn main() {}").pre);
        assert!(find("[image]").image.is_some());
    }

    #[test]
    fn images_keep_their_address_and_size() {
        let html = concat!(
            r#"<p>Look</p><p><img alt="image" src="https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/a/$value" "#,
            r#"width="250" height="192.08333333333334" style="vertical-align:bottom; width:250px; height:192px"></p>"#,
            r#"<p><IMG src='https://media0.giphy.com/media/x/giphy.gif?cid=1&amp;ct=g' style="max-width:90px; WIDTH: 120px;height:80px"/></p>"#,
            r#"<p><img src="https://e.example/no-size.png" width="40%" height="20"></p>"#,
        );
        let images: Vec<InlineImage> = styled_lines(html, 100_000, &[])
            .into_iter()
            .flatten()
            .filter_map(|run| run.style.image)
            .collect();
        assert_eq!(
            images,
            [
                InlineImage {
                    url: "https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/a/$value"
                        .into(),
                    size: Some((250, 192)),
                },
                InlineImage {
                    url: "https://media0.giphy.com/media/x/giphy.gif?cid=1&ct=g".into(),
                    size: Some((120, 80)),
                },
                InlineImage {
                    url: "https://e.example/no-size.png".into(),
                    size: None,
                },
            ]
        );
    }

    #[test]
    fn links_name_their_site() {
        let html = concat!(
            r#"<p>See <a href="https://www.github.com/o/r/pull/1">the PR</a>, "#,
            r#"<a href="https://example.com/a" title="x">https://example.com/a</a> and "#,
            r#"<a href="mailto:robin@example.com">Robin</a></p>"#,
        );
        let lines = styled_lines(html, 200, &[]);
        assert_eq!(
            plain(&lines),
            ["See the PR (github.com), https://example.com/a and Robin"]
        );
        let site: Vec<&str> = lines[0]
            .iter()
            .filter(|r| r.style.site)
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(site, ["(github.com)"]);
        assert!(
            lines[0]
                .iter()
                .filter(|r| r.style.site)
                .all(|r| r.style.link.is_none())
        );
        // Plain text (search, notifications) doesn't name the site.
        assert_eq!(
            to_text(html),
            "See [the PR], [https://example.com/a] and [Robin]"
        );
    }

    #[test]
    fn bare_addresses_become_links() {
        let html = "<p>see https://example.com/a?b=1&amp;c=2. Or (https://en.wikipedia.org/wiki/A_(b)), &lt;http://x.org&gt; xhttp://no</p>";
        let lines = styled_lines(html, 200, &[]);
        let links: Vec<(&str, &str)> = lines[0]
            .iter()
            .filter_map(|r| Some((r.text.as_str(), r.style.link.as_deref()?)))
            .collect();
        assert_eq!(
            links,
            [
                (
                    "https://example.com/a?b=1&c=2",
                    "https://example.com/a?b=1&c=2"
                ),
                (
                    "https://en.wikipedia.org/wiki/A_(b)",
                    "https://en.wikipedia.org/wiki/A_(b)"
                ),
                ("http://x.org", "http://x.org"),
            ]
        );
        assert_eq!(
            plain(&lines),
            [
                "see https://example.com/a?b=1&c=2. Or (https://en.wikipedia.org/wiki/A_(b)), <http://x.org> xhttp://no"
            ]
        );
        // Not inside a link or a mention.
        let html = r#"<a href="https://a.example">https://b.example</a>"#;
        let lines = styled_lines(html, 200, &[]);
        assert_eq!(lines[0][0].style.link.as_deref(), Some("https://a.example"));
    }

    #[test]
    fn targets_in_order() {
        let html = concat!(
            r#"<p>Hi <at id="0">Robin</at>, <a href="https://github.com/o/r?a=1&amp;b=2">the&nbsp;<b>PR</b></a> "#,
            r#"<img src="https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/x/$value" alt="image"> "#,
            r#"and https://example.com/z. <a href="https://e.example"><img src="https://e.example/i.gif"></a></p>"#,
            r#"<p><img src='https://g.example/1.png'><a name="n">anchor</a></p>"#,
        );
        let all = targets(html);
        let got: Vec<(TargetKind, &str, &str)> = all
            .iter()
            .map(|t| (t.kind, t.text.as_str(), t.url.as_str()))
            .collect();
        use TargetKind::{Image, Link};
        assert_eq!(
            got,
            [
                (Link, "the PR", "https://github.com/o/r?a=1&b=2"),
                (
                    Image,
                    "image",
                    "https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/x/$value"
                ),
                (Link, "https://example.com/z", "https://example.com/z"),
                (Image, "image", "https://e.example/i.gif"),
                (Link, "https://e.example", "https://e.example"),
                (Image, "image", "https://g.example/1.png"),
            ]
        );
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode("a&amp;b&lt;&gt;&quot;&apos;&#39;&#x41;&nbsp;"),
            "a&b<>\"''A\u{a0}"
        );
        assert_eq!(decode("AT&T & co;&bogus;"), "AT&T & co;&bogus;");
    }

    #[test]
    fn wraps_to_width() {
        let lines = styled_lines("<p>one two three four five six</p>", 10, &[]);
        assert!(lines.len() >= 3);
        assert!(plain(&lines).iter().all(|l| l.chars().count() <= 10));
    }

    #[test]
    fn leaves_other_tags_alone() {
        assert_eq!(
            prepare(
                r#"<pre>a</pre><param x="1"><attachment id="1"></attachment>"#,
                Some(&[])
            ),
            r#"<pre>a</pre><param x="1"><attachment id="1"></attachment>"#
        );
        assert_eq!(
            prepare(r#"<P class="x">a</P>"#, Some(&[])),
            r#"<div class="x">a</div>"#
        );
        assert_eq!(prepare("a < b", Some(&[])), "a < b");
        assert_eq!(
            prepare(r#"<a title="x>y">t</a>"#, Some(&[])),
            r#"<a title="x>y">t</a>"#
        );
    }

    #[test]
    fn attachment_ids_in_order() {
        assert_eq!(
            attachment_ids(
                r#"<attachment id="1765000000001"></attachment><p>yes &amp; <ATTACHMENT ID='a&amp;b'/></p>"#
            ),
            ["1765000000001", "a&b"]
        );
        assert!(attachment_ids("<p>no <attach>ments</attach></p>").is_empty());
    }

    #[test]
    fn system_event_bodies_are_empty() {
        assert_eq!(to_text("<systemEventMessage/>"), "");
        assert!(styled_lines("<systemEventMessage/>", 40, &[]).is_empty());
    }
}
