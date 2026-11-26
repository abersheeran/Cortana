use std::borrow::Cow;

use cortana_channel_telegram::escape_html;
use cortana_claude_code::{Permission, Question, SessionInfo};
use serde_json::Value;

use crate::prompt_surface::PromptContext;

pub(crate) const BODY_LIMIT: usize = 3300;

/// How owner prompt text is rendered.
#[derive(Clone, Copy)]
pub(crate) enum Format {
    Html,
    Plain,
}

impl Format {
    fn literal(self, text: &str) -> String {
        let text = text
            .chars()
            .map(|ch| {
                if ch.is_control() && !matches!(ch, '\n' | '\t') {
                    '�'
                } else {
                    ch
                }
            })
            .collect::<String>();
        match self {
            Self::Html => escape_html(&text),
            Self::Plain => text,
        }
    }

    /// `text` escaped for this format and cut to `limit` bytes, ending with `…` when cut.
    pub(crate) fn excerpt(self, text: &str, limit: usize) -> String {
        let text = self.literal(text);
        if text.len() <= limit {
            return text;
        }
        if limit < '…'.len_utf8() {
            return String::new();
        }
        let mut end = limit - '…'.len_utf8();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut prefix = &text[..end];
        if matches!(self, Self::Html)
            && let Some((before, entity)) = prefix.rsplit_once('&')
            && !entity.contains(';')
        {
            prefix = before;
        }
        format!("{prefix}…")
    }
}

/// A prompt body that keeps Telegram HTML within one message.
pub(crate) struct Body {
    pub(crate) text: String,
    format: Format,
}

impl Body {
    /// A body that starts with a bold heading.
    pub(crate) fn start(format: Format, heading: &str) -> Self {
        let mut body = Self {
            text: String::new(),
            format,
        };
        body.add(heading, 230, ("<b>", "</b>"));
        body
    }

    fn new(format: Format, session: &SessionInfo, heading: &str, context: &PromptContext) -> Self {
        let mut body = Self::start(format, heading);
        body.topic(context);
        if context.background() {
            body.line("来源：后台任务", 80);
        }
        body.line(&format!("会话：{}", session.title), 210);
        body.line(&format!("目录：{}", session.cwd.to_string_lossy()), 450);
        body.text.push('\n');
        body
    }

    pub(crate) fn topic(&mut self, context: &PromptContext) {
        if let Some(title) = &context.topic_title {
            self.line(&format!("话题：{title}"), 210);
        }
    }

    /// Adds a line of literal text cut to `limit` bytes and to the room left.
    pub(crate) fn line(&mut self, text: &str, limit: usize) {
        self.add(text, limit, ("", ""));
    }

    /// Adds preformatted literal text cut to `limit` bytes and to the room left.
    pub(crate) fn code(&mut self, text: &str, limit: usize) {
        self.add(text, limit, ("<pre>", "</pre>"));
    }

    /// Adds a complete literal line if it fits in the remaining message space.
    pub(crate) fn line_whole(&mut self, text: &str) -> bool {
        self.add_whole(text, ("", ""))
    }

    /// Adds a complete preformatted block if it fits after escaping.
    pub(crate) fn code_whole(&mut self, text: &str) -> bool {
        self.add_whole(text, ("<pre>", "</pre>"))
    }

    fn add_whole(&mut self, text: &str, tags: (&str, &str)) -> bool {
        let (open, close) = match self.format {
            Format::Html => tags,
            Format::Plain => ("", ""),
        };
        let newline = !self.text.is_empty();
        let used = self.text.len() + usize::from(newline) + open.len() + close.len();
        if used.saturating_add(text.len()) > BODY_LIMIT {
            return false;
        }
        let literal: Cow<'_, str> = match self.format {
            Format::Html => escape_html(text).into(),
            Format::Plain => text.into(),
        };
        if used + literal.len() > BODY_LIMIT {
            return false;
        }
        if newline {
            self.text.push('\n');
        }
        self.text.push_str(open);
        self.text.push_str(&literal);
        self.text.push_str(close);
        true
    }

    fn add(&mut self, text: &str, limit: usize, tags: (&str, &str)) {
        let (open, close) = match self.format {
            Format::Html => tags,
            Format::Plain => ("", ""),
        };
        let remaining = BODY_LIMIT.saturating_sub(self.text.len() + 1 + open.len() + close.len());
        if remaining == 0 || text.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(open);
        self.text
            .push_str(&self.format.excerpt(text, limit.min(remaining)));
        self.text.push_str(close);
    }
}

pub(super) fn permission(
    format: Format,
    session: &SessionInfo,
    request: &Permission,
    context: &PromptContext,
) -> String {
    let mut body = Body::new(
        format,
        session,
        &format!("Claude Code 请求使用 {}", request.tool),
        context,
    );
    if let Some(path) = &request.blocked_path {
        body.line(&format!("受限路径：{path}"), 350);
    }
    let input = &request.input;
    let field = |name: &str| input[name].as_str();
    match request.tool.as_str() {
        "Bash" if field("command").is_some() => {
            if let Some(description) = &request.description {
                body.line(description, 400);
            }
            body.code(field("command").unwrap(), BODY_LIMIT);
        }
        "Edit" | "MultiEdit" => {
            file_path(&mut body, input);
            let edits = input["edits"].as_array();
            let edit = edits.and_then(|edits| edits.first()).unwrap_or(input);
            match (edit["old_string"].as_str(), edit["new_string"].as_str()) {
                (Some(old), Some(new)) => {
                    body.line("修改前", 10);
                    body.code(&first_lines(old), 650);
                    body.line("修改后", 10);
                    body.code(&first_lines(new), 650);
                }
                _ => body.code(&pretty(edit), BODY_LIMIT),
            }
            if let Some(edits) = edits
                && edits.len() > 1
            {
                body.line(&format!("另有 {} 处修改", edits.len() - 1), 60);
            }
        }
        "Write" | "NotebookEdit" => {
            file_path(&mut body, input);
            if let Some(content) = field("content").or_else(|| field("new_source")) {
                body.code(&first_lines(content), BODY_LIMIT);
            } else {
                body.code(&pretty(input), BODY_LIMIT);
            }
        }
        "WebFetch" if field("url").is_some() => body.code(field("url").unwrap(), BODY_LIMIT),
        "ExitPlanMode" if field("plan").is_some() => {
            let plan = field("plan").unwrap();
            match format {
                Format::Html => body.line(plan, BODY_LIMIT),
                Format::Plain => {
                    body.text.push('\n');
                    body.text.push_str(&format.literal(plan));
                }
            }
        }
        _ => body.code(&pretty(input), BODY_LIMIT),
    }
    body.text
}

fn file_path(body: &mut Body, input: &Value) {
    if let Some(path) = input["file_path"]
        .as_str()
        .or_else(|| input["notebook_path"].as_str())
    {
        body.line(path, 480);
    }
}

fn first_lines(text: &str) -> Cow<'_, str> {
    match text.match_indices('\n').nth(7) {
        Some((end, _)) if end + 1 < text.len() => format!("{}\n…", &text[..end]).into(),
        _ => text.into(),
    }
}

fn pretty(input: &Value) -> String {
    serde_json::to_string_pretty(input).expect("JSON value serializes")
}

pub(super) fn question(
    format: Format,
    session: &SessionInfo,
    question: &Question,
    context: &PromptContext,
) -> String {
    let mut body = Body::new(format, session, "Claude Code 提问", context);
    body.add(&question.header, 220, ("<b>", "</b>"));
    body.line(&question.question, 720);
    body.text.push('\n');
    let option_budget = BODY_LIMIT.saturating_sub(body.text.len()) / question.options.len().max(1);
    for (index, option) in question.options.iter().enumerate() {
        let label = match format {
            Format::Plain => format!("{}. {}", index + 1, option.label),
            Format::Html => option.label.clone(),
        };
        body.add(&label, (option_budget / 3).min(160), ("<b>", "</b>"));
        body.line(&option.description, (option_budget / 2).min(300));
    }
    body.text
}
