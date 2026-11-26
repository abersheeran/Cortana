use std::{collections::BTreeSet, fmt::Write as _, sync::Arc};

use cortana_core::{BoxError, EntryKind, Message, TapeEntry, TapeStore, Tool, tool};
use serde::Deserialize;
use serde_json::json;

use crate::{Memory, State, format_utc};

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
}

impl Memory {
    /// Expose `transcript_search` and `transcript_read` for registered tapes.
    pub fn transcript_tools(&self, store: Arc<dyn TapeStore>) -> Vec<Arc<dyn Tool>> {
        let search_memory = self.clone();
        let search_store = store.clone();
        let search = tool(
            "transcript_search",
            "Search the original transcripts for all words in a query. Transcripts cover conversations and task runs. Filter by conversation to search its topic tapes together. Results are newest first. Omit the query to see the latest activity.",
            json!({
                "type": "object", "properties": {
                    "query": {"type": "string"}, "tape": {"type": "string"},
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
            "Read original transcript entries around a search hit. Choose the starting entry ID with `from`.",
            json!({
                "type": "object", "required": ["tape"], "properties": {
                    "tape": {"type": "string"}, "from": {"type": "integer", "minimum": 1, "default": 1},
                    "limit": {"type": "integer", "minimum": 0, "default": 40}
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
        let tapes = self.access(|dir| Ok(State::load(dir)?.tapes)).await?;
        match name {
            Some(tape) if tapes.contains(&tape) => Ok(BTreeSet::from([tape])),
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
            tapes.retain(|tape| {
                (tape == conversation || tape.starts_with(&prefix)) && !tape.ends_with("~topics")
            });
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
        self.tapes(Some(read.tape.clone())).await?;
        let mut output = String::new();
        for entry in store
            .read(&read.tape)
            .await?
            .into_iter()
            .filter(|entry| entry.id >= read.from.unwrap_or(1))
            .take(read.limit.unwrap_or(40))
        {
            let (role, text) = describe(&entry);
            let _ = writeln!(
                output,
                "{}",
                render(&read.tape, &entry, role, &preview(&text, 2000))
            );
        }
        Ok(if output.is_empty() {
            "No transcript entries in range.".into()
        } else {
            output
        })
    }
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
