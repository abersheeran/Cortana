use cortana_core::{EntryKind, Message, TapeEntry};
use serde_json::Value;

const IMAGE_TOKENS: usize = 1_000;

pub(super) fn estimate_text_tokens(text: &str) -> usize {
    text.chars().map(char_weight).sum::<usize>().div_ceil(100)
}

fn char_weight(ch: char) -> usize {
    if ch.is_ascii_alphabetic() || ch.is_ascii_whitespace() {
        25
    } else if ch.is_ascii() {
        67
    } else {
        110
    }
}

pub(super) fn prefix_tokens(text: &str, budget: usize) -> &str {
    let end = first_beyond(text.char_indices(), budget).map_or(text.len(), |(index, _)| index);
    &text[..end]
}

pub(super) fn suffix_tokens(text: &str, budget: usize) -> &str {
    let start = first_beyond(text.char_indices().rev(), budget)
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    &text[start..]
}

fn first_beyond(
    mut chars: impl Iterator<Item = (usize, char)>,
    budget: usize,
) -> Option<(usize, char)> {
    let mut weight = budget.saturating_mul(100);
    chars.find(|&(_, ch)| {
        let Some(remaining) = weight.checked_sub(char_weight(ch)) else {
            return true;
        };
        weight = remaining;
        false
    })
}

pub(super) fn percent(tokens: usize, percent: u128) -> usize {
    (tokens as u128 * percent / 100) as usize
}

pub(super) fn estimate_message_tokens(message: &Message) -> usize {
    4 + match message {
        Message::User(text) | Message::System(text) => estimate_text_tokens(text),
        Message::Assistant(assistant) => {
            estimate_text_tokens(&assistant.content)
                + assistant
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let args_tokens = match &call.arguments {
                            Value::String(raw) => estimate_text_tokens(raw),
                            parsed => estimate_text_tokens(&parsed.to_string()),
                        };
                        12 + estimate_text_tokens(&call.name) + args_tokens
                    })
                    .sum::<usize>()
        }
        Message::Tool(result) => {
            estimate_text_tokens(&result.name)
                + estimate_text_tokens(&result.content)
                + IMAGE_TOKENS * result.images.len()
        }
    }
}

pub(super) fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

pub(super) fn estimate_entry_tokens(entry: &TapeEntry) -> usize {
    match &entry.kind {
        EntryKind::Message(message) => estimate_message_tokens(message),
        EntryKind::Event { name, data } => {
            IMAGE_TOKENS * (owner_image_count(name, data) + tool_image_count(name, data))
        }
        EntryKind::Anchor { .. } => 0,
    }
}

pub(super) fn owner_image_count(name: &str, data: &Value) -> usize {
    if name != "message_attachments" {
        return 0;
    }
    data["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["image_file"].is_string())
        .count()
}

pub(super) fn tool_image_count(name: &str, data: &Value) -> usize {
    match name {
        "file_image" => 1,
        "mcp_image" => data["images"].as_array().map_or(0, Vec::len),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use cortana_core::{AssistantMessage, Image, ToolCall, ToolResult};
    use serde_json::json;

    use super::*;

    #[test]
    fn weights_cjk_text_and_code_punctuation() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("你好，世界"), 6);
        assert_eq!(estimate_text_tokens("状态 OK，run 42"), 7);
        for text in [
            r#"fn read(id: u64) -> Option<String> { data.get(&id).cloned() }"#,
            r#"const row: Row = {id: 123, tag: 'a'}; rows?.map(({tag}) => tag);"#,
            r#"{"steps":[{"id":1345,"ok":true},{"id":2499,"ok":false}],"v":2}"#,
        ] {
            assert!(
                estimate_text_tokens(text) >= text.len().div_ceil(3),
                "{text}"
            );
        }
    }

    #[test]
    fn message_estimates_include_framing_raw_arguments_and_tool_images() {
        let call = |arguments| {
            Message::Assistant(AssistantMessage {
                content: "Okay".into(),
                tool_calls: vec![ToolCall {
                    id: "ignored".into(),
                    name: "read".into(),
                    arguments,
                }],
                provider_data: Some(json!({"ignored": "opaque provider data"})),
            })
        };
        let result = Message::Tool(ToolResult {
            call_id: "ignored".into(),
            name: "read".into(),
            content: "Done".into(),
            is_error: false,
            images: vec![Image {
                mime_type: "image/png".into(),
                data: "ignored".into(),
            }],
        });
        let assistant_tokens = 4 + 1 + 12 + 1 + estimate_text_tokens(r#"{"id":7}"#);
        assert_eq!(
            estimate_message_tokens(&call(json!(r#"{"id":7}"#))),
            assistant_tokens
        );
        assert_eq!(
            estimate_messages_tokens(&[call(json!({"id": 7})), result]),
            assistant_tokens + 1_006
        );
    }

    #[test]
    fn delta_estimates_include_attachment_events() {
        for (name, data, expected) in [
            (
                "message_attachments",
                json!({"attachments": [{"image_file": "a.png"}, {}, {"image_file": "b.png"}]}),
                2_000,
            ),
            ("file_image", Value::Null, 1_000),
            ("mcp_image", json!({"images": [{}, {}, {}]}), 3_000),
            ("run", Value::Null, 0),
        ] {
            let entry = TapeEntry {
                id: 1,
                at: 0,
                kind: EntryKind::Event {
                    name: name.into(),
                    data,
                },
                meta: Value::Null,
            };
            assert_eq!(estimate_entry_tokens(&entry), expected, "{name}");
        }
    }
}
