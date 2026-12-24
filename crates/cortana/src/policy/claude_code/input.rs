//! Prepare model input without changing the arguments sent back to Claude Code.
use cortana_claude_code::Permission;
use serde_json::{Value, json};

use super::Category;
use crate::policy::{
    judge::sanitize_review_reason,
    secrets::{MASK, sensitive},
};

const PREVIEW: usize = 12 * 1024;

/// Redact before excerpting so a cut cannot expose the tail of a secret.
pub(super) fn redact(text: &str) -> String {
    crate::policy::redact_secrets(text)
}

/// Join invisible splits in owner evidence before masking credentials.
pub(super) fn owner_text(text: &str) -> String {
    redact(&crate::policy::secrets::visible(text))
}

/// Sanitize a single line before persisting it or returning it to the child.
pub(super) fn reason(text: &str) -> Option<String> {
    sanitize_review_reason(&owner_text(text))
}

/// Bound a UTF-8 string by bytes, preserving both ends.
pub(super) fn excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    const GAP: &str = "\n…\n";
    let half = limit.saturating_sub(GAP.len()) / 2;
    let head = &text[..text.floor_char_boundary(half)];
    let tail = &text[text.ceil_char_boundary(text.len() - half)..];
    format!("{head}{GAP}{tail}")
}

/// Mask structured fields before serializing nested inputs and path summaries.
pub(super) fn redacted(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact(s)),
        Value::Array(items) => Value::Array(items.iter().map(redacted).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| {
                    let value = if sensitive(key) {
                        json!(MASK)
                    } else {
                        redacted(value)
                    };
                    (redact(key), value)
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn bounded(value: Value, limit: usize) -> (Value, bool) {
    let text = value.to_string();
    if text.len() <= limit {
        (value, false)
    } else {
        (
            json!({"preview":excerpt(&text, limit),"bytes":text.len()}),
            true,
        )
    }
}

/// Keep file names and change sizes visible even for very large source edits.
fn write(raw: &Value) -> (Value, bool) {
    let mut bytes = 0;
    let mut lines = 0;
    let edits = raw["edits"]
        .as_array()
        .map_or(std::slice::from_ref(raw), Vec::as_slice);
    if let Some(changes) = raw["changes"].as_array() {
        for diff in changes.iter().filter_map(|change| change["diff"].as_str()) {
            bytes += diff.len();
            lines += diff.lines().count();
        }
    }
    for edit in edits {
        for key in ["content", "old_string", "new_string", "new_source"] {
            if let Some(text) = edit[key].as_str() {
                bytes += text.len();
                lines += text.lines().count();
            }
        }
    }
    let (mut value, truncated) = bounded(redacted(raw), PREVIEW);
    if truncated {
        for key in ["file_path", "notebook_path", "path", "paths"] {
            if let Some(path) = raw.get(key) {
                value[key] = redacted(path);
            }
        }
    }
    value["bytes"] = json!(bytes);
    value["lines"] = json!(lines);
    (value, truncated)
}

/// Return a redacted preview and whether any of the operation was omitted.
pub(super) fn preview(request: &Permission) -> (Value, bool) {
    let args = &request.input;
    match request.tool.as_str() {
        "Bash" => {
            let command = redact(args["command"].as_str().unwrap_or_default());
            let limit = 16 * 1024;
            let mut input = json!({"command":excerpt(&command, limit)});
            let mut truncated = command.len() > limit;
            if !args["network"].is_null() {
                let (network, shortened) = bounded(redacted(&args["network"]), 4096);
                input["network"] = network;
                truncated |= shortened;
            }
            (input, truncated)
        }
        "ExitPlanMode" => {
            let plan = redact(args["plan"].as_str().unwrap_or_default());
            let limit = 24 * 1024;
            let mut input = json!({"plan":excerpt(&plan, limit)});
            let mut truncated = plan.len() > limit;
            if let Some(prompts) = args.get("allowedPrompts") {
                let (summary, shortened) = bounded(redacted(prompts), 4096);
                input["allowedPrompts"] = summary;
                truncated |= shortened;
            }
            (input, truncated)
        }
        _ if Category::of(&request.tool) == Category::WriteLocal => write(args),
        _ => bounded(redacted(args), PREVIEW),
    }
}
