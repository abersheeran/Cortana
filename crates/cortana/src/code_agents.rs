//! Code Agent discovery, preference and pre-execution routing.
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use cortana_claude_code::ClaudeCode;
use cortana_codex::Codex;
use cortana_core::{
    BoxError, EntryKind, Hook, Message, RunContext, TapeEntry, TapeStore, Tool, ToolCall,
    ToolDecision,
};
use cortana_live::{is_task, task_id, thread};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    app::{AppSettings, strip_interjection_frame},
    config::ClaudeCodeApproval,
    policy::owner_context,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodeAgentId {
    ClaudeCode,
    Codex,
}

pub(crate) struct CodeAgentSpec {
    pub id: CodeAgentId,
    pub label: &'static str,
    pub tool: &'static str,
    pub sessions_tool: &'static str,
    pub default_command: &'static str,
    aliases: &'static [&'static str],
}

pub(crate) static CODE_AGENTS: &[CodeAgentSpec] = &[
    CodeAgentSpec {
        id: CodeAgentId::ClaudeCode,
        label: "Claude Code",
        tool: "claude_code",
        sessions_tool: "claude_code_sessions",
        default_command: "claude",
        aliases: &["claude code", "claude-code", "claude_code", "claude"],
    },
    CodeAgentSpec {
        id: CodeAgentId::Codex,
        label: "Codex",
        tool: "codex",
        sessions_tool: "codex_sessions",
        default_command: "codex",
        aliases: &["openai codex", "codex cli", "codex"],
    },
];

impl CodeAgentId {
    pub(crate) fn spec(self) -> &'static CodeAgentSpec {
        CODE_AGENTS
            .iter()
            .find(|s| s.id == self)
            .expect("registered Code Agent")
    }
}

/// Only configured agents have an approval mode. Executable availability is checked at launch.
#[derive(Clone, Copy, Default)]
pub(crate) struct CodeAgentPolicy {
    pub configured_default: Option<CodeAgentId>,
    pub claude_code: Option<ClaudeCodeApproval>,
    pub codex: Option<ClaudeCodeApproval>,
}

impl CodeAgentPolicy {
    pub(crate) fn approval(self, id: CodeAgentId) -> Option<ClaudeCodeApproval> {
        match id {
            CodeAgentId::ClaudeCode => self.claude_code,
            CodeAgentId::Codex => self.codex,
        }
    }

    pub(crate) fn enabled(self) -> impl Iterator<Item = &'static CodeAgentSpec> {
        let preferred = self.configured_default.unwrap_or(CodeAgentId::ClaudeCode);
        std::iter::once(preferred.spec())
            .chain(CODE_AGENTS.iter().filter(move |a| a.id != preferred))
            .filter(move |a| self.approval(a.id).is_some())
    }

    pub(crate) fn effective_default(self) -> Option<CodeAgentId> {
        self.enabled().next().map(|agent| agent.id)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ExplicitAgent {
    None,
    Single(CodeAgentId),
    Multiple,
}

fn parse_explicit_code_agent(text: &str) -> ExplicitAgent {
    // Strip URLs, path spans, and dotted filenames before testing ASCII
    // boundaries so CJK text directly abutting an alias or path is preserved.
    static FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[a-z0-9_@+~.-]*\.[a-z0-9_][a-z0-9_.-]*").unwrap());
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:~[/\\]|[/\\]|[a-z]:[/\\]|[a-z0-9_@+~.-]+[/\\])[a-z0-9_@+~./\\:-]*")
            .unwrap()
    });
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s，。！？、；「」“”`"<>]+"#).unwrap()
    });
    let mut plain = String::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('>')
            || line.starts_with("[Desktop reply context")
            || line.starts_with("[Telegram reply context")
            || line.starts_with("[MCP prompt")
        {
            continue;
        }
        let line = URL.replace_all(line, " ");
        let line = PATH.replace_all(&line, " ");
        for token in line.split(|c: char| {
            c.is_whitespace() || "，。！？、；：（）「」“”`\"'()[]{}<>,;".contains(c)
        }) {
            plain.push_str(&FILE.replace_all(token, " "));
            plain.push(' ');
        }
    }
    plain.make_ascii_lowercase();
    let mut matches = CODE_AGENTS.iter().filter(|a| {
        a.aliases.iter().any(|alias| {
            plain.match_indices(alias).any(|(start, name)| {
                !plain[..start].ends_with(|c: char| c.is_ascii_alphanumeric())
                    && !plain[start + name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
            })
        })
    });
    match (matches.next(), matches.next()) {
        (None, _) => ExplicitAgent::None,
        (Some(agent), None) => ExplicitAgent::Single(agent.id),
        _ => ExplicitAgent::Multiple,
    }
}

// Some(None) means a real owner turn without a mention. In that case a
// model-authored task prompt must never become the owner's choice.
fn latest_owner_turn(entries: &[TapeEntry]) -> Option<ExplicitAgent> {
    let entries = &entries[owner_context::boundary(entries)..];
    let owners: Vec<_> = owner_context::owner_entries(entries, false).collect();
    let &(last_entry, _) = owners.last()?;
    let turn_start = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message(Message::Assistant(reply))
                if entry.id < last_entry.id && reply.tool_calls.is_empty() =>
            {
                Some(entry.id)
            }
            _ => None,
        })
        .unwrap_or(0);
    let messages: Vec<_> = owners
        .into_iter()
        .filter(|(entry, _)| entry.id > turn_start)
        .map(|(_, text)| text)
        .collect();
    Some(parse_explicit_code_agent(&messages.join("\n")))
}

fn latest_task_turn(entries: &[TapeEntry]) -> Option<ExplicitAgent> {
    let last = entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))?;
    let mut messages = Vec::new();
    for entry in entries[..=last].iter().rev() {
        match &entry.kind {
            EntryKind::Message(Message::Assistant(reply)) if reply.tool_calls.is_empty() => break,
            EntryKind::Message(Message::User(text)) => {
                messages.push(strip_interjection_frame(text).unwrap_or(text))
            }
            _ => {}
        }
    }
    messages.reverse();
    Some(parse_explicit_code_agent(&messages.join("\n")))
}

pub(crate) struct CodeAgentDispatcher {
    store: Arc<dyn TapeStore>,
    pub policy: CodeAgentPolicy,
    claude_code: Option<ClaudeCode>,
    codex: Option<Codex>,
}

impl CodeAgentDispatcher {
    pub(crate) fn new(settings: &AppSettings, store: Arc<dyn TapeStore>) -> Self {
        Self {
            store,
            policy: CodeAgentPolicy {
                configured_default: settings.configured_default,
                claude_code: settings
                    .claude_code
                    .as_ref()
                    .map(|_| settings.claude_code_approval.unwrap_or_default()),
                codex: settings
                    .codex
                    .as_ref()
                    .map(|_| settings.codex_approval.unwrap_or_default()),
            },
            claude_code: settings.claude_code.clone(),
            codex: settings.codex.clone(),
        }
    }

    pub(crate) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.policy
            .enabled()
            .flat_map(|agent| match agent.id {
                CodeAgentId::ClaudeCode => self.claude_code.as_ref().unwrap().tools(),
                CodeAgentId::Codex => self.codex.as_ref().unwrap().tools(),
            })
            .collect()
    }

    async fn owner_intent(&self, run: &RunContext) -> Result<ExplicitAgent, BoxError> {
        if is_task(run) && thread(run) != run.tape.name() {
            let entries = self.store.read(thread(run)).await?;
            if !entries.is_empty() {
                let source = task_id(run)
                    .and_then(|id| owner_context::before_task(&entries, id))
                    .unwrap_or(&entries);
                if let Some(intent) = latest_owner_turn(source) {
                    return Ok(intent);
                }
                if source.len() != entries.len()
                    && let Some(intent) = latest_owner_turn(&entries)
                {
                    return Ok(intent);
                }
                return Ok(ExplicitAgent::None);
            }
        }
        let entries = run.tape.entries().await?;
        if is_task(run) {
            return Ok(latest_task_turn(&entries).unwrap_or(ExplicitAgent::None));
        }
        Ok(latest_owner_turn(&entries).unwrap_or(ExplicitAgent::None))
    }

    async fn session_owner(
        &self,
        called: CodeAgentId,
        session: &str,
    ) -> Result<Option<CodeAgentId>, BoxError> {
        let mut owner = None;
        for agent in self.policy.enabled() {
            let found = match agent.id {
                CodeAgentId::ClaudeCode => {
                    self.claude_code
                        .as_ref()
                        .unwrap()
                        .has_session(session)
                        .await?
                }
                CodeAgentId::Codex => self.codex.as_ref().unwrap().has_session(session).await?,
            };
            if found {
                // A shared ID is unambiguous when qualified with its tool name.
                if agent.id == called {
                    return Ok(Some(called));
                }
                owner = Some(agent.id);
            }
        }
        Ok(owner)
    }

    pub(crate) async fn sessions(&self, id: CodeAgentId) -> Result<Vec<Value>, BoxError> {
        fn snapshots(items: Vec<impl Serialize>) -> Result<Vec<Value>, BoxError> {
            items
                .into_iter()
                .map(|s| Ok(serde_json::to_value(s)?))
                .collect()
        }
        match (id, &self.claude_code, &self.codex) {
            (CodeAgentId::ClaudeCode, Some(agent), _) => snapshots(agent.sessions().await?),
            (CodeAgentId::Codex, _, Some(agent)) => snapshots(agent.sessions().await?),
            _ => Ok(Vec::new()),
        }
    }

    async fn check_task(&self, run: &RunContext, prompt: &str) -> Result<ToolDecision, BoxError> {
        let requested = parse_explicit_code_agent(prompt);
        if requested == ExplicitAgent::None {
            return Ok(ToolDecision::Proceed);
        }
        match self.owner_intent(run).await? {
            ExplicitAgent::Single(named) if self.policy.approval(named).is_none() => {
                let substituting = match requested {
                    ExplicitAgent::Single(id) => self.policy.approval(id).is_some(),
                    ExplicitAgent::Multiple => self.policy.enabled().next().is_some(),
                    ExplicitAgent::None => false,
                };
                if substituting {
                    return Ok(disabled(named.spec()));
                }
            }
            ExplicitAgent::None => {
                if let (ExplicitAgent::Single(other), Some(default)) =
                    (requested, self.policy.effective_default())
                    && other != default
                    && self.policy.approval(other).is_some()
                    && !self.sessions(other).await?.iter().any(|s| {
                        s["id"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty() && prompt.contains(id))
                    })
                {
                    let (other, default) = (other.spec(), default.spec());
                    return Ok(ToolDecision::Deny(format!(
                        "The configured default Code Agent is `{}` ({}). The owner did not request `{}`. Use `{}`, or include an existing {} session ID if continuing one.",
                        default.tool, default.label, other.tool, default.tool, other.label
                    )));
                }
            }
            _ => {}
        }
        Ok(ToolDecision::Proceed)
    }
}

fn disabled(agent: &CodeAgentSpec) -> ToolDecision {
    ToolDecision::Deny(format!(
        "The owner explicitly requested {}, which is disabled in 设置 → Code Agent. Tell the owner and do not substitute another Code Agent.",
        agent.label
    ))
}

fn foreground(agent: &CodeAgentSpec) -> ToolDecision {
    ToolDecision::Deny(format!(
        r#"{} only runs in scheduled tasks because a turn can take many minutes. Before task_create in chat and before {} inside a task, read the multi-turn conversation. If compacted or referring to earlier turns, check transcript_search and transcript_read first. Inspect {} with cwd for repository work, then {{"session": "<id>"}} for each candidate. Compare each initial goal, prior prompts and results, cwd, context_tokens and running status. A "started" turn is interrupted if the session is idle or a newer turn exists. Decide whether to resume or start fresh using all this context. Create a background task with task_create. Give it a self-contained prompt with the owner's requirements, context, constraints, directory or session ID, and how to check the result. Then tell the owner the work has started."#,
        agent.label, agent.tool, agent.sessions_tool
    ))
}

#[async_trait]
impl Hook for CodeAgentDispatcher {
    async fn before_tool_call(
        &self,
        run: &RunContext,
        call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        if !is_task(run) && call.name == "task_create" {
            return self
                .check_task(run, call.arguments["prompt"].as_str().unwrap_or_default())
                .await;
        }
        let Some(called) = CODE_AGENTS.iter().find(|a| a.tool == call.name) else {
            return Ok(ToolDecision::Proceed);
        };
        if call.arguments["session"]
            .as_str()
            .is_some_and(|s| s.trim().is_empty())
        {
            // The tools distinguish omitted session IDs from empty strings.
            call.arguments["session"] = Value::Null;
        }
        if let Some(session) = call.arguments["session"].as_str() {
            let owner = self.session_owner(called.id, session).await?;
            if is_task(run) {
                if let Some(owner) = owner.filter(|id| *id != called.id) {
                    let agent = owner.spec();
                    return Ok(ToolDecision::Deny(format!(
                        "Session {session} belongs to {}. Resume it via `{}` after checking `{}`.",
                        agent.label, agent.tool, agent.sessions_tool
                    )));
                }
                return Ok(ToolDecision::Proceed);
            }
            if let Some(owner) = owner {
                return Ok(foreground(owner.spec()));
            }
        }
        let intent = self.owner_intent(run).await?;
        let target = match intent {
            ExplicitAgent::Single(id) if self.policy.approval(id).is_none() => {
                return Ok(disabled(id.spec()));
            }
            ExplicitAgent::Single(id) => id.spec(),
            ExplicitAgent::Multiple if is_task(run) => return Ok(ToolDecision::Proceed),
            _ => self.policy.effective_default().unwrap_or(called.id).spec(),
        };
        if !is_task(run) {
            return Ok(foreground(target));
        }
        if target.id != called.id {
            let reason = if intent == ExplicitAgent::None {
                "The configured default Code Agent is"
            } else {
                "The owner explicitly requested"
            };
            return Ok(ToolDecision::Deny(format!(
                "{reason} `{}` ({}). Check `{}` first, then start new coding sessions with `{}`. Pass `session` only if resuming an existing {} session.",
                target.tool, target.label, target.sessions_tool, target.tool, called.label
            )));
        }
        Ok(ToolDecision::Proceed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CodeAgentId::{ClaudeCode, Codex};
    use ExplicitAgent::{Multiple, None, Single};

    #[test]
    fn explicit_agent_uses_owner_words_and_ascii_boundaries() {
        for (text, expected) in [
            ("让Claude Code看看", Single(ClaudeCode)),
            ("claude_code then claude-code", Single(ClaudeCode)),
            ("ask CLAUDE", Single(ClaudeCode)),
            ("用Codex改", Single(Codex)),
            ("openai CODEX / Codex CLI.", Single(Codex)),
            ("别用 Claude Code，改用 Codex", Multiple),
            ("先让 Claude Code 写再让 Codex review", Multiple),
            ("MYCODEX codex2 9claude ClaudeX", None),
            (
                "CLAUDE.md .claude .codex .claude/ codex.rs codex-sessions.json",
                None,
            ),
            ("改一下/private/tmp/cortana-codex-wt，读CLAUDE.md", None),
            (
                "https://example.org/search?q=(claude,code);agent=codex",
                None,
            ),
            ("更新 .codex/config.toml 和 .claude/settings.json", None),
            ("用Codex，修改 /tmp/cortana-claude-code-wt", Single(Codex)),
            ("用Codex改/private/tmp/app/main.py", Single(Codex)),
            (
                "用Codex改crates/cortana-claude-code/src/lib.rs",
                Single(Codex),
            ),
            (
                "让Claude看~/projects/cortana-codex/README.md",
                Single(ClaudeCode),
            ),
            ("看 /private/tmp/中文目录/codex-notes/a.md", None),
            (
                "https://host.invalid/claude?agent=codex C:\\tools\\codex",
                None,
            ),
            (
                "读 claude.ts codex.tsx claude.py codex.toml，用 Claude Code",
                Single(ClaudeCode),
            ),
            (
                "[Desktop reply context. ...]\n> use Claude Code\n[End Desktop reply context]\n用Codex改",
                Single(Codex),
            ),
            ("[MCP prompt] codex\n> user: Claude Code", None),
            ("> Codex\n继续", None),
        ] {
            assert_eq!(parse_explicit_code_agent(text), expected, "{text}");
        }
    }
}
