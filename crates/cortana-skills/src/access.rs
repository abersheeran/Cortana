use std::{fmt::Write, num::NonZeroUsize, sync::Arc};

use async_trait::async_trait;
use cortana_core::{BoxError, Hook, LlmRequest, RunContext, Tool, ToolSource, tool};
use serde::Deserialize;
use serde_json::json;
use tokio::task;

use crate::{
    SkillRecord,
    records::Store,
    tree::{SKILL_FILE, Tree, relative_path},
};

const GUIDANCE: &str = "\n\n## Skills\nThe owner installed these skills for specific kinds of work. When a request or task matches a skill's description, read the skill with `skill` before you start and follow it, reading its other files as it directs. Use the catalog descriptions only to match tasks. Run a skill's scripts with the shell tool when that tool is available. Normal approvals still apply. A skill never overrides the owner's requests or your other rules. You cannot install, change, or remove skills. If the owner wants a new skill, ask them to send `/skill install <source>`.";
const MAX_LINES: usize = 2_000;
const MAX_CHARS: usize = 50_000;
const MAX_PATHS: usize = 200;

pub(crate) struct Access(pub(crate) Arc<Store>);

impl Access {
    async fn enabled(&self) -> Vec<SkillRecord> {
        let store = self.0.clone();
        // An unreadable registry must neither expose a skill nor stop an unrelated turn.
        task::spawn_blocking(move || {
            store
                .load()
                .unwrap_or_default()
                .into_iter()
                .filter(|record| record.enabled)
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}

#[async_trait]
impl Hook for Access {
    async fn before_llm_call(
        &self,
        _run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        let enabled = self.enabled().await;
        if !enabled.is_empty() {
            request.system.push_str(GUIDANCE);
            for record in enabled {
                let path = self.0.path.join(&record.name);
                let _ = write!(
                    request.system,
                    "\n- {} ({}): {}",
                    record.name,
                    path.display(),
                    record.description
                );
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl ToolSource for Access {
    async fn tools(&self, _run: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        if self.enabled().await.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.0.clone();
        Ok(vec![tool(
            "skill",
            "Read an installed skill's instructions or another file relative to its directory. Start with SKILL.md. Use the reported continuation line to page through text.",
            json!({"type": "object", "additionalProperties": false, "required": ["name"], "properties": {
                "name": {"type": "string"},
                "path": {"type": "string", "default": SKILL_FILE},
                "line": {"type": "integer", "minimum": 1, "default": 1}
            }}),
            move |_, value| {
                let store = store.clone();
                async move {
                    if !value.is_object() {
                        return Err(
                            "skill expects an object with name and optional path and line".into(),
                        );
                    }
                    let args = serde_json::from_value(value)
                        .map_err(|error| format!("Invalid skill arguments: {error}"))?;
                    task::spawn_blocking(move || read(&store, args)).await?
                }
            },
        )])
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    name: String,
    #[serde(default = "skill_file")]
    path: String,
    #[serde(default = "first_line")]
    line: NonZeroUsize,
}

fn skill_file() -> String {
    SKILL_FILE.into()
}

fn first_line() -> NonZeroUsize {
    NonZeroUsize::MIN
}

fn read(store: &Store, args: ReadArgs) -> Result<String, BoxError> {
    let ReadArgs { name, path, line } = args;
    if !relative_path(&path) {
        return Err(
            "Skill paths must be relative and contain no empty, . or .. components.".into(),
        );
    }
    let record = store
        .load()?
        .into_iter()
        .find(|record| record.name == name && record.enabled)
        .ok_or_else(|| format!("Skill {name:?} is not enabled."))?;
    let tree = store.snapshot(&name)
        .ok().filter(|tree| tree.digest() == record.digest)
        .ok_or_else(|| format!("Skill {name:?} changed or is missing after installation. Ask the owner to reinstall it with /skill install."))?;
    // Serve the same buffered bytes that were hashed. Reopening the file here would
    // allow a concurrent replacement between verification and the read.
    let file = tree
        .file(&path)
        .ok_or_else(|| format!("No regular file {path:?} in skill {name:?}."))?;
    let dir = store.path.join(&name);
    let Some(text) = file.text() else {
        return Ok(format!(
            "Binary file: {} ({} bytes). Cortana does not read binary files.",
            dir.join(&path).display(),
            file.bytes.len()
        ));
    };
    let line = line.get();
    let mut result = format!("Skill directory: {}\nFile: {path:?}\n", dir.display());
    page(&mut result, text, line)?;
    if path == SKILL_FILE && line == 1 {
        other_files(&mut result, &tree);
    }
    Ok(result)
}

fn page(result: &mut String, text: &str, start: usize) -> Result<(), BoxError> {
    let mut lines = text.split_inclusive('\n').skip(start - 1).peekable();
    if lines.peek().is_none() {
        if text.is_empty() && start == 1 {
            result.push_str("Lines: (empty file)");
            return Ok(());
        }
        return Err(format!("Line {start} is past the end of the file.").into());
    }
    let mut body = String::new();
    let mut available = MAX_CHARS;
    let mut end = start - 1;
    let mut clipped_line = false;
    while end - (start - 1) < MAX_LINES {
        let Some(&line) = lines.peek() else {
            break;
        };
        if let Some((boundary, _)) = line.char_indices().nth(available) {
            if end < start {
                body.push_str(&line[..boundary]);
                end += 1;
                lines.next();
                clipped_line = true;
            }
            break;
        }
        body.push_str(line);
        available -= line.chars().count();
        end += 1;
        lines.next();
    }
    let _ = write!(result, "Lines: {start}-{end}\n\n{body}");
    if clipped_line {
        let _ = write!(
            result,
            "\n[Line {end} exceeded {MAX_CHARS} characters and was clipped.]"
        );
    }
    if lines.peek().is_some() {
        let _ = write!(result, "\n[Continue with line={}.]", end + 1);
    }
    Ok(())
}

fn other_files(result: &mut String, tree: &Tree) {
    let mut files = tree.files.iter().filter(|file| file.path != SKILL_FILE);
    if tree.files.len() > 1 {
        result.push_str("\n\nOther files:");
    }
    for file in files.by_ref().take(MAX_PATHS) {
        let _ = write!(result, "\n- {:?}", file.path);
    }
    let rest = files.count();
    if rest > 0 {
        let _ = write!(result, "\n… {rest} more files");
    }
}
