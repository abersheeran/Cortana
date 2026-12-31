//! Local Codex and DeepSeek Harness turns with persistent sessions and owner prompts.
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

/// Shared launcher and registry settings for a local coding agent.
pub struct AgentConfig {
    /// Executable name on PATH or path to the executable. Defaults to `codex`.
    /// Relative paths with a directory component resolve from the process's working directory.
    pub command: PathBuf,
    /// Arguments placed before the runtime-specific stdio parameters.
    pub args: Vec<String>,
    /// Location of the JSON session registry.
    pub sessions_path: PathBuf,
}

/// Configuration for the Codex app-server driver.
pub type CodexConfig = AgentConfig;

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            command: "codex".into(),
            args: Vec::new(),
            sessions_path: "codex-sessions.json".into(),
        }
    }
}

impl AgentConfig {
    /// Accept a local dsh launcher and optional patch arguments. The ACP profile is fixed.
    pub fn validated_dsh(mut self) -> Result<Self, BoxError> {
        if self.command.to_string_lossy().trim().is_empty() {
            return Err("dsh.command must be nonempty".into());
        }
        if self.command.is_relative() && self.command.components().count() > 1 {
            self.command = std::path::absolute(self.command)?;
        }
        if self.args.iter().any(|s| {
            matches!(
                s.trim().split('=').next(),
                Some(
                    "--" | "--profile"
                        | "--from-default-profile"
                        | "--dump-config"
                        | "--dump-default-config"
                        | "--yolo"
                        | "--dangerously-bypass-approvals-and-sandbox"
                )
            )
        }) {
            return Err("dsh.args cannot override the ACP profile or permission mode".into());
        }
        Ok(self)
    }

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

/// A saved Codex session and its latest activity.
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
    /// Whether a process is currently driving the session.
    pub running: bool,
}

/// A coding agent tool call awaiting permission.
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

/// Handles coding agent permission requests and questions on the owner's behalf.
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

/// Structured, allowlist-summarized progress reported by a running coding agent.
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

/// Observes safe, redacted intermediate progress from local coding agents.
pub trait Observer: Send + Sync {
    /// Handle one activity item for the tool call identified by `ctx`.
    fn on_activity(&self, ctx: &ToolContext, activity: Activity);
}

const SESSION_GUIDANCE: &str = r#"Before task_create in chat and before codex inside a task, read the multi-turn conversation. If compacted or referring to earlier turns, check transcript_search and transcript_read first. Inspect codex_sessions with cwd for repository work, then {"session": "<id>"} for each candidate. Compare each initial goal, prior prompts and results, cwd, context_tokens and running status. A "started" turn is interrupted if the session is idle or a newer turn exists. Decide whether to resume or start fresh using all this context."#;

/// A handle to one coding runtime with its own isolated session registry.
#[derive(Clone)]
pub struct SessionAgent(Arc<Inner>);

/// Codex App Server client.
pub type Codex = SessionAgent;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Codex,
    Dsh,
}

impl Driver {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Dsh => "DeepSeek Harness",
        }
    }
}

struct Inner {
    driver: Driver,
    command: PathBuf,
    args: Vec<String>,
    sessions: Registry,
    approver: Arc<dyn Approver>,
    observer: OnceLock<Arc<dyn Observer>>,
}

impl SessionAgent {
    /// Open or initialize the session registry. Codex starts on the first tool call.
    pub fn new(config: CodexConfig, approver: Arc<dyn Approver>) -> Result<Self, BoxError> {
        Self::open(config.validated()?, approver, Driver::Codex)
    }

    /// Launch DeepSeek Harness through its ACP stdio profile on the first tool call.
    pub fn deepseek_harness(
        config: AgentConfig,
        approver: Arc<dyn Approver>,
    ) -> Result<Self, BoxError> {
        Self::open(config.validated_dsh()?, approver, Driver::Dsh)
    }

    fn open(
        config: AgentConfig,
        approver: Arc<dyn Approver>,
        driver: Driver,
    ) -> Result<Self, BoxError> {
        Ok(Self(Arc::new(Inner {
            driver,
            command: config.command,
            args: config.args,
            sessions: Registry::open(config.sessions_path, driver.name())?,
            approver,
            observer: OnceLock::new(),
        })))
    }

    /// Register a host observer for structured, redacted activity.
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

    /// Return the tools that list and drive sessions for this runtime.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let code = self.clone();
        let list = self.clone();
        let label = self.0.driver.name();
        let (name, sessions) = match self.0.driver {
            Driver::Codex => ("codex", "codex_sessions"),
            Driver::Dsh => ("dsh", "dsh_sessions"),
        };
        let guidance = SESSION_GUIDANCE.replace("codex", name);
        let approvals = match self.0.driver {
            Driver::Codex => {
                "Cortana reviews permissions for each action and answers questions within scope. Secret questions go directly to the owner."
            }
            Driver::Dsh => {
                "Harness starts in read-only mode. Cortana reviews ACP permission requests one at a time. Ask unresolved questions in the original conversation."
            }
        };
        vec![
            tool(
                name,
                format!(
                    "Send one prompt to {label} and wait for its reply. A turn can take many minutes, so call this only inside a scheduled task. In a conversation, create a background task with task_create instead. Give it a self-contained prompt with the owner's requirements as stated, the context they rely on, the directory or session to continue, and how to check the result. Then tell the owner the work has started. Pass on the owner's requirements, context and constraints. When design is needed, ask {label} to propose it, clarify open points and check the plan and results against the owner's requirements. {guidance} Continue a session for follow-ups, fixes, reviews, or the next step of the same plan in the same directory. If a turn was interrupted, including by a restart, resume the same session and ask {label} to check what it already did before proceeding. Start a new session for unrelated work, another directory, or when the old context would confuse it, and give it a self-contained prompt. Use separate sessions for independent work (they can run concurrently) and one session for dependent steps. Review each reply and follow up until the work is done. {approvals} If a turn reports denied actions that need owner confirmation, ask the owner in conversation before proceeding. Unresolved questions may be forwarded to the owner."
                ),
                json!({"type":"object", "additionalProperties":false, "required":["prompt"], "properties":{
                    "prompt":{"type":"string", "description":format!("Instructions for this {label} turn.")},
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
                sessions,
                format!(
                    "List recent {label} sessions with compact history. Use session to inspect the full stored history when history_omitted_turns indicates a gap. {guidance}"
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
