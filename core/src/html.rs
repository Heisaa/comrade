//! Teams message HTML: plain text for search and previews, and styled runs
//! for drawing.
//!
//! Teams writes each line as its own `<p>` and an empty line as
//! `<p>&nbsp;</p>`, so paragraphs are drawn without gaps between them. Two
//! Teams tags need help before `html2text` sees them: `<at>` (a mention)
//! and `<emoji alt="😄">`, which has no text of its own.

use html2text::render::RichAnnotation;

/// Link targets given to mentions in [`styled_lines`].
const MENTION_LINK: &str = "comrade:mention";
const MENTION_OF_YOU_LINK: &str = "comrade:mention-of-you";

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
    pub image: bool,
    pub link: Option<String>,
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
    let Ok(lines) = html2text::config::rich().lines_from_read(prepared.as_bytes(), width.max(8))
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
    let lines: Vec<StyledLine> = lines
        .iter()
        .map(|line| {
            line.tagged_strings()
                .map(|ts| {
                    let style = run_style(&ts.tag);
                    let text = if style.image {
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

fn run_style(tags: &[RichAnnotation]) -> RunStyle {
    let mut style = RunStyle::default();
    for tag in tags {
        match tag {
            RichAnnotation::Strong => style.bold = true,
            RichAnnotation::Emphasis => style.italic = true,
            RichAnnotation::Strikeout => style.strike = true,
            RichAnnotation::Code => style.code = true,
            RichAnnotation::Preformat(_) => style.pre = true,
            RichAnnotation::Image(_) => style.image = true,
            RichAnnotation::Link(target) if target == MENTION_LINK => style.mention = true,
            RichAnnotation::Link(target) if target == MENTION_OF_YOU_LINK => {
                style.mention = true;
                style.mention_of_you = true;
            }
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
/// it's `None`).
fn prepare(html: &str, mention_links: Option<&[i64]>) -> String {
    let mut out = String::with_capacity(html.len() + 32);
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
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
            _ => out.push_str(tag),
        }
    }
    out.push_str(rest);
    out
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
        assert!(find("[image]").image);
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
    fn system_event_bodies_are_empty() {
        assert_eq!(to_text("<systemEventMessage/>"), "");
        assert!(styled_lines("<systemEventMessage/>", 40, &[]).is_empty());
    }
}
