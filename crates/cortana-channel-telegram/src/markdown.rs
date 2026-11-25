//! Markdown rendered as Telegram HTML and split into messages.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::escape_html;

/// Telegram's message limit in UTF-16 units of visible text.
const LIMIT: usize = 4096;
const SCHEMES: [&str; 4] = ["http://", "https://", "tg://", "mailto:"];
const RULE: &str = "──────────";

/// Render Markdown as Telegram HTML. Parser events are balanced, so any prefix of
/// Markdown, including an unclosed fence or emphasis, renders to balanced tags.
pub(crate) fn render(markdown: &str) -> String {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer::default();
    for event in Parser::new_ext(markdown, options) {
        renderer.event(event);
    }
    let mut html = renderer.html;
    html.truncate(html.trim_end().len());
    html
}

/// Split HTML from [`render`] into messages within Telegram's limit. A message
/// ends after its last newline when it has one. Tags open at a split are closed
/// there and reopened at the start of the next message.
pub(crate) fn split(html: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut open = Vec::new();
    let mut reopen = String::new();
    let mut start = 0;
    let mut units = 0;
    // Byte offset just after the last newline, the units through it, and the open tags.
    let mut cut: Option<(usize, usize, Vec<&str>)> = None;
    let mut at = 0;
    while at < html.len() {
        let rest = &html[at..];
        if rest.starts_with('<') {
            let len = rest.find('>').map_or(rest.len(), |end| end + 1);
            if rest.starts_with("</") {
                open.pop();
            } else {
                open.push(&rest[..len]);
            }
            at += len;
            continue;
        }
        let (len, width) = if rest.starts_with('&') {
            (rest.find(';').map_or(1, |end| end + 1), 1)
        } else {
            let ch = rest.chars().next().expect("rest is not empty");
            (ch.len_utf8(), ch.len_utf16())
        };
        while units + width > LIMIT {
            let (end, used, tags) = cut.take().unwrap_or_else(|| (at, units, open.clone()));
            push(&mut parts, &reopen, &html[start..end], &tags);
            reopen = tags.concat();
            start = end;
            units -= used;
        }
        units += width;
        at += len;
        if rest.starts_with('\n') {
            cut = Some((at, units, open.clone()));
        }
    }
    push(&mut parts, &reopen, &html[start..], &open);
    parts
}

/// Return the visible text of HTML from [`render`].
pub(crate) fn plain(html: &str) -> String {
    let mut text = String::new();
    let mut rest = html;
    while let Some(at) = rest.find(['<', '&']) {
        text.push_str(&rest[..at]);
        rest = &rest[at..];
        let close = if rest.starts_with('<') { '>' } else { ';' };
        let end = rest.find(close).map_or(rest.len(), |end| end + 1);
        if rest.starts_with('&') {
            text.push_str(match &rest[..end] {
                "&amp;" => "&",
                "&lt;" => "<",
                "&gt;" => ">",
                "&quot;" => "\"",
                "&#39;" => "'",
                entity => entity,
            });
        }
        rest = &rest[end..];
    }
    text.push_str(rest);
    text
}

fn push(parts: &mut Vec<String>, reopen: &str, body: &str, open: &[&str]) {
    let mut part = format!("{reopen}{body}");
    for tag in open.iter().rev() {
        let name = tag[1..].split([' ', '>']).next().unwrap_or_default();
        part.push_str(&format!("</{name}>"));
    }
    if !plain(&part).trim().is_empty() {
        parts.push(part);
    }
}

#[derive(Default)]
struct Renderer {
    html: String,
    /// Newlines owed before the next content.
    gap: usize,
    /// Marker of a list item whose content has not started.
    item: Option<String>,
    /// Next number of each open list, or `None` for bullets.
    lists: Vec<Option<u64>>,
    quotes: usize,
    /// Open links and images. Nested ones are `None` and render only their text.
    links: Vec<Option<Link>>,
    /// Opening tags and text of the open code block.
    code: Option<(String, String)>,
    cells: usize,
}

struct Link {
    url: String,
    /// Where the link's text starts in the output.
    start: usize,
    anchor: bool,
}

impl Renderer {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => match &mut self.code {
                Some((_, code)) => code.push_str(&text),
                None => self.text(&text),
            },
            Event::Code(code) if self.in_anchor() => self.text(&code),
            Event::Code(code) => {
                self.open("<code>");
                self.html.push_str(&escape_html(&code));
                self.html.push_str("</code>");
            }
            Event::Html(text)
            | Event::InlineHtml(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text)
            | Event::FootnoteReference(text) => self.text(&text),
            Event::SoftBreak | Event::HardBreak => self.html.push('\n'),
            Event::Rule => {
                self.text(RULE);
                self.block_end();
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "☑" } else { "☐" };
                match &mut self.item {
                    Some(marker) => match marker.strip_suffix("• ") {
                        Some(indent) => *marker = format!("{indent}{mark} "),
                        None => marker.push_str(&format!("{mark} ")),
                    },
                    None => self.text(&format!("{mark} ")),
                }
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { .. } | Tag::Strong => self.open("<b>"),
            Tag::Emphasis => self.open("<i>"),
            Tag::Strikethrough => self.open("<s>"),
            Tag::BlockQuote(_) => {
                if self.quotes == 0 {
                    self.open("<blockquote>");
                }
                self.quotes += 1;
            }
            Tag::CodeBlock(kind) => {
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().filter(|name| {
                        name.chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || "_+#.-".contains(ch))
                    }),
                    CodeBlockKind::Indented => None,
                };
                let open = match language {
                    Some(name) => format!("<pre><code class=\"language-{name}\">"),
                    None => "<pre>".into(),
                };
                self.code = Some((open, String::new()));
            }
            Tag::List(first) => {
                if !self.lists.is_empty() {
                    // An item that opens with a list still shows its own marker.
                    if let Some(marker) = self.item.take() {
                        self.flush();
                        self.html.push_str(marker.trim_end());
                    }
                    self.gap = self.gap.max(1);
                }
                self.lists.push(first);
            }
            Tag::Item => {
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "• ".into(),
                };
                self.item = Some(indent + &marker);
            }
            Tag::TableHead => {
                self.cells = 0;
                self.open("<b>");
            }
            Tag::TableRow => self.cells = 0,
            Tag::TableCell => {
                if self.cells > 0 {
                    self.text(" | ");
                }
                self.cells += 1;
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.link(dest_url.into_string())
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock | TagEnd::Table => self.block_end(),
            TagEnd::Heading(_) => {
                self.html.push_str("</b>");
                self.block_end();
            }
            TagEnd::Strong => self.html.push_str("</b>"),
            TagEnd::Emphasis => self.html.push_str("</i>"),
            TagEnd::Strikethrough => self.html.push_str("</s>"),
            TagEnd::BlockQuote(_) => {
                self.quotes -= 1;
                if self.quotes == 0 {
                    self.html.push_str("</blockquote>");
                }
                self.block_end();
            }
            TagEnd::CodeBlock => {
                if let Some((open, code)) = self.code.take() {
                    self.open(&open);
                    self.html
                        .push_str(&escape_html(code.trim_end_matches('\n')));
                    self.html.push_str(if open == "<pre>" {
                        "</pre>"
                    } else {
                        "</code></pre>"
                    });
                }
                self.block_end();
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.block_end();
            }
            TagEnd::Item => {
                if self.item.is_some() {
                    self.flush();
                }
                self.gap = self.gap.max(1);
            }
            TagEnd::TableHead => {
                self.html.push_str("</b>");
                self.gap = self.gap.max(1);
            }
            TagEnd::TableRow => self.gap = self.gap.max(1),
            TagEnd::Link | TagEnd::Image => self.end_link(),
            _ => {}
        }
    }

    fn link(&mut self, url: String) {
        if !self.links.is_empty() {
            self.links.push(None);
            return;
        }
        self.flush();
        let anchor = SCHEMES.iter().any(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        });
        if anchor {
            self.html
                .push_str(&format!("<a href=\"{}\">", escape_html(&url)));
        }
        self.links.push(Some(Link {
            url,
            start: self.html.len(),
            anchor,
        }));
    }

    fn end_link(&mut self) {
        let Some(Some(Link { url, start, anchor })) = self.links.pop() else {
            return;
        };
        let url = escape_html(&url);
        let text = &self.html[start..];
        if text.is_empty() {
            self.html.push_str(&url);
        } else if !anchor && text != url {
            self.html.push_str(&format!(" ({url})"));
        }
        if anchor {
            self.html.push_str("</a>");
        }
    }

    fn in_anchor(&self) -> bool {
        matches!(self.links.first(), Some(Some(link)) if link.anchor)
    }

    fn text(&mut self, text: &str) {
        self.flush();
        self.html.push_str(&escape_html(text));
    }

    fn open(&mut self, tag: &str) {
        self.flush();
        self.html.push_str(tag);
    }

    /// Write owed newlines and any pending list marker before new content.
    fn flush(&mut self) {
        if !self.html.is_empty() {
            let have = self.html.len() - self.html.trim_end_matches('\n').len();
            let owed = self.gap.saturating_sub(have);
            self.html.extend(std::iter::repeat_n('\n', owed));
        }
        self.gap = 0;
        if let Some(marker) = self.item.take() {
            self.html.push_str(&marker);
        }
    }

    fn block_end(&mut self) {
        let gap = if self.lists.is_empty() { 2 } else { 1 };
        self.gap = self.gap.max(gap);
    }
}

#[cfg(test)]
mod tests;
