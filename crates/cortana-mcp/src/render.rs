//! Text the model sees: tool results and the L0 catalog of servers.

use rmcp::model::{CallToolResult, ContentBlock, ImageContent, ResourceContents};

/// Most characters of the L0 catalog section before it drops tool names.
const CATALOG_BUDGET: usize = 6_000;
/// Tenths of a truncated text kept from its start; the rest comes from its end.
const HEAD_TENTHS: usize = 7;

/// Shortens `text` to at most `limit` characters around a marker that says how many were cut,
/// keeping 70% of the room from the start and 30% from the end. Text within the limit is
/// returned unchanged. A `limit` shorter than the marker leaves only the marker.
pub(crate) fn truncate(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    // The marker counts toward the limit. Sizing it for `total` cut characters bounds its
    // length, since the real count is smaller and has no more digits.
    let room = limit.saturating_sub(marker(total).chars().count());
    let head = room * HEAD_TENTHS / 10;
    let tail = room - head;
    let byte = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(index, _)| index)
    };
    format!(
        "{}{}{}",
        &text[..byte(head)],
        marker(total - room),
        &text[byte(total - tail)..]
    )
}

/// The first `limit` characters of `text`, ending with `…` when anything was cut.
pub(crate) fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text` on one line: control characters become spaces and whitespace runs collapse.
pub(crate) fn one_line(text: &str) -> String {
    let text = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn marker(cut: usize) -> String {
    format!("\n…[truncated {cut} chars; narrow the query or paginate]\n")
}

/// Renders content blocks as text joined by newlines. Text is kept as is; media and binary
/// resources become placeholders, since the tape holds only text.
pub(crate) fn content_blocks(blocks: &[ContentBlock]) -> String {
    content_blocks_with(blocks, |_, image| unshown_image(image))
}

fn content_blocks_with(
    blocks: &[ContentBlock],
    mut render_image: impl FnMut(usize, &ImageContent) -> String,
) -> String {
    blocks
        .iter()
        .enumerate()
        .map(|(index, content)| block(content, |image| render_image(index, image)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn block(block: &ContentBlock, render_image: impl FnOnce(&ImageContent) -> String) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) => render_image(image),
        ContentBlock::Audio(audio) => media("audio", &audio.mime_type, &audio.data),
        ContentBlock::Resource(embedded) => match &embedded.resource {
            ResourceContents::TextResourceContents { text, .. } => text.clone(),
            ResourceContents::BlobResourceContents {
                uri,
                mime_type,
                blob,
                ..
            } => format!(
                "[resource {uri} {}, {} KB — not shown]",
                mime_type.as_deref().unwrap_or("application/octet-stream"),
                kilobytes(blob)
            ),
            _ => "[resource — not shown]".to_owned(),
        },
        ContentBlock::ResourceLink(link) => format!("[resource {} {}]", link.uri, link.name),
        _ => "[unsupported content — not shown]".to_owned(),
    }
}

fn media(kind: &str, mime_type: &str, data: &str) -> String {
    format!("[{kind} {mime_type}, {} KB — not shown]", kilobytes(data))
}

/// The legacy text placeholder for an image block.
pub(crate) fn unshown_image(image: &ImageContent) -> String {
    media("image", &image.mime_type, &image.data)
}

/// Decoded size of base64 `data` in kilobytes, rounded up.
fn kilobytes(data: &str) -> usize {
    (data.trim_end_matches('=').len() * 3 / 4).div_ceil(1024)
}

/// Renders a `tools/call` result: `Err` when the server flagged it as an error.
///
/// Structured content is shown, as compact JSON, only when no block is text; the spec asks
/// servers to repeat it as text, which then reads better.
pub(crate) fn render_call_result(result: &CallToolResult) -> Result<String, String> {
    render_call_result_with(result, |_, image| unshown_image(image))
}

/// Renders a tool result with a custom placeholder for each image, keyed by block index.
pub(crate) fn render_call_result_with(
    result: &CallToolResult,
    render_image: impl FnMut(usize, &ImageContent) -> String,
) -> Result<String, String> {
    let mut text = content_blocks_with(&result.content, render_image);
    let has_text = result
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(_)));
    if let Some(structured) = result.structured_content.as_ref().filter(|_| !has_text) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&structured.to_string());
    }
    if result.is_error == Some(true) {
        Err(text)
    } else {
        Ok(text)
    }
}

/// One server in the L0 catalog, built only from config and the catalog cache so the section
/// stays stable between runs.
pub(crate) struct CatalogLine<'a> {
    /// Server name.
    pub name: &'a str,
    /// Owner-written purpose. Never server-supplied text, which would otherwise reach the
    /// system prompt with system authority; without one the line has no description.
    pub description: Option<&'a str>,
    /// Visible tools.
    pub tool_count: usize,
    /// Cleaned names of the tools to list. Fewer than `tool_count` ends the list with `…`.
    pub tool_names: &'a [String],
    /// The latest successful listing returned at least one resource or resource template.
    pub has_resources: bool,
    /// The catalog cache has an entry for this server.
    pub discovered: bool,
}

/// The `## MCP servers` section, or `None` without servers.
///
/// A section over 6,000 characters drops every tool name list and keeps the counts; that is
/// the only degradation.
pub(crate) fn catalog_section(lines: &[CatalogLine<'_>]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let full = catalog(lines, true);
    if full.chars().count() <= CATALOG_BUDGET {
        return Some(full);
    }
    Some(catalog(lines, false))
}

fn catalog(lines: &[CatalogLine<'_>], names: bool) -> String {
    let mut out = String::from(
        "## MCP servers\nTools on these servers are not loaded. Find them with mcp_search, then \
         call them with mcp_call as server__tool.",
    );
    if lines.iter().any(|line| line.has_resources) {
        out.push_str(" Read resources with mcp_read.");
    }
    for line in lines {
        out.push('\n');
        out.push_str(&catalog_line(line, names));
    }
    out
}

fn catalog_line(line: &CatalogLine<'_>, names: bool) -> String {
    let mut text = format!("- {}: ", line.name);
    let description = line
        .description
        .map(|description| description.split_whitespace().collect::<Vec<_>>().join(" "));
    if let Some(description) = description.filter(|description| !description.is_empty()) {
        text.push_str(description.trim_end_matches(['.', '。']));
        text.push_str(". ");
    }
    if line.discovered {
        let noun = if line.tool_count == 1 {
            "tool"
        } else {
            "tools"
        };
        text.push_str(&format!("{} {noun}", line.tool_count));
        if names && !line.tool_names.is_empty() {
            text.push_str(": ");
            text.push_str(&line.tool_names.join(", "));
            if line.tool_names.len() < line.tool_count {
                text.push_str(", …");
            }
        }
    } else {
        text.push_str("Tools not discovered yet");
    }
    if line.has_resources {
        text.push_str("; resources");
    }
    if !text.ends_with('…') {
        text.push('.');
    }
    text
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
