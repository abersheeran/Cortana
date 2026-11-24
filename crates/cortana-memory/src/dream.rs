use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    io,
    path::Path,
    sync::Arc,
};

use cap_std::fs::Dir;
use cortana_core::{Agent, BoxError, Model, RunOptions, TapeStore, Usage};
use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, Parser, Tag};
use serde_json::Value;

use crate::{DREAM_TAPE, INDEX, INDEX_BYTES, INDEX_LINES, Memory, ROOT, State, format_utc, notes};

const PROMPT: &str = "You are consolidating your own long-term memory between conversations. Transcripts are ground truth. Verify notes against them and correct errors. Merge scattered or duplicate notes into reference pages. Mark facts verified with transcript references (tape#id) or mark them unverified. Promote stable, important knowledge into MEMORY.md and keep it a small index of what you know and where to find it. Move details into linked pages. Delete obsolete content, repair broken links, and add index pages where useful. Quote critical terms verbatim. Never make a page more detailed than its sources. Prefer correcting and merging over adding. Keep internal record references in the notes. Finish with a brief summary of your changes for the owner in everyday language.";

/// Coverage and output of a successful consolidation pass, or a skipped pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DreamReport {
    /// Whether there were no new entries and the model was not called.
    pub skipped: bool,
    /// Number of registered tapes with new entries.
    pub tapes: usize,
    /// Total number of new entries in those tapes.
    pub entries: usize,
    /// Steps taken by the consolidation agent.
    pub steps: usize,
    /// Total token usage for the pass.
    pub usage: Usage,
    /// Final summary produced by the model.
    pub text: String,
}

impl Memory {
    /// Consolidate notes using new registered entries and checkpoint a successful run.
    ///
    /// The caller decides when to dream between conversations. The checkpoint covers
    /// the entries present at the start of this pass.
    pub async fn dream(
        &self,
        model: Arc<dyn Model>,
        store: Arc<dyn TapeStore>,
    ) -> Result<DreamReport, BoxError> {
        let _dream = self.dreams.lock().await;
        let state = self.access(State::load).await?;
        let mut snapshot = BTreeMap::new();
        let mut report = DreamReport::default();
        let mut prompt = String::from("## New transcript entries\n");
        for name in state.tapes {
            let entries = store.read(&name).await?;
            snapshot.insert(name.clone(), entries.last().map_or(0, |entry| entry.id));
            let checkpoint = state.dreamed_through.get(&name).copied().unwrap_or(0);
            let fresh = &entries[entries.partition_point(|entry| entry.id <= checkpoint)..];
            if let (Some(first), Some(last)) = (fresh.first(), fresh.last()) {
                report.tapes += 1;
                report.entries += fresh.len();
                let _ = writeln!(
                    prompt,
                    "- {name}#{}–{} ({} entries, {} to {})",
                    first.id,
                    last.id,
                    fresh.len(),
                    format_utc(first.at),
                    format_utc(last.at)
                );
            }
        }
        if report.entries == 0 {
            return Ok(DreamReport {
                skipped: true,
                ..report
            });
        }
        prompt.push_str(&self.access(memory_summary).await?);
        tracing::debug!(
            tapes = report.tapes,
            entries = report.entries,
            "Consolidating memory"
        );
        let mut builder = Agent::builder(model)
            .store(store.clone())
            .system_prompt(PROMPT)
            .max_steps(200)
            .tool(self.tool())
            .tool(self.search_tool());
        for tool in self.transcript_tools(store) {
            builder = builder.tool(tool);
        }
        let agent = builder.build();
        let tape = agent.tape(DREAM_TAPE);
        tape.handoff("dream", Value::Null).await?;
        let output = agent.run(&tape, &prompt, RunOptions::default()).await?;
        self.access(move |dir| {
            let mut state = State::load(dir)?;
            state.dreamed_through.extend(snapshot);
            state.save(dir)
        })
        .await?;
        Ok(DreamReport {
            steps: output.steps,
            usage: output.usage,
            text: output.text,
            ..report
        })
    }
}

fn memory_summary(dir: &Dir) -> io::Result<String> {
    let inventory = notes::inventory(dir, usize::MAX)?;
    let files: HashSet<_> = inventory
        .iter()
        .filter(|note| !note.is_dir)
        .map(|note| note.path.as_str())
        .collect();
    let mut broken = Vec::new();
    let mut index = "MEMORY.md is missing".to_owned();
    for note in &inventory {
        if note.is_dir || !note.path.ends_with(".md") {
            continue;
        }
        let (parent, file) = notes::location(dir, Path::new(&note.path), false)?;
        let text = notes::read_text(&parent, file)?;
        if note.path == INDEX {
            index = format!(
                "MEMORY.md has {} lines and {} bytes",
                text.lines().count(),
                text.len()
            );
        }
        for event in Parser::new(&text) {
            if let Event::Start(Tag::Link { dest_url, .. }) = event
                && let Some(target) = relative_target(&dest_url)
                && !resolve(&note.path, &target).is_some_and(|path| files.contains(path.as_str()))
            {
                broken.push(format!("- {} → {dest_url}", note.path));
            }
        }
    }
    let links = if broken.is_empty() {
        "None.".into()
    } else {
        broken.join("\n")
    };
    Ok(format!(
        "\n## Memory tree\n{}\n{index}. Index limits: {INDEX_LINES} lines or {INDEX_BYTES} bytes.\n\n## Broken relative links\n{links}\n",
        notes::tree(ROOT, &inventory)
    ))
}

fn relative_target(link: &str) -> Option<String> {
    let path = link.split(['#', '?']).next()?;
    if path.is_empty() || path.starts_with('/') || path.split('/').next()?.contains(':') {
        return None;
    }
    Some(percent_decode_str(path).decode_utf8_lossy().into_owned())
}

fn resolve(source: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut segments: Vec<_> = source.split('/').collect();
    segments.pop();
    for part in target.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}
