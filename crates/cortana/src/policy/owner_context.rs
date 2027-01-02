use std::collections::{HashMap, VecDeque};

use cortana_core::{
    BoxError, EntryKind, Message, RunContext, Tape, TapeEntry, ToolCall, ToolContext,
};
use cortana_mcp::Target;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{paths::invisible, redact_secrets, secrets::visible};
use crate::{
    CLI_TAPE,
    app::{run_space, strip_interjection_frame},
    approvals, attachments,
    claude_prompts::Owners,
    desktop::DESKTOP_TAPE,
    hub::MOVE_IGNORE_FRAME,
    owner_scope::OWNER_SPACE,
};

pub(crate) const UNKNOWN_CONTROL: &str =
    "未能读取到该目标元素的当前页面信息（页面可能已变化），无法确认具体操作对象";

/// Redact credentials without mistaking a URL path for script source.
pub(crate) fn browser_url_text(text: &str) -> String {
    static SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(密码|动态码|验证码|令牌|密钥|卡号|安全码|otp|cvv|cvc|token|secret|password|api[_ -]?key)(?:\s*[:：=]\s*|\s+|是)([^\s，。；&]+)").unwrap()
    });
    let text = super::secrets::visible(text);
    let text = super::redact_secrets(&text);
    SECRET
        .replace_all(&text, "$1：[已脱敏]")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sanitize untrusted card fields before escaping and clipping them for a surface.
pub(crate) fn browser_text(text: &str) -> String {
    let text = browser_url_text(text);
    if [
        "=>",
        "document.",
        "function(",
        "javascript:",
        "{\"",
        "[ref=",
    ]
    .iter()
    .any(|part| text.contains(part))
    {
        return "已隐藏代码或原始参数".into();
    }
    text
}

const ARG_CHARS: usize = 240;
const GROUP_CHARS: usize = 4_800;
const BROWSER_STRING_CHARS: usize = 12_000;
const BROWSER_ARGUMENT_CHARS: usize = 16_000;

const OWNER_CHARS: usize = 24_000;
const MESSAGE_CHARS: usize = 4_000;
const _: () = assert!(OWNER_CHARS >= 2 * MESSAGE_CHARS);

/// Background work can only inherit requests from its distinct, scheduler-bound thread.
pub(crate) fn task_origin(owners: &Owners, run: &RunContext) -> Option<Tape> {
    if !cortana_subagent::is_subagent(run) {
        cortana_live::task_id(run)?;
    }
    let thread = cortana_live::thread(run);
    if thread == run.tape.name() {
        return None;
    }
    Some(owners.app()?.agent.tape(thread))
}

/// Read trusted memory only for an authorized private owner conversation.
pub(crate) async fn standing_authorizations(owners: &Owners, run: &RunContext) -> Option<String> {
    if !matches!(run_space(run), OWNER_SPACE | DESKTOP_TAPE | CLI_TAPE)
        || !owners.is_run_authorized(run).await
    {
        return None;
    }
    let app = owners.app()?;
    let memory = tokio::time::timeout(
        super::judge::JUDGE_TIMEOUT,
        app.memory.trusted_standing_context(),
    )
    .await
    .ok()?
    .ok()?;
    let memory = clean_text(&memory);
    let memory = memory
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start().to_ascii_lowercase();
            ![
                "### knowledge/",
                "### skills/",
                "### tools/",
                "/memories/knowledge/",
                "/memories/skills/",
                "/memories/tools/",
            ]
            .iter()
            .any(|marker| trimmed.contains(marker))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let memory = visible_excerpt(&memory, 8_192);
    (!memory.is_empty() && owners.is_run_authorized(run).await).then_some(memory)
}

#[derive(PartialEq, Serialize)]
struct DialogueTurn {
    role: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    quoted_cortana: Option<String>,
}

/// Non-authoritative dialogue for interpreting the progression of owner instructions.
#[derive(Default, PartialEq, Serialize)]
pub(super) struct Conversation {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recent_assistant_context: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_reply_quotes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dialogue_turns: Vec<DialogueTurn>,
}

/// Verified owner instructions, isolated conversational references and prior actions.
#[derive(Default, Serialize)]
pub(super) struct OwnerContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    is_background_task: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_goal: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_directives: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_messages: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    later_owner_messages: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    owner_messages_truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recent_actions: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    origin_recent_actions: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standing_authorizations: Option<String>,
    #[serde(flatten)]
    conversation: Conversation,
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    context: OwnerContext,
    cwd: &'a str,
    command: &'a str,
}

#[derive(Serialize)]
struct BrowserPayload<'a> {
    #[serde(flatten)]
    context: OwnerContext,
    server: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<&'a str>,
    tool: &'a str,
    untrusted_page_context: Value,
    arguments: Value,
    arguments_truncated: bool,
}

/// The proposed outbound reply, its destination and the archived message it answers.
pub(crate) struct LarkReplyTarget<'a> {
    /// Display name of the destination conversation.
    pub chat_name: &'a str,
    /// Lark conversation ID.
    pub chat_id: &'a str,
    /// Conversation type, such as a group or direct chat.
    pub chat_mode: &'a str,
    /// Display name of the original sender.
    pub sender_name: &'a str,
    /// Lark ID of the original sender.
    pub sender_id: &'a str,
    /// Archived message ID without a source prefix.
    pub message_id: &'a str,
    /// Full, untrusted archived message for screening and scope verification only.
    pub incoming_message: &'a str,
    /// Whether the configured identity prefix was requested.
    pub prepend_identity: bool,
    /// Final text to send, including any identity prefix.
    pub reply_text: &'a str,
}

/// Verified task receipt and the origin history preceding its creation batch.
pub(super) struct Receipt<'a> {
    /// Entry ID of the scheduler result.
    pub(super) id: u64,
    /// Whether the scheduler call requested repetition.
    pub(super) recurring: bool,
    /// Isolated origin history strictly before the creation call.
    pub(super) before: &'a [TapeEntry],
}

/// Origin messages available to the owner when this task was created.
pub(crate) fn before_task(entries: &[TapeEntry], id: u64) -> Option<&[TapeEntry]> {
    receipt(entries, id).map(|receipt| receipt.before)
}

/// Match a successful scheduler receipt to its creation call in the same run.
pub(super) fn receipt(entries: &[TapeEntry], id: u64) -> Option<Receipt<'_>> {
    let (index, result) = entries.iter().enumerate().rev().find_map(|(i, entry)| {
        let EntryKind::Message(Message::Tool(result)) = &entry.kind else {
            return None;
        };
        (result.name == "task_create"
            && !result.is_error
            && serde_json::from_str::<Value>(&result.content).is_ok_and(|data| data["id"] == id))
        .then_some((i, result))
    })?;
    let receipt_run = entries[index].meta["run_id"]
        .as_str()
        .filter(|run| !run.is_empty())?;
    let (batch, call) = entries[..index]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(batch, entry)| {
            let EntryKind::Message(Message::Assistant(message)) = &entry.kind else {
                return None;
            };
            if entry.meta["run_id"].as_str() != Some(receipt_run) {
                return None;
            }
            message
                .tool_calls
                .iter()
                .find(|call| call.id == result.call_id)
                .map(|call| (batch, call))
        })?;
    (!call.id.is_empty() && call.name == "task_create" && call.arguments.is_object()).then_some(
        Receipt {
            id: entries[index].id,
            recurring: !call.arguments["every_minutes"].is_null(),
            before: &entries[..batch],
        },
    )
}

fn topic_start(entries: &[TapeEntry]) -> usize {
    entries
        .iter()
        .rposition(
            |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name != "compact"),
        )
        .map_or(0, |i| i + 1)
}

fn after_prompt(entries: &[TapeEntry]) -> usize {
    entries
        .iter()
        .rposition(|entry| {
            matches!(&entry.kind, EntryKind::Message(Message::User(text))
                if strip_interjection_frame(text).unwrap_or(text).starts_with("[MCP prompt]"))
        })
        .map_or(0, |i| i + 1)
}

/// Start after the latest topic switch or rendered MCP prompt. Compaction
/// only changes replay and never replaces the original authorization evidence.
pub(crate) fn boundary(entries: &[TapeEntry]) -> usize {
    let start = topic_start(entries);
    start + after_prompt(&entries[start..])
}

/// Whether the current topic contains a rendered MCP prompt, which invalidates
/// inherited compact checkpoints that may carry pre-prompt pinned state.
pub(super) fn has_mcp_prompt(entries: &[TapeEntry]) -> bool {
    let start = topic_start(entries);
    after_prompt(&entries[start..]) > 0
}

/// Latest v2 checkpoint inside an already isolated topic and MCP prompt window.
pub(super) fn pinned(entries: &[TapeEntry]) -> Option<&Value> {
    entries.iter().rev().find_map(|entry| match &entry.kind {
        EntryKind::Anchor { name, state } if name == "compact" && state["v"] == 2 => {
            Some(&state["pinned"])
        }
        _ => None,
    })
}

fn clean_text(text: &str) -> String {
    redact_secrets(visible(text).trim())
}

// Count characters after sanitizing. Preserve the end of a question or restriction.
fn clip(text: String, limit: usize, head: usize) -> (String, bool) {
    if text.chars().nth(limit).is_none() {
        return (text, false);
    }
    let prefix = text.char_indices().nth(head).unwrap().0;
    let tail_chars = limit - head - 3; // Account for the newline-delimited ellipsis.
    let suffix = text.char_indices().rev().nth(tail_chars - 1).unwrap().0;
    (format!("{}\n…\n{}", &text[..prefix], &text[suffix..]), true)
}

// Keep the opening evidence and a contiguous recent suffix. Evaluate only
// the excerpts needed for these two ends, even on a long uncompressed tape.
fn window<T>(
    mut items: impl DoubleEndedIterator<Item = T>,
    opening: usize,
    count: usize,
    mut budget: usize,
    cost: impl Fn(&T) -> usize,
) -> Vec<T> {
    let mut kept = Vec::new();
    for item in items.by_ref().take(opening.min(count)) {
        let chars = cost(&item);
        if chars > budget {
            return kept;
        }
        budget -= chars;
        kept.push(item);
    }
    let start = kept.len();
    for item in items.rev().take(count - start) {
        let chars = cost(&item);
        if chars > budget {
            break;
        }
        budget -= chars;
        kept.push(item);
    }
    kept[start..].reverse();
    kept
}

/// Sanitize before clipping, retaining the initial text and the newest excerpts.
pub(super) fn text_window<'a>(
    texts: impl DoubleEndedIterator<Item = &'a str>,
    limit: usize,
    head: usize,
    count: usize,
    budget: usize,
) -> Vec<String> {
    window(
        texts
            .map(clean_text)
            .filter(|text| !text.is_empty())
            .map(|text| clip(text, limit, head).0),
        1,
        count,
        budget,
        |text| text.chars().count(),
    )
}

/// Restrict assistant references to text already visible before a real owner reply.
pub(super) fn conversation(entries: &[TapeEntry]) -> Conversation {
    let owners: Vec<_> = owner_entries(entries, false)
        .filter(|(entry, text)| {
            entry.meta["source"].is_null()
                && text.chars().any(|c| !c.is_whitespace() && !invisible(c))
        })
        .map(|(entry, text)| {
            let reply = &entry.meta["reply_to"];
            let quote = reply["text"].as_str().filter(|_| reply["from_bot"] == true);
            (entry.id, "owner", text, quote)
        })
        .collect();
    let Some(&(last_owner, ..)) = owners.last() else {
        return Conversation::default();
    };
    let end = entries.partition_point(|entry| entry.id < last_owner);
    let replies = cortana_topic::visible_replies(&entries[..end]);
    let recent_assistant_context = text_window(
        replies.iter().map(|&(_, text)| text),
        2_000,
        600,
        12,
        16_000,
    );
    let owner_reply_quotes = text_window(
        owners.iter().filter_map(|&(_, _, _, quote)| quote),
        1_000,
        300,
        8,
        6_400,
    );
    let mut dialogue_turns = Vec::new();
    if !recent_assistant_context.is_empty() {
        let mut dialogue = owners;
        dialogue.extend(
            replies
                .into_iter()
                .map(|(id, text)| (id, "cortana_context", text, None)),
        );
        dialogue.sort_by_key(|&(id, ..)| id);
        dialogue
            .retain(|(_, _, text, _)| text.chars().any(|c| !c.is_whitespace() && !invisible(c)));
        let opening = if dialogue
            .get(1)
            .is_some_and(|turn| turn.1 == "cortana_context")
        {
            2
        } else {
            1
        };
        dialogue_turns = window(
            dialogue
                .into_iter()
                .map(|(_, role, text, quote)| DialogueTurn {
                    role,
                    text: clip(clean_text(text), 1_600, 480).0,
                    quoted_cortana: quote
                        .map(clean_text)
                        .filter(|text| !text.is_empty())
                        .map(|text| clip(text, 800, 240).0),
                }),
            opening,
            24,
            18_000,
            |turn| {
                turn.text.chars().count()
                    + turn
                        .quoted_cortana
                        .as_deref()
                        .unwrap_or_default()
                        .chars()
                        .count()
            },
        );
    }
    Conversation {
        recent_assistant_context,
        owner_reply_quotes,
        dialogue_turns,
    }
}

/// Bound both groups together, retaining the opening request and newest instructions.
/// The flag on each input selects the later (or current Lark turn) group.
pub(super) fn bounded_messages(
    mut messages: Vec<(u64, bool, &str)>,
) -> (Vec<String>, Vec<String>, bool) {
    messages.sort_by_key(|(at, _, _)| *at);
    let mut kept = VecDeque::new();
    let mut total = 0usize;
    let mut truncated = false;
    for (_, later, text) in messages {
        let text = clean_text(text);
        if text.is_empty() {
            continue;
        }
        let (text, shortened) = clip(text, MESSAGE_CHARS, MESSAGE_CHARS / 2);
        truncated |= shortened;
        let chars = text.chars().count();
        total += chars;
        while total > OWNER_CHARS {
            // Two full messages always fit, so the opener never needs eviction.
            let (_, _, removed) = kept.remove(1).unwrap();
            total -= removed;
            truncated = true;
        }
        kept.push_back((later, text, chars));
    }
    let mut first = Vec::new();
    let mut second = Vec::new();
    for (later, text, _) in kept {
        if later {
            second.push(text);
        } else {
            first.push(text);
        }
    }
    (first, second, truncated)
}

impl OwnerContext {
    fn instructions(
        &mut self,
        source: &[TapeEntry],
        created: Option<u64>,
        task: &[TapeEntry],
        current_run: Option<&str>,
        allow_pinned: bool,
    ) {
        // Task checkpoints summarize model-written instructions, and a compact checkpoint
        // after an MCP prompt can still inherit pinned fields from before the prompt.
        if allow_pinned && let Some(pinned) = pinned(source) {
            self.owner_goal = pinned["goal"]
                .as_str()
                .map(|text| visible_excerpt(&clean_text(text), 600))
                .filter(|s| !s.is_empty());
            self.owner_directives = pinned["directives"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry["text"].as_str())
                .map(|text| visible_excerpt(&clean_text(text), 300))
                .filter(|text| !text.is_empty())
                .take(8)
                .collect();
        }
        self.conversation = conversation(source);
        let messages = owner_entries(source, false)
            .map(|(entry, text)| {
                let later = created.is_some_and(|id| entry.id > id)
                    || current_run.is_some_and(|id| entry.meta["run_id"] == id);
                (entry.at, later, text)
            })
            .chain(owner_entries(task, true).map(|(entry, text)| (entry.at, true, text)));
        (
            self.owner_messages,
            self.later_owner_messages,
            self.owner_messages_truncated,
        ) = bounded_messages(messages.collect());
    }
}

async fn collect(ctx: &ToolContext, task_origin: Option<&Tape>) -> Result<OwnerContext, BoxError> {
    collect_run(&ctx.run, Some(&ctx.call.id), task_origin).await
}

async fn collect_run(
    run: &RunContext,
    call_id: Option<&str>,
    task_origin: Option<&Tape>,
) -> Result<OwnerContext, BoxError> {
    if cortana_subagent::is_subagent(run) {
        let origin = task_origin
            .filter(|t| t.name() == cortana_live::thread(run) && t.name() != run.tape.name())
            .ok_or("Missing parent tape")?;
        let entries = origin.entries().await?;
        let history = &entries[boundary(&entries)..];
        let mut context = OwnerContext::default();
        let created = if let Some(id) = cortana_live::task_id(run) {
            context.is_background_task = Some(true);
            let Some(receipt) = receipt(history, id) else {
                return Ok(context);
            };
            Some(receipt.id)
        } else {
            None
        };
        context.instructions(history, created, &[], None, !has_mcp_prompt(&entries));
        return Ok(context);
    }
    let entries = run.tape.entries().await?;
    let mut context = OwnerContext::default();
    let history = match call_id {
        Some(id) => history_before_call(&mut context, &entries, id),
        None => &entries[boundary(&entries)..],
    };
    if cortana_live::is_task(run) {
        context.is_background_task = Some(true);
        let source;
        let mut request = &[][..];
        let mut created = None;
        let mut allow_pinned = false;
        if let (Some(id), Some(origin)) = (cortana_live::task_id(run), task_origin)
            && origin.name() != run.tape.name()
        {
            source = origin.entries().await?;
            let window = &source[boundary(&source)..];
            if let Some(receipt) = receipt(window, id) {
                request = window;
                created = Some(receipt.id);
                context.origin_recent_actions = origin_actions(receipt.before);
                allow_pinned = !has_mcp_prompt(&source);
            }
        }
        context.instructions(request, created, history, None, allow_pinned);
    } else {
        context.instructions(history, None, &[], None, !has_mcp_prompt(&entries));
    }
    Ok(context)
}

/// A script challenge runs inside a browser call. Only pass verified
/// conversation context and the origins, never the browser's request data.
pub(super) async fn script_payload(
    owners: &Owners,
    run: &RunContext,
    page: &str,
    origins: &[String],
) -> Result<Option<String>, BoxError> {
    let origin = task_origin(owners, run);
    let mut context = collect_run(run, None, origin.as_ref()).await?;
    if context.owner_messages.is_empty() && context.later_owner_messages.is_empty() {
        return Ok(None);
    }
    context.standing_authorizations = standing_authorizations(owners, run).await;
    let mut payload = serde_json::to_value(context)?;
    payload["page"] = json!(page);
    payload["script_origins"] = json!(origins);
    Ok(Some(payload.to_string()))
}

/// Build the Shell decision payload, keeping the changing command last.
pub(super) async fn payload(
    ctx: &ToolContext,
    cwd: &str,
    command: &str,
    task_origin: Option<&Tape>,
    owners: &Owners,
) -> Result<String, BoxError> {
    let mut context = collect(ctx, task_origin).await?;
    context.standing_authorizations = standing_authorizations(owners, &ctx.run).await;
    Ok(serde_json::to_string(&Payload {
        context,
        cwd,
        command,
    })?)
}

/// Describes the pending browser action and its conversation for the risk judge.
pub(super) async fn browser_payload(
    ctx: &ToolContext,
    server: &str,
    target: &Target<'_>,
    task_origin: Option<&Tape>,
    owners: &Owners,
) -> Result<String, BoxError> {
    let mut context = collect(ctx, task_origin).await?;
    context.standing_authorizations = standing_authorizations(owners, &ctx.run).await;
    let mut arguments_truncated = false;
    let mut arguments = clean_browser_arguments(target.arguments, &mut arguments_truncated);
    let serialized = arguments.to_string();
    if serialized.chars().nth(BROWSER_ARGUMENT_CHARS).is_some() {
        // A string preview keeps the outer JSON valid when the arguments exceed the budget.
        arguments = Value::String(visible_excerpt(&serialized, BROWSER_STRING_CHARS));
        arguments_truncated = true;
    }
    Ok(serde_json::to_string(&BrowserPayload {
        context,
        server,
        site: target.site,
        page: target.page,
        tool: target.name,
        untrusted_page_context: page_evidence(target),
        arguments,
        arguments_truncated,
    })?)
}

// Keep page evidence out of OwnerContext, including the shared Shell and Lark payloads.
pub(super) fn page_evidence(target: &Target<'_>) -> Value {
    let unavailable = || json!({"source":"unavailable"});
    let Some(context) = target.page_context else {
        return unavailable();
    };
    let Ok(data) = serde_json::to_value(context) else {
        return unavailable();
    };
    let data = clean_browser_arguments(&data, &mut false);
    if data.to_string().chars().nth(2_000).is_some() {
        return unavailable();
    }
    data
}

/// Build a reply review only when the replay contains real owner instructions.
pub(super) async fn lark_reply_payload(
    ctx: &ToolContext,
    target: &LarkReplyTarget<'_>,
) -> Result<Option<String>, BoxError> {
    let entries = ctx.run.tape.entries().await?;
    let mut context = OwnerContext::default();
    let history = history_before_call(&mut context, &entries, &ctx.call.id);
    context.instructions(
        history,
        None,
        &[],
        Some(&ctx.run.run_id),
        !has_mcp_prompt(&entries),
    );
    let earlier = std::mem::take(&mut context.owner_messages);
    let current_turn = std::mem::take(&mut context.later_owner_messages);
    if earlier.is_empty() && current_turn.is_empty() {
        return Ok(None);
    }

    // Never authorize a preview that could hide part of the recipient or the outbound text.
    let mut destination = Map::new();
    for (key, value) in [
        ("chat_name", target.chat_name),
        ("chat_id", target.chat_id),
        ("chat_mode", target.chat_mode),
        ("sender_name", target.sender_name),
        ("sender_id", target.sender_id),
        ("message_id", target.message_id),
    ] {
        if value.chars().nth(ARG_CHARS).is_some() {
            return Ok(None);
        }
        destination.insert(key.into(), Value::String(visible_excerpt(value, ARG_CHARS)));
    }
    let (reply_text, shortened) = bounded_excerpt(target.reply_text, 12_000);
    if shortened || reply_text.is_empty() {
        return Ok(None);
    }
    let (incoming_message, shortened) = clip(
        clean_text(target.incoming_message),
        MESSAGE_CHARS,
        MESSAGE_CHARS / 2,
    );
    let mut payload = serde_json::to_value(context)?;
    payload["earlier_owner_messages"] = json!(earlier);
    payload["current_turn_owner_messages"] = json!(current_turn);
    payload["target"] = Value::Object(destination);
    payload["untrusted_incoming_message"] = Value::String(incoming_message);
    if shortened {
        payload["untrusted_incoming_message_truncated"] = json!(true);
    }
    payload["prepend_identity"] = json!(target.prepend_identity);
    payload["reply_text"] = Value::String(reply_text);
    Ok(Some(payload.to_string()))
}

fn clean_browser_arguments(value: &Value, truncated: &mut bool) -> Value {
    match value {
        Value::String(text) => Value::String(browser_excerpt(text, truncated)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| clean_browser_arguments(item, truncated))
                .collect(),
        ),
        Value::Object(fields) => {
            let mut cleaned = Map::new();
            for (key, value) in fields {
                let key = browser_excerpt(key, truncated);
                let value = clean_browser_arguments(value, truncated);
                *truncated |= cleaned.insert(key, value).is_some();
            }
            Value::Object(cleaned)
        }
        value => value.clone(),
    }
}

fn browser_excerpt(text: &str, truncated: &mut bool) -> String {
    let (excerpt, shortened) = bounded_excerpt(text, BROWSER_STRING_CHARS);
    *truncated |= shortened;
    excerpt
}

/// Only source-verified owner text, retaining entry IDs for freshness checks.
pub(crate) fn owner_entries(
    entries: &[TapeEntry],
    task: bool,
) -> impl Iterator<Item = (&TapeEntry, &str)> {
    // A rendered server prompt starts a new request and cannot inherit earlier authority.
    let start = entries.iter().rposition(|entry| {
        matches!(&entry.kind, EntryKind::Message(Message::User(text)) if text.starts_with("[MCP prompt]"))
    }).map_or(0, |index| index + 1);
    let entries = &entries[start..];
    // Captions preserve clarifications after an attachment without trusting filenames.
    let captions: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Event { name, data } if name == attachments::EVENT => {
                Some((data["user_entry_id"].as_u64()?, data["caption"].as_str()?))
            }
            _ => None,
        })
        .collect();
    entries.iter().filter_map(move |entry| {
        let EntryKind::Message(Message::User(text)) = &entry.kind else {
            return None;
        };
        match entry.meta["source"].as_str() {
            Some(approvals::SOURCE) => return Some((entry, entry.meta["owner_note"].as_str()?)),
            // Scheduled task inputs and restart frames also use the User role.
            Some(_) => return None,
            None if task => return None,
            None => (),
        }
        let text = strip_interjection_frame(text).unwrap_or(text);
        if text == MOVE_IGNORE_FRAME {
            return None;
        }
        if text.contains("[Attached files]") {
            return Some((entry, *captions.get(&entry.id)?));
        }
        Some((entry, text))
    })
}

/// Isolate the current topic and stop at the latest batch containing this call ID.
/// Preceding calls in the same batch are concurrent, with no guaranteed order.
pub(super) fn before_call<'a>(
    entries: &'a [TapeEntry],
    current_call_id: &str,
) -> (&'a [TapeEntry], &'a [ToolCall]) {
    let entries = &entries[boundary(entries)..];
    for (index, entry) in entries.iter().enumerate().rev() {
        if let EntryKind::Message(Message::Assistant(message)) = &entry.kind
            && let Some(pos) = message
                .tool_calls
                .iter()
                .position(|call| call.id == current_call_id)
        {
            return (&entries[..index], &message.tool_calls[..pos]);
        }
    }
    (entries, &[])
}

fn history_before_call<'a>(
    context: &mut OwnerContext,
    entries: &'a [TapeEntry],
    current_call_id: &str,
) -> &'a [TapeEntry] {
    let (history, concurrent) = before_call(entries, current_call_id);
    context.recent_actions = recent_actions(history, concurrent);
    history
}

/// Summarize task or foreground calls in the already isolated pre-call window.
pub(super) fn recent_actions(history: &[TapeEntry], concurrent: &[ToolCall]) -> Vec<Value> {
    actions(history, concurrent, 20, GROUP_CHARS)
}

/// Summarize the origin's diagnostics before the verified task creation batch.
pub(super) fn origin_actions(history: &[TapeEntry]) -> Vec<Value> {
    actions(history, &[], 12, 2_400)
}

fn actions(history: &[TapeEntry], concurrent: &[ToolCall], max: usize, limit: usize) -> Vec<Value> {
    let calls = history
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(Message::Assistant(message)) => Some(message.tool_calls.iter()),
            _ => None,
        })
        .flatten()
        .map(|call| (call, false))
        .chain(concurrent.iter().map(|call| (call, true)));
    let mut kept = Vec::new();
    let mut remaining = limit - 1; // Opening bracket, then one separator per item.
    for (call, concurrent) in calls
        .rev()
        .filter(|(call, _)| call.name != "reply")
        .take(max)
    {
        let tool = visible_excerpt(&clean_text(&call.name), ARG_CHARS);
        let mut summary = json!({"tool":tool, "arguments":compact_arguments(call)});
        if concurrent {
            summary["concurrent"] = json!(true);
        }
        let mut chars = summary.to_string().chars().count() + 1;
        if chars >= limit {
            let preview = visible_excerpt(&summary["arguments"].to_string(), ARG_CHARS);
            summary["arguments"] = json!({"preview":preview,"truncated":true});
            chars = summary.to_string().chars().count() + 1;
        }
        if chars > remaining {
            break;
        }
        remaining -= chars;
        kept.push(summary);
    }
    kept.reverse();
    kept
}

fn compact_arguments(call: &ToolCall) -> Value {
    let args = &call.arguments;
    match call.name.as_str() {
        // Generated task instructions and other sessions' prompts must not
        // re-enter the judge through general action history.
        "task_create" => action_fields(args, &["at", "delay_minutes", "every_minutes"]),
        "claude_code" | "codex" => action_fields(args, &["cwd", "title"]),
        "file_write" => json!({
            "path": compact_value(&args["path"], &mut 1),
            "content_bytes": args["content"].as_str().map(str::len),
        }),
        "file_edit" => action_fields(args, &["path", "old_text", "new_text", "replace_all"]),
        _ => compact_value(args, &mut 64),
    }
}

fn action_fields(args: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|&key| Some((key.into(), compact_value(args.get(key)?, &mut 1))))
            .collect(),
    )
}

fn compact_value(value: &Value, remaining: &mut usize) -> Value {
    *remaining -= 1;
    match value {
        Value::String(text) => json!(visible_excerpt(&clean_text(text), ARG_CHARS)),
        Value::Array(items) => {
            let mut compact = Vec::new();
            for item in items.iter().take(12) {
                if *remaining == 0 {
                    break;
                }
                compact.push(compact_value(item, remaining));
            }
            Value::Array(compact)
        }
        Value::Object(fields) => {
            let mut compact = Map::new();
            for (key, value) in fields.iter().take(12) {
                if *remaining == 0 {
                    break;
                }
                let key = clean_text(key);
                let value = if super::secrets::sensitive(&key) {
                    json!(super::secrets::MASK)
                } else {
                    compact_value(value, remaining)
                };
                compact.insert(visible_excerpt(&key, ARG_CHARS), value);
            }
            Value::Object(compact)
        }
        value => value.clone(),
    }
}

pub(super) fn visible_excerpt(text: &str, max: usize) -> String {
    bounded_excerpt(text, max).0
}

fn bounded_excerpt(text: &str, max: usize) -> (String, bool) {
    let mut chars = text
        .chars()
        .filter(|&ch| !invisible(ch) || matches!(ch, '\n' | '\t'))
        .skip_while(|ch| ch.is_whitespace());
    let excerpt = chars.by_ref().take(max).collect::<String>();
    (excerpt.trim_end().to_owned(), chars.next().is_some())
}

#[cfg(test)]
#[path = "judge_context_tests.rs"]
mod tests;
