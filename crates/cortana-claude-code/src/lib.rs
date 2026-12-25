//! Local Claude Code turns with a persistent session registry and owner prompts.
#![warn(missing_docs)]

mod protocol;
mod registry;

pub use protocol::{OwnerWait, origin_only_url, summarize_shell_command};
pub use registry::SessionTurn;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use cortana_core::{BoxError, Tool, ToolContext, tool};
use serde::Deserialize;
use serde_json::{Value, json};

use registry::Registry;

/// Settings for launching Claude Code and keeping track of its sessions.
pub struct ClaudeCodeConfig {
    /// Executable name on PATH or path to the executable. Defaults to `claude`.
    /// Relative paths with a directory component resolve from the process's working directory.
    pub command: PathBuf,
    /// Extra arguments appended to each turn's Claude Code command line.
    pub args: Vec<String>,
    /// Location of the JSON session registry.
    pub sessions_path: PathBuf,
}

impl Default for ClaudeCodeConfig {
    fn default() -> Self {
        Self {
            command: "claude".into(),
            args: Vec::new(),
            sessions_path: "claude-code-sessions.json".into(),
        }
    }
}

/// The session requesting permission or an answer.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct SessionInfo {
    /// Claude Code's session identifier.
    pub id: String,
    /// Cortana's description of the session's purpose.
    pub title: String,
    /// Working directory used for each turn.
    pub cwd: PathBuf,
}

/// A saved Claude Code session and its latest activity.
#[derive(Debug, serde::Serialize)]
pub struct SessionSnapshot {
    /// Session identifier, title, and working directory.
    #[serde(flatten)]
    pub info: SessionInfo,
    /// Time last used, in Unix milliseconds.
    pub last_used: u64,
    /// Number of recorded turns.
    pub turns: u64,
    /// Latest context size if usage was reported.
    pub context_tokens: Option<u64>,
    /// Short preview of the last request.
    pub last_request: Option<String>,
    /// Short preview of the last reply.
    pub last_reply: Option<String>,
    /// Whether this process is currently driving the session.
    pub running: bool,
}

/// A Claude Code tool call awaiting permission.
#[derive(Clone, Debug)]
pub struct Permission {
    /// Name of the requested tool.
    pub tool: String,
    /// Tool arguments from Claude Code.
    pub input: Value,
    /// Claude Code's description of the requested action, if supplied.
    pub description: Option<String>,
    /// Path that prompted this request, if supplied.
    pub blocked_path: Option<String>,
    /// Whether Claude Code supplied an allow rule or a directory to add.
    pub can_always: bool,
}

/// The approver's decision on a tool call.
#[derive(Debug, PartialEq, Eq)]
pub enum Approval {
    /// Allow this invocation.
    Allow,
    /// Allow and apply the suggested rules and directories, if supplied.
    AllowAlways,
    /// Deny this invocation and optionally give Claude Code a reason or instruction.
    Deny(Option<String>),
}

/// An option the owner can choose in a question.
#[derive(Clone, Debug, Deserialize)]
pub struct Choice {
    /// Text to return as the answer when selected.
    pub label: String,
    /// Explanation shown with the option.
    pub description: String,
}

/// One question from Claude Code, with choices and support for a custom answer.
#[derive(Clone, Debug, Deserialize)]
pub struct Question {
    /// Full question text.
    pub question: String,
    /// Short heading for the question.
    pub header: String,
    /// Choices in display order.
    pub options: Vec<Choice>,
    /// Whether the owner may select multiple choices.
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
}

/// Handles Claude Code's permission requests and questions on the owner's behalf.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Decide one request. Call wait.enter() immediately before asking the owner.
    async fn approve(
        &self,
        ctx: &ToolContext,
        session: &SessionInfo,
        request: &Permission,
        wait: &mut OwnerWait,
    ) -> Approval;

    /// Return a label, several labels joined with `, `, or a custom answer.
    /// Return `None` to skip the outstanding group of questions.
    /// Call `wait.enter()` only when forwarding the question to the owner.
    async fn answer(
        &self,
        ctx: &ToolContext,
        session: &SessionInfo,
        question: &Question,
        wait: &mut OwnerWait,
    ) -> Option<String>;
}

/// Resolution of a synchronous owner approval or question wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The owner allowed the tool call or answered the question.
    Allowed,
    /// The owner denied the tool call or skipped the question.
    Denied,
    /// The wait ended because Claude Code exited or the turn was cancelled.
    Interrupted,
}

/// Structured, allowlist-summarized progress reported by a running Claude Code turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    /// Claude Code reported its session ID.
    Session {
        /// Claude Code's session identifier.
        session_id: String,
    },
    /// Claude Code invoked an internal tool (target reduced to an allowlisted safe summary).
    ToolStarted {
        /// Tool invocation identifier (`tool_use.id`), or empty if absent.
        tool_id: String,
        /// Tool name reported by Claude Code.
        name: String,
        /// Allowlisted target summary (never file contents, diffs, raw args, or secrets).
        summary: Option<String>,
    },
    /// Claude Code finished an internal tool invocation.
    ToolFinished {
        /// Matching `tool_use_id`.
        tool_id: String,
        /// Whether the tool result reported an error.
        is_error: bool,
    },
    /// Claude Code reported its latest main-session context token count.
    ContextTokens {
        /// Total input + cache context tokens on the latest top-level assistant message.
        tokens: u64,
    },
    /// Claude Code paused waiting for the owner to approve a tool or answer a question.
    WaitingOwner {
        /// Matching `tool_use_id` when supplied by Claude Code.
        tool_id: Option<String>,
        /// Tool name or `AskUserQuestion`.
        tool: String,
        /// Allowlisted summary of the pending owner request.
        summary: Option<String>,
    },
    /// The owner responded or the wait ended.
    Resumed {
        /// Matching `tool_use_id` when supplied by Claude Code.
        tool_id: Option<String>,
        /// How the wait ended.
        outcome: WaitOutcome,
    },
}

/// Observes safe, redacted intermediate progress from local Claude Code turns.
pub trait Observer: Send + Sync {
    /// Handle one activity item for the `claude_code` tool call identified by `ctx`.
    fn on_activity(&self, ctx: &ToolContext, activity: Activity);
}

const SESSION_GUIDANCE: &str = r#"Before task_create in chat and before claude_code inside a task, read the multi-turn conversation. If compacted or referring to earlier turns, check transcript_search and transcript_read first. Inspect claude_code_sessions with cwd for repository work, then {"session": "<id>"} for each candidate. Compare each initial goal, prior prompts and results, cwd, context_tokens and running status. A "started" turn is interrupted if the session is idle or a newer turn exists. Decide whether to resume or start fresh using all this context."#;

/// A cheap-to-clone handle to the Claude Code tools and their session registry.
#[derive(Clone)]
pub struct ClaudeCode(Arc<Inner>);

struct Inner {
    command: PathBuf,
    args: Vec<String>,
    sessions: Registry,
    approver: Arc<dyn Approver>,
    observer: OnceLock<Arc<dyn Observer>>,
}

impl ClaudeCode {
    /// Open or initialize the session registry. Claude Code starts on the first tool call.
    pub fn open(config: ClaudeCodeConfig, approver: Arc<dyn Approver>) -> Result<Self, BoxError> {
        let command = if config.command.is_relative() && config.command.components().count() > 1 {
            std::path::absolute(config.command)?
        } else {
            config.command
        };
        Ok(Self(Arc::new(Inner {
            command,
            args: config.args,
            sessions: Registry::open(config.sessions_path)?,
            approver,
            observer: OnceLock::new(),
        })))
    }

    /// Register a host observer for structured, redacted Claude Code turn activity.
    /// Register once before starting turns.
    pub fn on_activity(&self, observer: Arc<dyn Observer>) {
        let _ = self.0.observer.set(observer);
    }

    /// Whether the local registry contains this session ID.
    pub async fn has_session(&self, id: &str) -> Result<bool, BoxError> {
        self.0.sessions.has_session(id).await
    }

    /// List saved sessions in most recently used order.
    pub async fn sessions(&self) -> Result<Vec<SessionSnapshot>, BoxError> {
        Ok(self
            .0
            .sessions
            .listed()
            .await?
            .into_iter()
            .map(|(session, running)| SessionSnapshot {
                info: session.info,
                last_used: session.last_used,
                turns: session.turns,
                context_tokens: (session.context_tokens > 0).then_some(session.context_tokens),
                last_request: Some(session.last_prompt).filter(|text| !text.is_empty()),
                last_reply: Some(session.last_result).filter(|text| !text.is_empty()),
                running,
            })
            .collect())
    }

    /// Return the tools that list and drive Claude Code sessions.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let code = self.clone();
        let list = self.clone();
        vec![
            tool(
                "claude_code",
                format!(
                    "Send one prompt to Claude Code and wait for its reply. A turn can take many minutes, so call this only inside a scheduled task. In a conversation, create a background task with task_create instead. Give it a self-contained prompt with the owner's requirements as stated, the context they rely on, the directory or session to continue, and how to check the result. Then tell the owner the work has started. Pass on the owner's requirements, context and constraints. When design is needed, ask Claude Code to propose it, clarify open points and check the plan and results against the owner's requirements. {SESSION_GUIDANCE} Continue a session for follow-ups, fixes, reviews, or the next step of the same plan in the same directory. If a turn was interrupted, including by a restart, resume the same session and ask Claude Code to check what it already did before proceeding. Start a new session for unrelated work, another directory, or when the old context would confuse it, and give it a self-contained prompt. Use separate sessions for independent work (they can run concurrently) and one session for dependent steps. Review each reply and follow up until the work is done. Cortana handles Claude Code permission approvals and reviews plans. If a turn reports denied actions that need owner confirmation, ask the owner in conversation before proceeding. Unresolved questions may be forwarded to the owner."
                ),
                json!({"type":"object", "additionalProperties":false, "required":["prompt"], "properties":{
                    "prompt":{"type":"string", "description":"Instructions for this Claude Code turn."},
                    "session":{"type":"string", "description":"Existing session ID. Omit to start a new session."},
                    "cwd":{"type":"string", "description":"Absolute path to an existing directory. Required for a new session only."},
                    "title":{"type":"string", "description":"Short purpose of the session. Required for a new session, optional to rename an existing one."}
                }}),
                move |ctx, args| {
                    let code = code.clone();
                    async move { code.turn(&ctx, serde_json::from_value(args)?).await }
                },
            ),
            tool(
                "claude_code_sessions",
                format!(
                    "List recent Claude Code sessions with compact history. Use session to inspect the full stored history when history_omitted_turns indicates a gap. {SESSION_GUIDANCE}"
                ),
                json!({"type":"object", "additionalProperties":false, "properties":{
                    "session":{"type":"string","minLength":1,"description":"Return one session with full stored turn excerpts."},
                    "cwd":{"type":"string","description":"List sessions in this directory, its parents or descendants."},
                    "limit":{"type":"integer","minimum":1,"maximum":50,"default":20,"description":"Maximum number of sessions in list mode."}
                }}),
                move |_, args| {
                    let code = list.clone();
                    async move { code.0.sessions.list(serde_json::from_value(args)?).await }
                },
            ),
        ]
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    prompt: String,
    session: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    session: Option<String>,
    cwd: Option<PathBuf>,
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    20
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
