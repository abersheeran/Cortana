//! Local Codex turns with a persistent session registry and owner prompts.
#![warn(missing_docs)]

mod protocol;
mod registry;

pub use protocol::OwnerWait;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use cortana_core::{BoxError, Tool, ToolContext, tool};
use serde::Deserialize;
use serde_json::{Value, json};

use registry::Registry;

/// Settings for launching Codex and keeping track of its sessions.
pub struct CodexConfig {
    /// Executable name on PATH or path to the executable. Defaults to `codex`.
    /// Relative paths with a directory component resolve from the process's working directory.
    pub command: PathBuf,
    /// Global arguments inserted before the app-server subcommand.
    pub args: Vec<String>,
    /// Location of the JSON session registry.
    pub sessions_path: PathBuf,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: "codex".into(),
            args: Vec::new(),
            sessions_path: "codex-sessions.json".into(),
        }
    }
}

impl CodexConfig {
    /// Reject sandbox bypasses and resolve executable paths before changing to a session's directory.
    pub fn validated(mut self) -> Result<Self, BoxError> {
        if self.command.to_string_lossy().trim().is_empty() {
            return Err("codex.command must be nonempty".into());
        }
        if self.args.iter().any(|arg| {
            matches!(
                arg.trim().split('=').next(),
                Some("--dangerously-bypass-approvals-and-sandbox" | "--yolo")
            )
        }) {
            return Err("codex.args cannot bypass approvals or the sandbox".into());
        }
        if self.command.is_relative() && self.command.components().count() > 1 {
            self.command = std::path::absolute(self.command)?;
        }
        Ok(self)
    }
}

/// The session requesting permission or an answer.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct SessionInfo {
    /// Codex's session identifier.
    pub id: String,
    /// Cortana's description of the session's purpose.
    pub title: String,
    /// Working directory used for each turn.
    pub cwd: PathBuf,
}

/// A Codex tool call awaiting permission.
#[derive(Clone, Debug)]
pub struct Permission {
    /// Name of the requested tool.
    pub tool: String,
    /// Tool arguments from Codex.
    pub input: Value,
    /// Codex's description of the requested action, if supplied.
    pub reason: Option<String>,
    /// Path that prompted this request, if supplied.
    pub blocked_path: Option<PathBuf>,
    /// Always empty. Cortana never proposes persistent grants to Codex.
    pub suggestions: Vec<Value>,
}

/// The approver's decision on a tool call.
#[derive(Debug, PartialEq, Eq)]
pub enum Approval {
    /// Allow this invocation.
    Allow,
    /// Treated as a single-use allow, without changing any policy.
    AllowAlways,
    /// Deny this invocation and give Codex a reason or instruction.
    Deny {
        /// Explanation included in the turn's denial list.
        message: String,
    },
}

/// An option the owner can choose in a question.
#[derive(Clone, Debug, Deserialize)]
pub struct OptionItem {
    /// Text to return as the answer when selected.
    pub label: String,
    /// Explanation shown with the option.
    #[serde(default)]
    pub description: String,
}

/// One question from Codex, with choices and support for a custom answer.
#[derive(Clone, Debug, Deserialize)]
pub struct Question {
    /// Identifier used to match the answer.
    pub id: String,
    /// Full question text.
    pub question: String,
    /// Short heading for the question.
    #[serde(default)]
    pub header: String,
    /// Choices in display order.
    #[serde(default, deserialize_with = "nullable_options")]
    pub options: Vec<OptionItem>,
    /// Whether the owner may select multiple choices.
    #[serde(default, alias = "multiSelect")]
    pub multi_select: bool,
    /// Secret input must always come directly from the owner.
    #[serde(default, rename = "isSecret")]
    pub is_secret: bool,
}

fn nullable_options<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<OptionItem>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Handles Codex's permission requests and questions on the owner's behalf.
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
    /// The wait ended because Codex exited or the turn was cancelled.
    Interrupted,
}

/// Structured, allowlist-summarized progress reported by a running Codex turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    /// Codex reported its session ID.
    Session {
        /// Codex's session identifier.
        session_id: String,
    },
    /// A command or patch started or finished.
    Tool {
        /// Codex item ID, shared by both events.
        id: String,
        /// Normalized tool name.
        name: String,
        /// Safe command name or file count, empty on completion.
        summary: String,
        /// Whether the item finished.
        done: bool,
        /// Whether the completed item failed or was declined.
        is_error: bool,
    },
    /// Codex reported its latest main-session context token count.
    ContextTokens {
        /// Input tokens reported by the server.
        tokens: u64,
    },
    /// Codex paused waiting for the owner to approve a tool or answer a question.
    WaitingOwner {
        /// Matching item ID when supplied by Codex.
        tool_id: Option<String>,
        /// Tool name or `AskUserQuestion`.
        tool: String,
        /// Allowlisted summary of the pending owner request.
        summary: Option<String>,
    },
    /// The owner responded or the wait ended.
    Resumed {
        /// Matching item ID when supplied by Codex.
        tool_id: Option<String>,
        /// How the wait ended.
        outcome: WaitOutcome,
    },
}

/// Observes safe, redacted intermediate progress from local Codex turns.
pub trait Observer: Send + Sync {
    /// Handle one activity item for the `codex` tool call identified by `ctx`.
    fn on_activity(&self, ctx: &ToolContext, activity: Activity);
}

/// A cheap-to-clone handle to the Codex tools and their session registry.
#[derive(Clone)]
pub struct Codex(Arc<Inner>);

struct Inner {
    command: PathBuf,
    args: Vec<String>,
    sessions: Registry,
    approver: Arc<dyn Approver>,
    observer: OnceLock<Arc<dyn Observer>>,
}

impl Codex {
    /// Open or initialize the session registry. Codex starts on the first tool call.
    pub fn new(config: CodexConfig, approver: Arc<dyn Approver>) -> Result<Self, BoxError> {
        let config = config.validated()?;
        Ok(Self(Arc::new(Inner {
            command: config.command,
            args: config.args,
            sessions: Registry::open(config.sessions_path)?,
            approver,
            observer: OnceLock::new(),
        })))
    }

    /// Register a host observer for structured, redacted Codex turn activity.
    /// Register once before starting turns.
    pub fn on_activity(&self, observer: Arc<dyn Observer>) {
        let _ = self.0.observer.set(observer);
    }

    /// Return the tools that list and drive Codex sessions.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let code = self.clone();
        let list = self.clone();
        vec![
            tool(
                "codex",
                "Send one turn to a local Codex session in a background task. Start a new session with `cwd` and `title`, or continue an existing session with `session` (check `codex_sessions` first). The prompt must stand on its own when starting a new session. Cortana reviews permissions and questions according to its policy and forwards unresolved items to the owner.",
                json!({"type":"object", "additionalProperties":false, "required":["prompt"], "properties":{
                    "prompt":{"type":"string", "description":"Instructions for this Codex turn."},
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
                "codex_sessions",
                "Inspect recent Codex sessions with multi-turn prompt/reply history so you can resume the right session instead of starting blind. Pass `cwd` to find sessions for a specific directory or repository, or `session` to inspect one session's full stored turn history.",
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
