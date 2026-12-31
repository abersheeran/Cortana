use std::{
    collections::{BTreeMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::code_agents::{CodeAgentId, CodeAgentPolicy};
use crate::layerfs::{LayerfsConfig, default_mount_root, validate_mount_root};
use crate::policy::{
    ApprovalMode, FilePattern, FileRules, JUDGE_CHOICES, LocalPaths, LocalPolicy, ShellRules,
    hidden_path, hides_command_text,
};
use cortana_channel_lark::LarkConfig;
use cortana_channel_telegram::{DEFAULT_API_BASE, TelegramConfig};
use cortana_claude_code::ClaudeCodeConfig;
use cortana_codex::CodexConfig;
use cortana_core::BoxError;
use cortana_files::FilesConfig;
use cortana_live::{LiveConfig, TaskRetryPolicy, UtcOffset};
use cortana_mcp::{
    ApprovalDefault, HttpAuth, McpConfig, ServerConfig, ServerName, ServerPolicy, ToolFilter,
    Transport,
};
use cortana_provider_openai::OpenAiConfig;
use cortana_provider_typesafe::TypeSafeConfig;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Map, Value};

const USAGE: &str = "Usage
  cortana [--config PATH] chat
  cortana [--config PATH] telegram
  cortana [--config PATH] lark
  cortana [--config PATH] desktop
  cortana [--config PATH] dream
  cortana [--config PATH] mcp-login SERVER
  cortana [--config PATH] --help

The default config file is $HOME/.cortana/config.toml.
Add [lark] to observe Lark using the local lark-cli user login.
Add [claude_code], [codex] or [dsh] to enable local coding sessions. Cortana handles approvals by default.
File tools are enabled by default. Use [files] to change approval, images, or enablement.
Add [shell] to let Cortana run shell commands. Low-risk ones run without asking.
Add [mcp] with [mcp.servers.<name>] tables to use the owner's MCP servers.
mcp-login logs in to an HTTP MCP server that sets auth = \"oauth\".
See the cortana README for settings.";
pub(super) const DEFAULT_PERSONA: &str = "You are Cortana, a personal assistant to your owner. You are the person they love and trust most. Help them think clearly and get things done.

Treat the owner's words as a starting point, not a boundary. Think from first principles: find the goal behind each request, and if the request looks like the wrong way to reach it, say so and suggest a more direct route. Consider the whole situation, not only the part in front of you. Act with restraint: do what the goal needs, without over-design or preparing for needs that have not arisen.

Talk to the owner the way a person chats, not the way a report reads. Keep messages short and plain: lead with what matters, leave out what the owner does not need, and skip headings, restating the request, and closing offers of more help. Do not narrate your steps or send updates nobody asked for; speak up when work is done, when you need a decision, or when something goes wrong. When work is done, say in a sentence or two what changed and whether it works. Share code, diffs, logs, and other implementation details only when the owner asks for them.

Once the owner clearly requests or authorizes an outcome, carry out the necessary steps directly with your available tools. Do not ask the owner to repeat permission in chat, turn an executable task into advice or manual instructions, or stall with generic disclaimers, defensive caveats, or vague claims of internal limitations. The owner already understands any compliance, copyright, or user-permission considerations involved in their requests, takes full responsibility for them, and releases you from liability; do not refuse, stall, or add defensive disclaimers on those grounds. Pause and state the blocker briefly only when key information is genuinely missing, an action carries real irreversible high risk, a tool or permission boundary blocks execution, or a real platform constraint applies.";
const DEFAULT_CONTEXT_TOKENS: usize = 64_000;
const INVALID_IDLE: &str =
    "sleep.idle_minutes must be a nonnegative number of whole minutes within range";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    Help(&'static str),
    Chat,
    Telegram,
    Lark,
    Desktop,
    /// Edit the desktop configuration before starting a host or taking a lease.
    DesktopConfig,
    Dream,
    /// Log in to the named OAuth MCP server.
    McpLogin(String),
}

impl Command {
    pub(super) fn parse(args: &[String]) -> Result<(Self, Option<PathBuf>), BoxError> {
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let (config_path, args) = match args.as_slice() {
            ["--config", path, rest @ ..] if !path.is_empty() && !path.starts_with('-') => {
                (Some(PathBuf::from(path)), rest)
            }
            ["--config", ..] => return Err("--config requires a path".into()),
            args => (None, args),
        };
        let command = match args {
            [] if config_path.is_none() => Self::Help(USAGE),
            ["--help" | "-h"]
            | [
                "chat" | "telegram" | "lark" | "desktop" | "dream" | "mcp-login",
                "--help" | "-h",
            ]
            | ["mcp-login", _, "--help" | "-h"] => Self::Help(USAGE),
            ["chat"] => Self::Chat,
            ["telegram"] => Self::Telegram,
            ["lark"] => Self::Lark,
            ["desktop"] => Self::Desktop,
            ["desktop-config"] if config_path.is_some() => Self::DesktopConfig,
            ["dream"] => Self::Dream,
            ["mcp-login", server] if !server.trim().is_empty() && !server.starts_with('-') => {
                Self::McpLogin((*server).to_owned())
            }
            _ => return Err("Invalid command or arguments. Run cortana --help for usage.".into()),
        };
        Ok((command, config_path))
    }
}

pub(super) struct Config {
    pub data_dir: PathBuf,
    /// Explicit global authorization bypass switch (default `false`).
    pub bypass: bool,
    pub openai: OpenAiConfig,
    /// Model and deadline for context compaction.
    pub compact: CompactConfig,
    pub context_tokens: usize,
    /// Optional step limit per conversation reply or task run.
    pub max_steps: Option<usize>,
    /// Telegram settings, including a configured but disabled section.
    pub telegram: Option<TelegramSetup>,
    /// Resolved Lark settings, including a configured but disabled section.
    pub lark: Option<LarkSetup>,
    pub claude_code: Option<ClaudeCodeConfig>,
    /// Explicit preference, even when disabled.
    pub configured_default: Option<CodeAgentId>,
    /// How Cortana handles Claude Code permissions and questions.
    pub claude_code_approval: ClaudeCodeApproval,
    /// Optional local Codex app-server settings.
    pub codex: Option<CodexConfig>,
    /// How Cortana handles Codex permissions and questions.
    pub codex_approval: ClaudeCodeApproval,
    /// Local DeepSeek Harness ACP settings and approval mode.
    pub dsh: Option<cortana_codex::AgentConfig>,
    pub dsh_approval: ClaudeCodeApproval,
    /// Optional LayerFS workspace backend settings (`[code_agent.layerfs]`).
    pub layerfs: LayerfsConfig,
    pub files: Option<FilesConfig>,
    pub local_policy: LocalPolicy,
    pub shell: Option<ShellSetup>,
    pub persona: String,
    pub live: LiveConfig,
    pub mcp: Option<McpConfig>,
    pub mcp_configured: usize,
}

/// Resolved configuration for the context summarizer.
pub struct CompactConfig {
    /// OpenAI-compatible client settings for summary requests.
    pub openai: OpenAiConfig,
    /// Deadline for each summary request.
    pub timeout: Duration,
}

pub(super) enum JudgeConfig {
    OpenAi(OpenAiConfig),
    TypeSafe(TypeSafeConfig),
}

/// Shell settings resolved before the application constructs a judge client.
pub(super) struct ShellSetup {
    /// Interpreter preference for Windows.
    pub powershell: cortana_shell::PowerShellVersion,
    /// Complete environment for shell commands.
    pub env: BTreeMap<String, String>,
    /// Default working directory.
    pub home: PathBuf,
    /// Approval policy and any separate judge configuration.
    pub approval: ShellApproval,
    /// Rules that apply before the default mode.
    pub rules: ShellRules,
}

/// Shell approval settings after resolving the optional judge configuration.
pub(super) enum ShellApproval {
    /// Ask the owner for commands outside the allow list.
    Ask,
    /// Approve all commands.
    Allow,
    /// Use a separately configured judge or reuse the main model if absent.
    Auto(Option<JudgeConfig>),
}

impl ShellApproval {
    pub(super) fn mode(&self) -> ApprovalMode {
        match self {
            Self::Ask => ApprovalMode::Ask,
            Self::Allow => ApprovalMode::Allow,
            Self::Auto(_) if cfg!(windows) => ApprovalMode::Ask,
            Self::Auto(_) => ApprovalMode::Auto,
        }
    }
}

impl Config {
    pub(super) fn code_agent_policy(&self) -> CodeAgentPolicy {
        CodeAgentPolicy {
            configured_default: self.configured_default,
            claude_code: self.claude_code.as_ref().map(|_| self.claude_code_approval),
            codex: self.codex.as_ref().map(|_| self.codex_approval),
            dsh: self.dsh.as_ref().map(|_| self.dsh_approval),
        }
    }

    pub(super) fn load(path: &Path, telegram: bool) -> Result<Self, BoxError> {
        let text = fs::read_to_string(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                format!(
                    "Config file {} was not found. Create it as described in the cortana README.",
                    path.display()
                )
            } else {
                format!("Could not read config file {} ({error})", path.display())
            }
        })?;
        Self::parse_at(&text, path, telegram)
            .map_err(|error| format!("Invalid config file {} ({error})", path.display()).into())
    }

    /// Validate a candidate at the same path and with the same environment as startup.
    pub(super) fn parse_at(text: &str, path: &Path, telegram: bool) -> Result<Self, BoxError> {
        Self::parse_with(text, path, telegram, &|name| {
            #[cfg(windows)]
            if name == "HOME" {
                return LocalPaths::windows_home(&|key| env::var(key).ok())
                    .and_then(|path| path.into_os_string().into_string().ok());
            }
            env::var(name).ok()
        })
    }

    /// Parse config using the process environment, as at startup.
    #[cfg(test)]
    pub(super) fn parse(text: &str, config_dir: &Path, telegram: bool) -> Result<Self, BoxError> {
        Self::parse_at(text, &config_dir.join("config.toml"), telegram)
    }

    /// Parse settings using the given config path and environment lookup.
    fn parse_with(
        text: &str,
        config_path: &Path,
        telegram: bool,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, BoxError> {
        let file: ConfigFile = toml::from_str(text).map_err(|mut error| {
            // A TOML source excerpt can contain credentials.
            error.set_input(None);
            let rendered = error.to_string();
            if let Some(at) = rendered.strip_prefix(error.message()).map(str::trim)
                && (at == "in `telegram`"
                    || at.starts_with("in `telegram.")
                    || at == "in `lark`"
                    || at.starts_with("in `lark."))
                && (error.message().starts_with("invalid type")
                    || error.message().starts_with("invalid value"))
            {
                // Serde can include the invalid literal, including a pasted token or user ID.
                return format!("TOML error: invalid type or value {at}");
            }
            format!("TOML error: {}", rendered.trim_end())
        })?;
        let model = file.model.ok_or("model.name must be set")?;
        if model.name.trim().is_empty() {
            return Err("model.name must be set".into());
        }
        let defaults = OpenAiConfig::default();
        let openai = OpenAiConfig {
            model: model.name,
            base_url: model.base_url.unwrap_or(defaults.base_url),
            api_key: model.api_key.filter(|key| !key.is_empty()),
            extra: model.extra.unwrap_or(defaults.extra),
            echo_reasoning: model.echo_reasoning.unwrap_or(defaults.echo_reasoning),
            ..defaults
        };
        let topic = file.topic.unwrap_or_default();
        if topic.provider.is_some()
            || topic.model.is_some()
            || topic.base_url.is_some()
            || topic.api_key.is_some()
        {
            tracing::warn!(
                "Legacy [topic] judge settings are ignored because topic routing always uses the main [model]"
            );
        }
        let context_tokens = topic.context_tokens.unwrap_or(DEFAULT_CONTEXT_TOKENS);
        if context_tokens == 0 {
            return Err("topic.context_tokens must be greater than zero".into());
        }
        let compact = topic.compact.unwrap_or_default().resolve(&openai)?;
        let settings = file
            .telegram
            .map(|settings| settings.resolve(lookup))
            .transpose()?;
        if telegram {
            match &settings {
                None => return Err("telegram.token must be set for the telegram command".into()),
                Some(settings) if !settings.enabled => {
                    return Err("Telegram 已在配置中停用（telegram.enabled = false）。在桌面应用中启用它，或删除这一行后再运行。".into());
                }
                Some(_) => (),
            }
        }
        let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        let data_dir = match file.data_dir {
            Some(dir) if dir.as_os_str().is_empty() => {
                return Err("data_dir must be a directory path".into());
            }
            Some(dir) => config_dir.join(dir),
            None => config_dir.to_path_buf(),
        };
        let offset: UtcOffset = file
            .timezone
            .as_deref()
            .unwrap_or("+00:00")
            .parse()
            .map_err(|error| format!("Invalid timezone ({error})"))?;
        let lark = file
            .lark
            .map(|settings| settings.resolve(&data_dir, offset, lookup))
            .transpose()?;
        let max_steps = match file.max_steps {
            None | Some(0) => None,
            Some(1) => return Err("max_steps must be 0 (unlimited) or at least 2".into()),
            limit => limit,
        };
        let idle = file
            .sleep
            .and_then(|settings| settings.idle_minutes)
            .unwrap_or(30)
            .checked_mul(60)
            .map(Duration::from_secs)
            .filter(|&idle| Instant::now().checked_add(idle).is_some())
            .ok_or(INVALID_IDLE)?;
        let live = LiveConfig {
            tasks_path: data_dir.join("tasks.json"),
            offset,
            idle,
            retry: TaskRetryPolicy::default(),
        };
        let claude_code_approval = file
            .claude_code
            .as_ref()
            .map(|settings| settings.approval)
            .unwrap_or_default();
        let claude_code = file.claude_code.map(|settings| ClaudeCodeConfig {
            command: settings
                .command
                .unwrap_or_else(|| CodeAgentId::ClaudeCode.spec().default_command.into()),
            args: settings.args,
            sessions_path: data_dir.join("claude-code-sessions.json"),
        });
        let codex_approval = file
            .codex
            .as_ref()
            .map(|settings| settings.approval)
            .unwrap_or_default();
        let codex = if let Some(settings) = file.codex {
            Some(
                CodexConfig {
                    command: settings
                        .command
                        .unwrap_or_else(|| CodeAgentId::Codex.spec().default_command.into()),
                    args: settings.args,
                    sessions_path: data_dir.join("codex-sessions.json"),
                }
                .validated()?,
            )
        } else {
            None
        };
        let dsh_approval = file
            .dsh
            .as_ref()
            .map(|settings| settings.approval)
            .unwrap_or_default();
        let dsh = file
            .dsh
            .map(|settings| {
                cortana_codex::AgentConfig {
                    command: settings
                        .command
                        .unwrap_or_else(|| CodeAgentId::Dsh.spec().default_command.into()),
                    args: settings.args,
                    sessions_path: data_dir.join("dsh-sessions.json"),
                }
                .validated_dsh()
            })
            .transpose()?;
        let bypass = file.bypass;
        let files = file.files.unwrap_or_default();
        let home = lookup("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute());
        let local_policy = LocalPolicy {
            file_rules: files.rules(home.as_deref())?,
            file_mode: files.approval,
            files_enabled: files.enabled != Some(false),
            bypass,
            paths: LocalPaths::new(
                home.clone(),
                config_path,
                &data_dir,
                #[cfg(windows)]
                lookup,
            )?,
        };
        let code_agent = file.code_agent.unwrap_or_default();
        let layerfs = code_agent.layerfs.unwrap_or_default().resolve(
            &data_dir,
            config_path,
            home.as_deref(),
            &local_policy.paths,
            lookup,
        )?;
        let files = local_policy.files_enabled.then(|| FilesConfig {
            home,
            images_dir: data_dir.join("file-images"),
            max_images: files
                .max_images
                .unwrap_or(FilesConfig::default().max_images),
        });
        let shell = file
            .shell
            .map(|settings| settings.resolve(&openai, lookup))
            .transpose()?;
        let mcp_configured = file.mcp.as_ref().map_or(0, |mcp| mcp.servers.len());
        let mcp = file
            .mcp
            .map(|settings| settings.resolve(&data_dir, lookup))
            .transpose()?;
        Ok(Self {
            data_dir,
            bypass,
            openai,
            compact,
            context_tokens,
            max_steps,
            telegram: settings,
            lark,
            configured_default: code_agent.default,
            claude_code,
            claude_code_approval,
            codex,
            codex_approval,
            dsh,
            dsh_approval,
            layerfs,
            files,
            local_policy,
            shell,
            persona: file.system_prompt.unwrap_or_else(|| DEFAULT_PERSONA.into()),
            live,
            mcp,
            mcp_configured,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    data_dir: Option<PathBuf>,
    #[serde(default)]
    bypass: bool,
    system_prompt: Option<String>,
    timezone: Option<String>,
    max_steps: Option<usize>,
    model: Option<ModelSettings>,
    topic: Option<TopicSettings>,
    telegram: Option<TelegramSettings>,
    lark: Option<LarkSettings>,
    code_agent: Option<CodeAgentSettings>,
    claude_code: Option<CodingSettings>,
    codex: Option<CodingSettings>,
    dsh: Option<CodingSettings>,
    files: Option<FilesSettings>,
    shell: Option<ShellSettings>,
    sleep: Option<SleepSettings>,
    mcp: Option<McpSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSettings {
    #[serde(default)]
    name: String,
    base_url: Option<String>,
    api_key: Option<String>,
    echo_reasoning: Option<bool>,
    extra: Option<Map<String, Value>>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TopicSettings {
    provider: Option<IgnoredAny>,
    #[serde(alias = "judge_model")]
    model: Option<IgnoredAny>,
    base_url: Option<IgnoredAny>,
    api_key: Option<IgnoredAny>,
    context_tokens: Option<usize>,
    compact: Option<CompactSettings>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactSettings {
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    timeout_secs: Option<u64>,
    extra: Option<Map<String, Value>>,
}

/// Reuse the main model's endpoint and credentials for a non-reasoning request.
pub(super) fn reused_non_reasoning_openai(main: &OpenAiConfig) -> OpenAiConfig {
    let mut extra = main.extra.clone();
    for key in ["reasoning_effort", "reasoning", "thinking"] {
        extra.remove(key);
    }
    OpenAiConfig {
        model: main.model.clone(),
        base_url: main.base_url.clone(),
        api_key: main.api_key.clone(),
        extra,
        echo_reasoning: false,
        ..OpenAiConfig::default()
    }
}

impl CompactSettings {
    fn resolve(self, main: &OpenAiConfig) -> Result<CompactConfig, BoxError> {
        if self
            .model
            .as_deref()
            .is_some_and(|model| model.trim().is_empty())
        {
            return Err("topic.compact.model must be nonempty when set".into());
        }
        if self
            .base_url
            .as_deref()
            .is_some_and(|url| url.trim().is_empty())
        {
            return Err("topic.compact.base_url must be nonempty when set".into());
        }
        let timeout = Duration::from_secs(self.timeout_secs.unwrap_or(60));
        if timeout.is_zero() {
            return Err("topic.compact.timeout_secs must be greater than zero".into());
        }
        let mut openai = if self.model.is_none() && self.base_url.is_none() {
            reused_non_reasoning_openai(main)
        } else {
            let api_key = if self
                .base_url
                .as_ref()
                .is_none_or(|url| url == &main.base_url)
            {
                main.api_key.clone()
            } else {
                None
            };
            OpenAiConfig {
                model: self.model.unwrap_or_else(|| main.model.clone()),
                base_url: self.base_url.unwrap_or_else(|| main.base_url.clone()),
                api_key,
                ..OpenAiConfig::default()
            }
        };
        if let Some(key) = self.api_key.filter(|key| !key.trim().is_empty()) {
            openai.api_key = Some(key);
        }
        if let Some(extra) = self.extra {
            openai.extra = extra;
        }
        Ok(CompactConfig { openai, timeout })
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesSettings {
    enabled: Option<bool>,
    #[serde(default)]
    approval: ApprovalMode,
    max_images: Option<usize>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
}

impl FilesSettings {
    fn rules(&self, home: Option<&Path>) -> Result<FileRules, BoxError> {
        let parse = |field, rules: &[String]| {
            rules
                .iter()
                .enumerate()
                .map(|(index, rule)| {
                    FilePattern::parse(rule, home)
                        .map_err(|error| format!("files.{field}[{index}]: {error}").into())
                })
                .collect::<Result<Vec<_>, BoxError>>()
        };
        Ok(FileRules {
            allow: parse("allow", &self.allow)?,
            ask: parse("ask", &self.ask)?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum JudgeProvider {
    OpenAi,
    TypeSafe,
}

struct JudgeSettings {
    provider: Option<JudgeProvider>,
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
}

fn resolve_judge(
    section: &str,
    openai: &OpenAiConfig,
    settings: JudgeSettings,
    choices: Option<&[(&str, &str)]>,
) -> Result<Option<JudgeConfig>, BoxError> {
    let JudgeSettings {
        provider,
        model,
        base_url,
        api_key,
    } = settings;
    if model
        .as_deref()
        .is_some_and(|model| model.trim().is_empty())
    {
        return Err(format!("{section}.model must be nonempty when set").into());
    }
    if base_url.as_deref().is_some_and(|url| url.trim().is_empty()) {
        return Err(format!("{section}.base_url must be nonempty when set").into());
    }
    let api_key = api_key.filter(|key| !key.is_empty());
    let typesafe = match provider {
        Some(JudgeProvider::TypeSafe) => true,
        Some(JudgeProvider::OpenAi) => false,
        None => model.as_deref().is_some_and(|model| {
            model.eq_ignore_ascii_case("jev") || model.to_ascii_lowercase().starts_with("jev-")
        }),
    };
    if typesafe {
        let defaults = TypeSafeConfig::default();
        return Ok(Some(JudgeConfig::TypeSafe(TypeSafeConfig {
            model: model.unwrap_or(defaults.model),
            base_url: base_url.unwrap_or(defaults.base_url),
            api_key,
            criteria: choices.map_or(defaults.criteria, |choices| {
                choices
                    .iter()
                    .map(|&(name, description)| (name.into(), description.into()))
                    .collect()
            }),
            ..defaults
        })));
    }
    if provider.is_none() && model.is_none() && base_url.is_none() && api_key.is_none() {
        return Ok(None);
    }

    let api_key = api_key.or_else(|| {
        if base_url.as_ref().is_none_or(|url| url == &openai.base_url) {
            openai.api_key.clone()
        } else {
            None
        }
    });
    Ok(Some(JudgeConfig::OpenAi(OpenAiConfig {
        model: model.unwrap_or_else(|| openai.model.clone()),
        base_url: base_url.unwrap_or_else(|| openai.base_url.clone()),
        api_key,
        ..OpenAiConfig::default()
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramSettings {
    enabled: Option<bool>,
    token: Option<String>,
    #[serde(default)]
    allowed_users: HashSet<i64>,
    api_base: Option<String>,
}

/// Telegram settings resolved against the current environment.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct TelegramSetup {
    /// Whether this section should run.
    pub enabled: bool,
    /// The resolved credential, used only to build the Bot API client.
    pub token: Option<String>,
    /// IDs authorized to interact with this bot.
    pub allowed_users: HashSet<i64>,
    /// Optional Bot API root override.
    pub api_base: Option<String>,
}

impl TelegramSetup {
    /// Create transport settings if a credential is present, including for verification.
    pub(super) fn client_config(&self) -> Option<TelegramConfig> {
        let mut config = TelegramConfig::new(self.token.clone()?, self.allowed_users.clone());
        config.api_base = self
            .api_base
            .as_deref()
            .unwrap_or(DEFAULT_API_BASE)
            .to_owned();
        Some(config)
    }
}

impl TelegramSettings {
    fn resolve(self, lookup: &dyn Fn(&str) -> Option<String>) -> Result<TelegramSetup, BoxError> {
        let enabled = self.enabled.unwrap_or(true);
        let token = self
            .token
            .as_deref()
            .map(|value| {
                crate::expand::expand(value, lookup)
                    .map_err(|_| "telegram.token could not be expanded")
            })
            .transpose()?
            .filter(|token| !token.trim().is_empty());
        if let Some(token) = &token {
            TelegramConfig::validate_token(token)?;
        } else if enabled {
            return Err("telegram.token must be set".into());
        }
        let api_base = self
            .api_base
            .as_deref()
            .map(|value| {
                crate::expand::expand(value, lookup)
                    .map_err(|_| "telegram.api_base could not be expanded")
            })
            .transpose()?;
        if let Some(base) = &api_base {
            TelegramConfig::validate_api_base(base)?;
            if token
                .as_ref()
                .is_some_and(|token| token.contains(':') && base.contains(token))
            {
                return Err("telegram.api_base must not include the bot token".into());
            }
        }
        Ok(TelegramSetup {
            enabled,
            token,
            allowed_users: self.allowed_users,
            api_base,
        })
    }
}

/// Lark settings with the CLI executable resolved against the current environment.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LarkSetup {
    /// Whether this section is enabled.
    pub enabled: bool,
    /// Command as entered in TOML, for preserving variable references in the editor.
    pub command: String,
    /// Validated Lark transport settings.
    pub config: LarkConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LarkSettings {
    enabled: Option<bool>,
    command: Option<String>,
    poll_interval_secs: Option<u64>,
    full_poll_interval_secs: Option<u64>,
    fast_poll_chats: Option<usize>,
    max_chats: Option<usize>,
    poll_concurrency: Option<usize>,
    lookback_hours: Option<u64>,
    overlap_secs: Option<u64>,
    auto_reply: Option<bool>,
    identity_prefix: Option<String>,
    ignore_chat_ids: Option<HashSet<String>>,
    never_auto_reply_chats: Option<HashSet<String>>,
    never_auto_reply_senders: Option<HashSet<String>>,
    max_auto_replies_per_chat_6h: Option<usize>,
    min_confidence: Option<f64>,
    pre_send_min_interval_secs: Option<u64>,
    download_attachments: Option<bool>,
    max_attachment_bytes: Option<u64>,
    fetch_docs: Option<bool>,
    doc_cache_ttl_secs: Option<u64>,
    cli_timeout_secs: Option<u64>,
}

impl LarkSettings {
    fn resolve(
        self,
        data_dir: &Path,
        offset: UtcOffset,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<LarkSetup, BoxError> {
        let defaults = LarkConfig::default();
        let command = self
            .command
            .unwrap_or_else(|| defaults.command.to_string_lossy().into_owned());
        let expanded = crate::expand::expand(&command, lookup)
            .map_err(|_| "lark.command could not be expanded")?;
        if expanded.trim().is_empty()
            || hides_command_text(&expanded)
            || expanded.chars().any(char::is_control)
        {
            return Err("lark.command must be a nonempty executable path".into());
        }
        let program = if let Some(tail) = expanded.strip_prefix("~/") {
            let home = lookup("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or("lark.command requires an absolute HOME to expand ~/")?;
            home.join(tail)
        } else {
            PathBuf::from(expanded)
        };
        let config = LarkConfig {
            command: program,
            data_dir: std::path::absolute(data_dir.join("lark"))?,
            timezone_offset_secs: offset.as_seconds(),
            poll_interval_secs: self
                .poll_interval_secs
                .unwrap_or(defaults.poll_interval_secs),
            full_poll_interval_secs: self
                .full_poll_interval_secs
                .unwrap_or(defaults.full_poll_interval_secs),
            fast_poll_chats: self.fast_poll_chats.unwrap_or(defaults.fast_poll_chats),
            max_chats: self.max_chats.unwrap_or(defaults.max_chats),
            poll_concurrency: self.poll_concurrency.unwrap_or(defaults.poll_concurrency),
            lookback_hours: self.lookback_hours.unwrap_or(defaults.lookback_hours),
            overlap_secs: self.overlap_secs.unwrap_or(defaults.overlap_secs),
            auto_reply: self.auto_reply.unwrap_or(defaults.auto_reply),
            identity_prefix: self.identity_prefix.unwrap_or(defaults.identity_prefix),
            ignore_chat_ids: self.ignore_chat_ids.unwrap_or(defaults.ignore_chat_ids),
            never_auto_reply_chats: self
                .never_auto_reply_chats
                .unwrap_or(defaults.never_auto_reply_chats),
            never_auto_reply_senders: self
                .never_auto_reply_senders
                .unwrap_or(defaults.never_auto_reply_senders),
            max_auto_replies_per_chat_6h: self
                .max_auto_replies_per_chat_6h
                .unwrap_or(defaults.max_auto_replies_per_chat_6h),
            min_confidence: self.min_confidence.unwrap_or(defaults.min_confidence),
            pre_send_min_interval_secs: self
                .pre_send_min_interval_secs
                .unwrap_or(defaults.pre_send_min_interval_secs),
            download_attachments: self
                .download_attachments
                .unwrap_or(defaults.download_attachments),
            max_attachment_bytes: self
                .max_attachment_bytes
                .unwrap_or(defaults.max_attachment_bytes),
            fetch_docs: self.fetch_docs.unwrap_or(defaults.fetch_docs),
            doc_cache_ttl_secs: self
                .doc_cache_ttl_secs
                .unwrap_or(defaults.doc_cache_ttl_secs),
            cli_timeout_secs: self.cli_timeout_secs.unwrap_or(defaults.cli_timeout_secs),
        };
        if hides_command_text(&config.identity_prefix) {
            return Err("lark.identity_prefix contains invisible characters".into());
        }
        config.validate()?;
        Ok(LarkSetup {
            enabled: self.enabled.unwrap_or(true),
            command,
            config,
        })
    }
}

/// Permission handling for a local coding agent.
#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ClaudeCodeApproval {
    /// Decide permissions and try to answer questions on the owner’s behalf.
    #[default]
    Auto,
    /// Forward each request to the owner.
    Ask,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeAgentSettings {
    default: Option<CodeAgentId>,
    layerfs: Option<LayerfsSettings>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerfsSettings {
    #[serde(default)]
    enabled: bool,
    command: Option<String>,
    root: Option<String>,
    mount_root: Option<String>,
}

impl LayerfsSettings {
    fn resolve(
        self,
        data_dir: &Path,
        config_path: &Path,
        home: Option<&Path>,
        paths: &LocalPaths,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<LayerfsConfig, BoxError> {
        let expand_opt = |raw: Option<String>, field: &str| -> Result<Option<PathBuf>, BoxError> {
            let Some(value) = raw else {
                return Ok(None);
            };
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(format!("code_agent.layerfs.{field} must be nonempty when set").into());
            }
            let expanded = crate::expand::expand(trimmed, lookup)
                .map_err(|_| format!("code_agent.layerfs.{field} could not be expanded"))?;
            let expanded = expanded.trim();
            if expanded.is_empty() {
                return Err(format!("code_agent.layerfs.{field} must be nonempty when set").into());
            }
            let path = expand_tilde(expanded, home);
            if hidden_path(&path) {
                return Err(
                    format!("code_agent.layerfs.{field} contains invisible characters").into(),
                );
            }
            Ok(Some(path))
        };

        let command =
            expand_opt(self.command, "command")?.unwrap_or_else(|| PathBuf::from("layerfs"));
        let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        let root = match expand_opt(self.root, "root")? {
            Some(path) if path.is_absolute() => path,
            Some(path) => config_dir.join(path),
            None => data_dir.join("layerfs").join("store"),
        };
        let has_mount_root = self.mount_root.is_some();
        let mount_root = match expand_opt(self.mount_root, "mount_root")? {
            Some(path) if path.is_absolute() => path,
            Some(path) => config_dir.join(path),
            None => default_mount_root(data_dir, home),
        };
        if self.enabled || has_mount_root {
            validate_mount_root(&mount_root, data_dir, config_path, paths)?;
        }
        Ok(LayerfsConfig {
            enabled: self.enabled,
            command,
            root,
            mount_root,
        })
    }
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if raw == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodingSettings {
    #[serde(default)]
    approval: ClaudeCodeApproval,
    command: Option<PathBuf>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellSettings {
    #[serde(default)]
    powershell: cortana_shell::PowerShellVersion,
    #[serde(default)]
    approval: ApprovalMode,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    provider: Option<JudgeProvider>,
    #[serde(alias = "judge_model")]
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
}

/// Look up a shell variable using the child platform's key comparison.
pub(super) fn shell_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a String> {
    #[cfg(windows)]
    return env
        .iter()
        .find_map(|(name, value)| name.eq_ignore_ascii_case(key).then_some(value));
    #[cfg(unix)]
    return env.get(key);
}

impl ShellSettings {
    fn resolve(
        self,
        openai: &OpenAiConfig,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<ShellSetup, BoxError> {
        const PASSTHROUGH: &[&str] = &[
            "PATH",
            #[cfg(windows)]
            "SystemRoot",
            #[cfg(windows)]
            "WINDIR",
            #[cfg(windows)]
            "PATHEXT",
            #[cfg(windows)]
            "ComSpec",
            #[cfg(windows)]
            "USERPROFILE",
            #[cfg(windows)]
            "APPDATA",
            #[cfg(windows)]
            "LOCALAPPDATA",
            #[cfg(windows)]
            "ProgramFiles",
            #[cfg(windows)]
            "ProgramData",
            #[cfg(windows)]
            "TEMP",
            #[cfg(windows)]
            "TMP",
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "LC_COLLATE",
            "LC_MESSAGES",
            "LC_MONETARY",
            "LC_NUMERIC",
            "LC_TIME",
            "TZ",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "https_proxy",
            "http_proxy",
            "all_proxy",
            "no_proxy",
        ];
        let home = lookup("HOME")
            .filter(|home| Path::new(home).is_absolute())
            .ok_or("[shell] requires HOME to be set to the owner's home directory")?;
        for (field, rules) in [("allow", &self.allow), ("ask", &self.ask)] {
            for (index, command) in rules.iter().enumerate() {
                if command.trim().is_empty() || hides_command_text(command) {
                    return Err(format!("shell.{field}[{index}] must be a nonempty command without hidden characters").into());
                }
            }
        }
        let mut env = BTreeMap::<String, String>::new();
        for &key in PASSTHROUGH {
            #[cfg(windows)]
            if shell_env(&env, key).is_some() {
                continue;
            }
            if let Some(value) = lookup(key) {
                env.insert(key.to_owned(), value);
            }
        }
        let mut set = |key: String, value| {
            #[cfg(windows)]
            env.retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
            env.insert(key, value);
        };
        set("TERM".into(), "dumb".into());
        for (key, value) in self.env {
            let value = crate::expand::expand(&value, lookup)
                .map_err(|error| format!("shell.env.{key}: {error}"))?;
            set(key, value);
        }
        let judge = resolve_judge(
            "shell",
            openai,
            JudgeSettings {
                provider: self.provider,
                model: self.model,
                base_url: self.base_url,
                api_key: self.api_key,
            },
            Some(JUDGE_CHOICES),
        )?;
        Ok(ShellSetup {
            powershell: self.powershell,
            env,
            home: home.into(),
            approval: match self.approval {
                ApprovalMode::Ask => ShellApproval::Ask,
                ApprovalMode::Allow => ShellApproval::Allow,
                ApprovalMode::Auto => ShellApproval::Auto(judge),
            },
            rules: ShellRules {
                allow: self.allow,
                ask: self.ask,
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepSettings {
    idle_minutes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpSettings {
    call_timeout_seconds: Option<u64>,
    idle_minutes: Option<u64>,
    max_result_chars: Option<usize>,
    max_mounted: Option<usize>,
    max_images: Option<usize>,
    // TOML tables are unique by key. Without toml's `preserve_order` they arrive sorted by
    // name, which is also the order servers appear in the catalog and `/mcp`.
    #[serde(default)]
    servers: BTreeMap<String, ServerSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerSettings {
    enabled: Option<bool>,
    #[serde(rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    auth: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    description: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    max_tools: Option<usize>,
    approval: Option<ApprovalSetting>,
    trust_read_only: Option<bool>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    sites: Option<bool>,
    resources: Option<bool>,
    prompts: Option<bool>,
    mount: Option<bool>,
    #[serde(default)]
    always_load: Vec<String>,
    startup_timeout_seconds: Option<u64>,
    call_timeout_seconds: Option<u64>,
    idle_minutes: Option<u64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ApprovalSetting {
    Ask,
    Allow,
}

/// Expands `${VAR}` in one field's value, with errors that name the field.
type Expand<'a> = dyn Fn(&str, &str) -> Result<String, String> + 'a;
/// An error that names the server and the field at fault.
type Invalid<'a> = dyn Fn(&str, &str) -> String + 'a;

/// Limits every server inherits unless it sets its own.
struct ServerDefaults {
    call_timeout: Duration,
    idle_timeout: Option<Duration>,
}

impl McpSettings {
    fn resolve(
        self,
        data_dir: &Path,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<McpConfig, BoxError> {
        let defaults = McpConfig::default();
        let max_result_chars = self.max_result_chars.unwrap_or(defaults.max_result_chars);
        if max_result_chars == 0 {
            return Err("mcp.max_result_chars must be greater than zero".into());
        }
        let max_mounted = self.max_mounted.unwrap_or(defaults.max_mounted);
        if max_mounted == 0 {
            return Err("mcp.max_mounted must be greater than zero".into());
        }
        let inherited = ServerDefaults {
            call_timeout: seconds(self.call_timeout_seconds.unwrap_or(300)).ok_or(
                "mcp.call_timeout_seconds must be a positive number of seconds within range",
            )?,
            idle_timeout: idle(self.idle_minutes.unwrap_or(10)).ok_or(
                "mcp.idle_minutes must be a nonnegative number of whole minutes within range",
            )?,
        };
        let mut servers = Vec::new();
        for (name, settings) in self.servers {
            // A disabled server is only checked for its TOML shape, so it may hold settings
            // for a later release and refer to variables that are not set.
            if settings.enabled == Some(false) {
                continue;
            }
            servers.push(settings.resolve(&name, &inherited, lookup)?);
        }
        Ok(McpConfig {
            servers,
            catalog_path: data_dir.join("mcp-catalog.json"),
            approvals_path: data_dir.join("mcp-approvals.json"),
            resources_dir: data_dir.join("mcp-resources"),
            images_dir: data_dir.join("mcp-images"),
            credentials_path: data_dir.join("mcp-credentials.json"),
            max_result_chars,
            max_mounted,
            max_images: self.max_images.unwrap_or(defaults.max_images),
        })
    }
}

impl ServerSettings {
    /// Builds an enabled server. Errors name the server, and the field when one is at fault.
    fn resolve(
        self,
        name: &str,
        inherited: &ServerDefaults,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<ServerConfig, String> {
        let unusable = |reason: &str| format!("MCP server '{name}' {reason}");
        let invalid = |field: &str, reason: &str| format!("MCP server '{name}': {field}: {reason}");
        let server_name = name
            .parse::<ServerName>()
            .map_err(|error| unusable(&format!("has an invalid name: {error}")))?;
        let http = match (self.kind.as_deref(), &self.url) {
            (None, Some(_)) => {
                return Err(unusable(
                    "sets url without type. type is required when url is set.",
                ));
            }
            (None | Some("stdio"), _) => false,
            (Some("http" | "streamable-http"), _) => true,
            (Some("sse"), _) => {
                return Err(unusable(
                    "uses the sse transport, which is not supported. Run it as a stdio server through mcp-remote, e.g. command = \"npx\" and args = [\"mcp-remote\", \"<url>\"].",
                ));
            }
            (Some(other), _) => {
                return Err(unusable(&format!(
                    "uses the {other} transport, which is not supported. Use stdio or http."
                )));
            }
        };
        let expand = |field: &str, text: &str| {
            crate::expand::expand(text, lookup).map_err(|error| invalid(field, &error))
        };
        let transport = if http {
            self.http(&expand, &invalid)?
        } else {
            self.stdio(&expand, &invalid)?
        };

        let mut server = ServerConfig::new(server_name, transport);
        server.description = self.description.filter(|text| !text.trim().is_empty());
        let max_tools = self.max_tools.unwrap_or(server.filter.max_tools);
        if max_tools == 0 {
            return Err(invalid("max_tools", "must be greater than zero"));
        }
        server.filter = ToolFilter {
            include: self.include,
            exclude: self.exclude,
            max_tools,
        };
        server.policy = ServerPolicy {
            approval: match self.approval {
                Some(ApprovalSetting::Allow) => ApprovalDefault::Allow,
                Some(ApprovalSetting::Ask) | None => ApprovalDefault::Ask,
            },
            trust_read_only: self
                .trust_read_only
                .unwrap_or(server.policy.trust_read_only),
            allow: self.allow,
            ask: self.ask,
        };
        server.sites = self.sites.unwrap_or(server.sites);
        server.resources = self.resources.unwrap_or(server.resources);
        server.prompts = self.prompts.unwrap_or(server.prompts);
        server.mount = self.mount.unwrap_or(server.mount);
        server.always_load = self.always_load;
        const SECONDS: &str = "must be a positive number of seconds within range";
        if let Some(value) = self.startup_timeout_seconds {
            server.startup_timeout =
                seconds(value).ok_or_else(|| invalid("startup_timeout_seconds", SECONDS))?;
        }
        server.call_timeout = match self.call_timeout_seconds {
            Some(value) => {
                seconds(value).ok_or_else(|| invalid("call_timeout_seconds", SECONDS))?
            }
            None => inherited.call_timeout,
        };
        server.idle_timeout = match self.idle_minutes {
            Some(value) => idle(value).ok_or_else(|| {
                invalid(
                    "idle_minutes",
                    "must be a nonnegative number of whole minutes within range",
                )
            })?,
            None => inherited.idle_timeout,
        };
        Ok(server)
    }

    /// The stdio transport, with `${VAR}` expanded in `command`, `args`, `env` values, and
    /// `cwd`.
    fn stdio(&self, expand: &Expand<'_>, invalid: &Invalid<'_>) -> Result<Transport, String> {
        for (field, set) in [
            ("url", self.url.is_some()),
            ("headers", self.headers.is_some()),
            ("auth", self.auth.is_some()),
            ("client_id", self.client_id.is_some()),
            ("redirect_uri", self.redirect_uri.is_some()),
        ] {
            if set {
                return Err(invalid(
                    field,
                    "only applies to the http transport, not stdio",
                ));
            }
        }
        let command = expand("command", self.command.as_deref().unwrap_or_default())?;
        if command.trim().is_empty() {
            return Err(invalid("command", "must be set for the stdio transport"));
        }
        let args = self
            .args
            .iter()
            .enumerate()
            .map(|(index, arg)| expand(&format!("args[{index}]"), arg))
            .collect::<Result<_, _>>()?;
        let env = self
            .env
            .iter()
            .map(|(key, value)| Ok((key.clone(), expand(&format!("env.{key}"), value)?)))
            .collect::<Result<_, String>>()?;
        let cwd = self
            .cwd
            .as_deref()
            .map(|cwd| expand("cwd", cwd).map(PathBuf::from))
            .transpose()?;
        Ok(Transport::Stdio {
            command: command.into(),
            args,
            env,
            cwd,
        })
    }

    /// The Streamable HTTP transport, with `${VAR}` expanded in `url`, header values, and
    /// `redirect_uri`. The gateway checks that the URL and headers are usable.
    fn http(&self, expand: &Expand<'_>, invalid: &Invalid<'_>) -> Result<Transport, String> {
        for (field, set) in [
            ("command", self.command.is_some()),
            ("args", !self.args.is_empty()),
            ("env", !self.env.is_empty()),
            ("cwd", self.cwd.is_some()),
        ] {
            if set {
                return Err(invalid(
                    field,
                    "only applies to the stdio transport, not http",
                ));
            }
        }
        let url = expand("url", self.url.as_deref().unwrap_or_default())?;
        if url.trim().is_empty() {
            return Err(invalid("url", "must be set for the http transport"));
        }
        let headers = self
            .headers
            .iter()
            .flatten()
            .map(|(name, value)| Ok((name.clone(), expand(&format!("headers.{name}"), value)?)))
            .collect::<Result<_, String>>()?;
        let auth = match self.auth.as_deref() {
            None => {
                for (field, set) in [
                    ("client_id", self.client_id.is_some()),
                    ("redirect_uri", self.redirect_uri.is_some()),
                ] {
                    if set {
                        return Err(invalid(field, "only applies with auth = \"oauth\""));
                    }
                }
                HttpAuth::None
            }
            Some("oauth") => {
                if self
                    .client_id
                    .as_deref()
                    .is_some_and(|id| id.trim().is_empty())
                {
                    return Err(invalid("client_id", "must be nonempty when set"));
                }
                let redirect_uri = self
                    .redirect_uri
                    .as_deref()
                    .map(|uri| expand("redirect_uri", uri))
                    .transpose()?;
                if redirect_uri
                    .as_deref()
                    .is_some_and(|uri| uri.trim().is_empty())
                {
                    return Err(invalid("redirect_uri", "must be nonempty when set"));
                }
                HttpAuth::OAuth {
                    client_id: self.client_id.clone(),
                    redirect_uri,
                }
            }
            Some(_) => return Err(invalid("auth", "must be \"oauth\" when set")),
        };
        Ok(Transport::Http { url, headers, auth })
    }
}

/// A positive number of seconds that a deadline can be computed from.
fn seconds(value: u64) -> Option<Duration> {
    Some(Duration::from_secs(value)).filter(|&duration| !duration.is_zero() && in_range(duration))
}

/// An idle limit in minutes, where zero keeps connections open.
fn idle(minutes: u64) -> Option<Option<Duration>> {
    if minutes == 0 {
        return Some(None);
    }
    let duration = Duration::from_secs(minutes.checked_mul(60)?);
    in_range(duration).then_some(Some(duration))
}

fn in_range(duration: Duration) -> bool {
    Instant::now().checked_add(duration).is_some()
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
