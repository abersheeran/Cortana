//! Shared Markdown memory, searchable tape history, and between-run consolidation.
#![warn(missing_docs)]

mod dream;
mod notes;
mod transcript;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{File, TryLockError},
    io::{self, Read},
    path::Path,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use cortana_core::{BoxError, Hook, LlmRequest, RunContext};
use serde::{Deserialize, Serialize};

pub use dream::{DreamBatch, DreamReport, DreamSource};

const ROOT: &str = "/memories";
const INDEX: &str = "MEMORY.md";
const INDEX_LINES: usize = 200;
const INDEX_BYTES: usize = 25_000;
const SHORT_TERM: &str = "SHORT-TERM.md";
const SHORT_TERM_LINES: usize = 100;
const SHORT_TERM_BYTES: usize = 10_000;
const DREAM_TAPE: &str = "cortana:dream";
const STATE_FILE: &str = ".state.json";
const ACCESS_LOCK: &str = ".access.lock";
const DREAM_LOCK: &str = ".dream.lock";
const GUIDANCE: &str = "Memory carries durable knowledge across conversations. A memory is a prediction that something will matter later. You decide what to save and when to read or update it. Quote critical terms verbatim.

Memory layers:
- Transcripts are the raw record of conversations and work in every chat, including earlier topics that left your context and task runs. They are the ground truth for memory. Use `transcript_search` (omit the query for the latest activity) and `transcript_read`.
- Short-term memory is what you write down during conversations and tasks, in /memories/SHORT-TERM.md. It stays unverified until you sleep, and outside sleep it is the only note you can edit. Use `insert` or `str_replace` to update an existing SHORT-TERM.md, and reserve `create` for when it does not exist so concurrent topics keep their additions. When it has content, its beginning appears after MEMORY.md below.
- Long-term memory is the structured notes and wiki you consolidate while you sleep (typically organized by domain such as owner preferences, people, projects, and tools/workflows). MEMORY.md below is its index.

What to save in SHORT-TERM.md:
- Keep entries brief, selective, and easy to classify later: name the person, project, or tool involved and include aliases or exact terms.
- Save durable knowledge: owner preferences, corrections, and boundaries; people and relationship context; project decisions, direction changes, and why alternatives were chosen or rejected; reusable tool/workflow skills, environment constraints, and non-obvious gotchas; and open items.
- Do not save transient runtime details (PIDs, hashes, sizes, log offsets, test counts) or step-by-step work logs that already live in transcripts, code, or git history.

How to retrieve:
- Your context holds only the current topic. When the owner refers to something outside it, asks why something was decided, or recent work matters, check memory and transcripts before drawing conclusions or asking the owner.
- For known people, projects (including decision history), preferences, or tool tips: scan MEMORY.md and SHORT-TERM.md first, then open linked pages with `memory` (`view`) and follow relative links rather than guessing from an index summary.
- When the index does not point directly to a page, call `memory_search` with 1–3 distinct keywords (names, aliases, project slugs, tool names, or error terms—not full sentences, because every term must match).
- For recent activity, verbatim wording, other topics/tasks, or `tape#id` provenance cited in notes, use `transcript_search` (short keywords, or omit the query for latest activity) and `transcript_read`.
- Keep conversation mechanics and internal record references out of replies to the owner.";

/// A cheap-to-clone handle to one memory directory and its transcript registry.
#[derive(Clone)]
pub struct Memory {
    dir: Arc<Dir>,
}

impl Memory {
    /// Create or open a directory for notes and memory state.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        std::fs::create_dir_all(dir.as_ref())?;
        let dir = Dir::open_ambient_dir(dir, ambient_authority())?;
        Ok(Self { dir: Arc::new(dir) })
    }

    /// Register conversation tapes and inject the memory index and short-term preview each step.
    pub fn hook(&self) -> Arc<dyn Hook> {
        Arc::new(MemoryHook(self.clone()))
    }

    /// Read the formatted memory index and short-term preview without registering a tape.
    pub async fn index_preview(&self) -> io::Result<String> {
        self.access(memory_preview).await
    }

    /// Read entry-granular previews of `MEMORY.md` and `SHORT-TERM.md` for routing evidence.
    pub async fn routing_excerpts(&self) -> io::Result<Vec<String>> {
        self.access(|dir| {
            let mut excerpts = Vec::new();
            for (name, lines, bytes) in [
                (INDEX, INDEX_LINES, INDEX_BYTES),
                (SHORT_TERM, SHORT_TERM_LINES, SHORT_TERM_BYTES),
            ] {
                if let Some(text) = note_preview(dir, name, lines, bytes)?
                    && !text.trim().is_empty()
                {
                    split_note_entries(name, &text, &mut excerpts);
                }
            }
            Ok(excerpts)
        })
        .await
    }

    async fn access<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Dir) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let lock = self.lock(ACCESS_LOCK).await?;
        let dir = self.dir.clone();
        // Keep the lock through completion even if the caller cancels the future.
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            operation(&dir)
        })
        .await?
    }

    async fn lock(&self, name: &str) -> io::Result<File> {
        let file = self.dir.open_with(
            name,
            OpenOptions::new()
                .write(true)
                .create(true)
                .follow(FollowSymlinks::No)
                .nonblock(true),
        )?;
        let info = file.metadata()?;
        if !info.is_file() || info.nlink() != 1 {
            return Err(io::Error::other(
                "memory lock must be a regular file without hard links",
            ));
        }
        let file = file.into_std();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }
}

struct MemoryHook(Memory);

#[async_trait]
impl Hook for MemoryHook {
    async fn on_run_start(&self, run: &RunContext, _: &str) -> Result<(), BoxError> {
        if run.tape.name() != DREAM_TAPE && !run.tape.name().ends_with("~topics") {
            let tape = run.tape.name().to_owned();
            self.0
                .access(move |dir| {
                    let mut state = State::load(dir)?;
                    if state.tapes.insert(tape) {
                        state.save(dir)?;
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    async fn before_llm_call(
        &self,
        _: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        request.system.push_str("\n\n## Memory\n");
        request.system.push_str(GUIDANCE);
        request.system.push_str(&self.0.index_preview().await?);
        Ok(None)
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct State {
    tapes: BTreeSet<String>,
    dreamed_through: BTreeMap<String, u64>,
}

impl State {
    fn load(dir: &Dir) -> io::Result<Self> {
        let Some(file) = notes::optional_file(dir, STATE_FILE)? else {
            return Ok(Self::default());
        };
        let mut state: Self = serde_json::from_reader(io::BufReader::new(file))?;
        state.tapes.remove(DREAM_TAPE);
        Ok(state)
    }

    fn save(&self, dir: &Dir) -> io::Result<()> {
        notes::write_file(dir, Path::new(STATE_FILE), &serde_json::to_vec(self)?)
    }
}

fn memory_preview(dir: &Dir) -> io::Result<String> {
    let index = note_preview(dir, INDEX, INDEX_LINES, INDEX_BYTES)?
        .unwrap_or_else(|| "MEMORY.md does not exist yet.".into());
    let mut context = format!("\n\n### {INDEX}\n{index}");
    if let Some(short_term) = note_preview(dir, SHORT_TERM, SHORT_TERM_LINES, SHORT_TERM_BYTES)?
        && !short_term.trim().is_empty()
    {
        let _ = write!(
            context,
            "\n\n### {SHORT_TERM} (unverified and may contain errors)\n{short_term}"
        );
    }
    Ok(context)
}

fn note_preview(
    dir: &Dir,
    name: &str,
    max_lines: usize,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let Some(file) = notes::optional_file(dir, name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    let end = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(max_lines - 1)
        .map_or(bytes.len(), |(i, _)| i + 1)
        .min(max_bytes);
    let truncated = end < bytes.len();
    let visible = match std::str::from_utf8(&bytes[..end]) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("valid UTF-8 prefix")
        }
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    };
    let mut text = visible.to_owned();
    if truncated {
        let _ = write!(
            text,
            "\n[{name} truncated to the first {max_lines} lines or {} KB.]",
            max_bytes / 1000
        );
    }
    Ok(Some(text))
}

const MAX_ROUTING_EXCERPTS: usize = 200;
const MAX_ROUTING_EXCERPT_CHARS: usize = 600;

fn split_note_entries(name: &str, text: &str, out: &mut Vec<String>) {
    let mut section: Option<String> = None;
    let mut current = String::new();

    let flush = |out: &mut Vec<String>, section: &Option<String>, current: &mut String| {
        let body = current.trim();
        if body.is_empty() || out.len() >= MAX_ROUTING_EXCERPTS {
            current.clear();
            return;
        }
        let header = match section {
            Some(sec) => format!("[{name} / {sec}] "),
            None => format!("[{name}] "),
        };
        let mut entry = header;
        let remaining = MAX_ROUTING_EXCERPT_CHARS.saturating_sub(entry.chars().count());
        let clipped: String = body.chars().take(remaining).collect();
        entry.push_str(&clipped);
        out.push(entry);
        current.clear();
    };

    for raw in text.lines() {
        if out.len() >= MAX_ROUTING_EXCERPTS {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            flush(out, &section, &mut current);
            continue;
        }
        if trimmed.starts_with('[') && trimmed.contains("truncated to the first") {
            continue;
        }
        if let Some(heading) = parse_markdown_heading(trimmed) {
            flush(out, &section, &mut current);
            section = (!heading.is_empty()).then(|| heading.to_owned());
            continue;
        }
        let is_indented = raw.starts_with(' ') || raw.starts_with('\t');
        if !is_indented && is_list_item_start(trimmed) {
            flush(out, &section, &mut current);
            current.push_str(trimmed);
            continue;
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(trimmed);
    }
    flush(out, &section, &mut current);
}

fn parse_markdown_heading(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
            return Some(rest.trim());
        }
    }
    None
}

fn is_list_item_start(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("+ ") {
        return true;
    }
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "))
}

// Format milliseconds since the Unix epoch as YYYY-MM-DD HH:MM UTC.
fn format_utc(unix_millis: u64) -> String {
    let minutes = unix_millis / 60_000;
    // Offset the civil calendar so leap days come at the end of each year.
    let days = minutes / 1440 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = (month_index + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes / 60 % 24,
        minutes % 60
    )
}

#[cfg(test)]
#[test]
fn formats_utc_across_day_and_leap_year_boundaries() {
    for (millis, date) in [
        (0, "1970-01-01 00:00 UTC"),
        (86_399_999, "1970-01-01 23:59 UTC"),
        (86_400_000, "1970-01-02 00:00 UTC"),
        (951_782_400_000, "2000-02-29 00:00 UTC"),
        (4_107_542_400_000, "2100-03-01 00:00 UTC"),
    ] {
        assert_eq!(format_utc(millis), date);
    }
}
