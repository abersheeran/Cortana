use std::{collections::BTreeSet, fmt::Write as _, sync::Arc};

use cortana_core::{BoxError, EntryKind, Message, TapeEntry, TapeStore, Tool, tool};
use serde::Deserialize;
use serde_json::json;

use crate::{DREAM_TAPE, Memory, State, format_utc};

const MAX_CHAR_LIMIT: usize = 50_000;
const MAX_TOTAL_READ_CHARS: usize = 50_000;

#[derive(Deserialize)]
struct Search {
    query: Option<String>,
    tape: Option<String>,
    conversation: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct Read {
    tape: String,
    from: Option<u64>,
    limit: Option<usize>,
    char_offset: Option<usize>,
    char_limit: Option<usize>,
}

impl Memory {
    /// Expose `transcript_search` and `transcript_read` for registered tapes and dreaming.
    pub fn transcript_tools(&self, store: Arc<dyn TapeStore>) -> Vec<Arc<dyn Tool>> {
        let search_memory = self.clone();
        let search_store = store.clone();
        let search = tool(
            "transcript_search",
            "Search original transcripts for entries containing all words in a query (prefer short, distinctive keywords over full sentences). By default this searches registered conversations and task runs; pass tape=\"cortana:dream\" to search dreaming records. Filter by conversation to search its topic tapes together. Results are newest first. Omit the query to see the latest activity.",
            json!({
                "type": "object", "properties": {
                    "query": {"type": "string"},
                    "tape": {"type": "string", "description": "Specific tape to search (pass \"cortana:dream\" for dreaming records)."},
                    "conversation": {"type": "string", "description": "Conversation whose topic tapes to search."},
                    "limit": {"type": "integer", "minimum": 0, "default": 20}
                }
            }),
            move |_, args| {
                let memory = search_memory.clone();
                let store = search_store.clone();
                async move { memory.search(&*store, serde_json::from_value(args)?).await }
            },
        );
        let read_memory = self.clone();
        let read = tool(
            "transcript_read",
            "Read original transcript entries starting at entry ID `from`. Use `limit=1` for longer reads and `char_offset` to continue within an entry. A single call returns up to 50,000 characters of entry text.",
            json!({
                "type": "object", "required": ["tape"], "properties": {
                    "tape": {"type": "string"}, "from": {"type": "integer", "minimum": 1, "default": 1},
                    "limit": {"type": "integer", "minimum": 0, "description": "Entry count. Defaults to 40, or 1 with a positive char_offset."},
                    "char_offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Zero-based Unicode scalar offset within the entry text. A positive offset requires single-entry mode."},
                    "char_limit": {"type": "integer", "minimum": 1, "maximum": MAX_CHAR_LIMIT, "description": "Unicode scalar characters per entry. Defaults to 20000 with limit=1, otherwise 2000."}
                }
            }),
            move |_, args| {
                let memory = read_memory.clone();
                let store = store.clone();
                async move { memory.read(&*store, serde_json::from_value(args)?).await }
            },
        );
        vec![search, read]
    }

    async fn tapes(&self, name: Option<String>) -> Result<BTreeSet<String>, BoxError> {
        let mut tapes = self.access(|dir| Ok(State::load(dir)?.tapes)).await?;
        tapes.retain(|tape| !tape.ends_with("~topics"));
        match name {
            Some(tape) if tape == DREAM_TAPE || tapes.contains(&tape) => Ok(BTreeSet::from([tape])),
            Some(tape) => Err(format!("tape {tape:?} is not registered").into()),
            None => Ok(tapes),
        }
    }

    async fn search(&self, store: &dyn TapeStore, search: Search) -> Result<String, BoxError> {
        let query = search.query.unwrap_or_default().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let mut hits = Vec::new();
        let mut tapes = self.tapes(search.tape).await?;
        if let Some(conversation) = search
            .conversation
            .as_deref()
            .map(str::trim)
            .filter(|conversation| !conversation.is_empty())
        {
            let prefix = format!("{conversation}~");
            tapes.retain(|tape| tape == conversation || tape.starts_with(&prefix));
        }
        for tape in tapes {
            for entry in store.read(&tape).await? {
                if matches!(
                    entry.kind,
                    EntryKind::Event { .. } | EntryKind::Message(Message::System(_))
                ) {
                    continue;
                }
                let (role, text) = describe(&entry);
                if let Some(snippet) = matching_snippet(&text, &terms) {
                    hits.push((
                        (entry.at, entry.id, tape.clone()),
                        render(&tape, &entry, role, &snippet),
                    ));
                }
            }
        }
        hits.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
        let results: Vec<_> = hits
            .into_iter()
            .take(search.limit.unwrap_or(20))
            .map(|(_, line)| line)
            .collect();
        Ok(if results.is_empty() {
            "No matching transcript entries.".into()
        } else {
            results.join("\n")
        })
    }

    async fn read(&self, store: &dyn TapeStore, read: Read) -> Result<String, BoxError> {
        if read.char_limit == Some(0) {
            return Err("char_limit must be at least 1".into());
        }
        let char_offset = read.char_offset.unwrap_or(0);
        if char_offset > 0 && read.limit.is_some_and(|limit| limit != 1) {
            return Err("char_offset requires limit=1".into());
        }
        let limit = read.limit.unwrap_or(if char_offset > 0 { 1 } else { 40 });
        let per_entry_limit = read
            .char_limit
            .unwrap_or(if limit == 1 { 20_000 } else { 2_000 })
            .min(MAX_CHAR_LIMIT);
        let show_continuation = limit == 1 || read.char_limit.is_some();
        self.tapes(Some(read.tape.clone())).await?;

        let mut output = String::new();
        let mut remaining = MAX_TOTAL_READ_CHARS;
        for entry in store
            .read(&read.tape)
            .await?
            .into_iter()
            .filter(|entry| entry.id >= read.from.unwrap_or(1))
            .take(limit)
        {
            if remaining == 0 {
                let _ = writeln!(
                    output,
                    "[truncated at {MAX_TOTAL_READ_CHARS} chars; continue with from={}]",
                    entry.id
                );
                break;
            }
            let (role, text) = describe(&entry);
            let end = char_offset.saturating_add(per_entry_limit.min(remaining));
            let (body, total_chars) = char_slice(&text, char_offset, end);
            if char_offset > 0 && char_offset >= total_chars {
                let _ = writeln!(
                    output,
                    "{}#{} has {total_chars} characters; char_offset={char_offset} is past the end.",
                    read.tape, entry.id
                );
                continue;
            }
            let shown_end = end.min(total_chars);
            remaining -= shown_end - char_offset;
            let truncated = shown_end < total_chars;
            let suffix = if truncated && !show_continuation {
                "…"
            } else {
                ""
            };
            let line = render(&read.tape, &entry, role, body);
            let _ = writeln!(output, "{line}{suffix}");
            if truncated && show_continuation {
                let _ = writeln!(
                    output,
                    "[truncated: showing chars {char_offset}..{shown_end} of {total_chars}; call transcript_read(tape={:?}, from={}, limit=1, char_offset={shown_end}) to continue]",
                    read.tape, entry.id
                );
            }
        }
        Ok(if output.is_empty() {
            "No transcript entries in range.".into()
        } else {
            output
        })
    }
}

fn char_slice(text: &str, start: usize, end: usize) -> (&str, usize) {
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    let mut total = 0;
    for (byte, _) in text.char_indices() {
        if total == start {
            start_byte = byte;
        }
        if total == end {
            end_byte = byte;
        }
        total += 1;
    }
    (&text[start_byte..end_byte], total)
}

fn describe(entry: &TapeEntry) -> (&'static str, String) {
    match &entry.kind {
        EntryKind::Message(Message::User(text)) => ("user", text.clone()),
        EntryKind::Message(Message::Assistant(message)) => {
            let mut text = message.content.clone();
            for call in &message.tool_calls {
                if !text.is_empty() {
                    text.push('\n');
                }
                let _ = write!(text, "{} {}", call.name, call.arguments);
            }
            ("assistant", text)
        }
        EntryKind::Message(Message::Tool(result)) => {
            ("tool", format!("{} {}", result.name, result.content))
        }
        EntryKind::Message(Message::System(text)) => ("system", text.clone()),
        EntryKind::Anchor { name, state } => ("anchor", format!("{name} {state}")),
        EntryKind::Event { name, data } => ("event", format!("{name} {data}")),
    }
}

fn matching_snippet(text: &str, terms: &[&str]) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lowercase = text.to_lowercase();
    let mut first = lowercase.len();
    for term in terms {
        first = first.min(lowercase.find(term)?);
    }
    if first > 180 && !terms.is_empty() {
        // Case folding can change byte lengths, so take the offset in characters.
        let skip = lowercase[..first].chars().count().saturating_sub(80);
        if let Some((byte, _)) = text.char_indices().nth(skip) {
            return Some(format!("…{}", preview(&text[byte..], 240)));
        }
    }
    Some(preview(&text, 240))
}

fn preview(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn render(tape: &str, entry: &TapeEntry, role: &str, text: &str) -> String {
    format!(
        "{tape}#{} {} {role}: {text}",
        entry.id,
        format_utc(entry.at)
    )
}
