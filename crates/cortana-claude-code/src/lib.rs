//! Local Claude Code turns with a persistent session registry and owner prompts.
#![warn(missing_docs)]

mod protocol;
mod registry;

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use cortana_core::{BoxError, RunContext, Tool, tool};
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

/// The session that is requesting input from the owner.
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

/// The owner's decision on a tool call.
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

/// Delivers Claude Code's permission requests and questions to the owner.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Ask the owner whether the requested tool may run.
    async fn approve(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        request: &Permission,
    ) -> Approval;

    /// Return a label, several labels joined with `, `, or a custom answer.
    /// Return `None` to skip the outstanding group of questions.
    async fn answer(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        question: &Question,
    ) -> Option<String>;
}

/// A cheap-to-clone handle to the Claude Code tools and their session registry.
#[derive(Clone)]
pub struct ClaudeCode(Arc<Inner>);

struct Inner {
    command: PathBuf,
    args: Vec<String>,
    sessions: Registry,
    approver: Arc<dyn Approver>,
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
        })))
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
                "Send one prompt to Claude Code and wait for its reply. A turn can take many minutes, so call this only inside a scheduled task. In a conversation, create a background task with task_create instead. Give it a self-contained prompt with the owner's requirements as stated, the context they rely on, the directory or session to continue, and how to check the result. Then tell the owner the work has started. Claude Code is a far stronger engineer than you. Give it the owner's requirements, context, and constraints, and do not design the solution or dictate the implementation yourself. When the work needs a design, ask Claude Code to propose one and discuss it before it implements: question unclear points and check the design against the owner's requirements. Judge its work by the owner's requirements, not by your own idea of the solution. Check claude_code_sessions first. Continue a session for follow-ups, fixes, reviews, or the next step of the same plan in the same directory. If a turn was interrupted, including by a restart, resume the same session and ask Claude Code to check what it already did before proceeding. Start a new session for unrelated work, another directory, or when the old context would confuse it, and give it a self-contained prompt. Use separate sessions for independent work (they can run concurrently) and one session for dependent steps. Review each reply and follow up until the work is done. Turns may ask the owner for approval.",
                json!({"type":"object", "additionalProperties":false, "required":["prompt"], "properties":{
                    "prompt":{"type":"string", "description":"Instructions for this Claude Code turn."},
                    "session":{"type":"string", "description":"Existing session ID. Omit to start a new session."},
                    "cwd":{"type":"string", "description":"Absolute path to an existing directory. Required for a new session only."},
                    "title":{"type":"string", "description":"Short purpose of the session. Required for a new session, optional to rename an existing one."}
                }}),
                move |ctx, args| {
                    let code = code.clone();
                    async move { code.turn(&ctx.run, serde_json::from_value(args)?).await }
                },
            ),
            tool(
                "claude_code_sessions",
                "List the 20 most recently used Claude Code sessions with their purpose, directory, usage, recent prompt and reply, and running status. Check this before choosing to continue or start a session.",
                json!({"type":"object", "additionalProperties":false, "properties":{}}),
                move |_, args| {
                    let code = list.clone();
                    async move {
                        serde_json::from_value::<List>(args)?;
                        code.0.sessions.list().await
                    }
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
struct List {}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
