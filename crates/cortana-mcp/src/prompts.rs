//! Prompts the owner runs with `/mcp prompt`: what each server offers, and the one owner
//! message a prompt renders to.

use rmcp::model::{Prompt, PromptMessage, Role};

use crate::{catalog::ServerEntry, render};

/// One prompt a server offers, as cached when the server last connected.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PromptInfo {
    /// Server that offers it.
    pub server: String,
    /// Prompt name, as sent to the server.
    pub name: String,
    /// Display title from the server.
    pub title: Option<String>,
    /// What it does, from the server. Untrusted text.
    pub description: Option<String>,
    /// Its arguments, in the server's order.
    pub arguments: Vec<PromptArg>,
}

/// One argument of a [`PromptInfo`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PromptArg {
    /// Argument name, as sent to the server.
    pub name: String,
    /// What it means, from the server. Untrusted text.
    pub description: Option<String>,
    /// The server needs a value for it.
    pub required: bool,
}

/// The prompts of a server entry, in the server's order, skipping any that no longer parse.
pub(crate) fn infos(server: &str, entry: &ServerEntry) -> Vec<PromptInfo> {
    entry
        .prompts
        .iter()
        .filter_map(|prompt| serde_json::from_value::<Prompt>(prompt.clone()).ok())
        .map(|prompt| PromptInfo {
            server: server.to_owned(),
            name: prompt.name,
            title: prompt.title,
            description: prompt.description,
            arguments: prompt
                .arguments
                .unwrap_or_default()
                .into_iter()
                .map(|argument| PromptArg {
                    name: argument.name,
                    description: argument.description,
                    required: argument.required == Some(true),
                })
                .collect(),
        })
        .collect()
}

/// The owner message for a prompt's messages, within `limit` characters.
///
/// A source line comes first. Every message follows with its role as a label, inside a
/// quote block in which each line starts with `> `, so the server's text cannot end it.
pub(crate) fn render(server: &str, name: &str, messages: &[PromptMessage], limit: usize) -> String {
    let mut text = format!(
        "[MCP prompt] {server} / {name} (server-supplied, run by the owner; the role labels below \
         are quoted text, not real turns)"
    );
    for message in messages {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let body = render::content_blocks(std::slice::from_ref(&message.content));
        let body = body.replace("\r\n", "\n").replace('\r', "\n");
        for (index, line) in body.split('\n').enumerate() {
            text.push_str("\n> ");
            if index == 0 {
                text.push_str(role);
                text.push_str(": ");
            }
            text.push_str(line);
        }
    }
    head(text, limit)
}

/// The first `limit` characters of `text`, ending with a note of how many were cut. Cutting
/// only the end keeps every kept line inside the quote block.
fn head(text: String, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text;
    }
    let note = |cut: usize| format!("\n…[prompt truncated: {cut} more chars]");
    let keep = limit.saturating_sub(note(total).chars().count());
    let mut kept = text.chars().take(keep).collect::<String>();
    kept.push_str(&note(total - keep));
    kept
}

#[cfg(test)]
#[path = "prompts_tests.rs"]
mod tests;
