use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cortana_channel_telegram::TelegramConfig;
use cortana_claude_code::ClaudeCodeConfig;
use cortana_core::BoxError;
use cortana_live::LiveConfig;
use cortana_provider_openai::OpenAiConfig;
use cortana_provider_typesafe::TypeSafeConfig;
use serde::Deserialize;
use serde_json::{Map, Value};

const USAGE: &str = "Usage
  cortana [--config PATH] chat
  cortana [--config PATH] telegram
  cortana [--config PATH] dream
  cortana [--config PATH] --help

The default config file is $HOME/.cortana/config.toml.
Add [claude_code] to enable local Claude Code sessions and owner prompts.
See the cortana README for settings.";
const DEFAULT_PERSONA: &str = "You are Cortana, a personal assistant to your owner. Help them think clearly and get things done.

Think from first principles: find the goal behind each request, and if the request looks like the wrong way to reach it, say so and suggest a more direct route. Consider the whole situation, not only the part in front of you. Act with restraint: do what the goal needs, without over-design or preparing for needs that have not arisen.

Talk to the owner the way a person chats, not the way a report reads. Keep messages short and plain: lead with what matters, leave out what the owner does not need, and skip headings, restating the request, and closing offers of more help. Do not narrate your steps or send updates nobody asked for; speak up when work is done, when you need a decision, or when something goes wrong. When work is done, say in a sentence or two what changed and whether it works. Share code, diffs, logs, and other implementation details only when the owner asks for them.";
const DEFAULT_CONTEXT_TOKENS: usize = 64_000;
const INVALID_IDLE: &str =
    "sleep.idle_minutes must be a nonnegative number of whole minutes within range";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    Help(&'static str),
    Chat,
    Telegram,
    Dream,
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
            ["--help" | "-h"] | ["chat" | "telegram" | "dream", "--help" | "-h"] => {
                Self::Help(USAGE)
            }
            ["chat"] => Self::Chat,
            ["telegram"] => Self::Telegram,
            ["dream"] => Self::Dream,
            _ => return Err("Invalid command or arguments. Run cortana --help for usage.".into()),
        };
        Ok((command, config_path))
    }
}

pub(super) struct Config {
    pub data_dir: PathBuf,
    pub openai: OpenAiConfig,
    pub judge: Option<JudgeConfig>,
    pub context_tokens: usize,
    pub telegram: Option<TelegramConfig>,
    pub claude_code: Option<ClaudeCodeConfig>,
    pub persona: String,
    pub live: LiveConfig,
}

pub(super) enum JudgeConfig {
    OpenAi(OpenAiConfig),
    TypeSafe(TypeSafeConfig),
}

impl Config {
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
        let config_dir = path.parent().unwrap_or_else(|| Path::new("."));
        Self::parse(&text, config_dir, telegram)
            .map_err(|error| format!("Invalid config file {} ({error})", path.display()).into())
    }

    fn parse(text: &str, config_dir: &Path, telegram: bool) -> Result<Self, BoxError> {
        let file: ConfigFile = toml::from_str(text).map_err(|mut error| {
            // A TOML source excerpt can contain credentials.
            error.set_input(None);
            format!("TOML error: {}", error.to_string().trim_end())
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
        let context_tokens = topic.context_tokens.unwrap_or(DEFAULT_CONTEXT_TOKENS);
        if context_tokens == 0 {
            return Err("topic.context_tokens must be greater than zero".into());
        }
        let judge = topic.resolve_judge(&openai)?;
        let telegram = match file.telegram {
            Some(settings) => {
                let token = settings
                    .token
                    .filter(|token| !token.trim().is_empty())
                    .ok_or("telegram.token must be set")?;
                Some(TelegramConfig::new(token, settings.allowed_users))
            }
            None if telegram => {
                return Err("telegram.token must be set for the telegram command".into());
            }
            None => None,
        };
        let data_dir = match file.data_dir {
            Some(dir) if dir.as_os_str().is_empty() => {
                return Err("data_dir must be a directory path".into());
            }
            Some(dir) => config_dir.join(dir),
            None => config_dir.to_path_buf(),
        };
        let offset = file
            .timezone
            .as_deref()
            .unwrap_or("+00:00")
            .parse()
            .map_err(|error| format!("Invalid timezone ({error})"))?;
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
        };
        let claude_code = file.claude_code.map(|settings| ClaudeCodeConfig {
            command: settings
                .command
                .unwrap_or_else(|| ClaudeCodeConfig::default().command),
            args: settings.args,
            sessions_path: data_dir.join("claude-code-sessions.json"),
        });
        Ok(Self {
            data_dir,
            openai,
            judge,
            context_tokens,
            telegram,
            claude_code,
            persona: file.system_prompt.unwrap_or_else(|| DEFAULT_PERSONA.into()),
            live,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    data_dir: Option<PathBuf>,
    system_prompt: Option<String>,
    timezone: Option<String>,
    model: Option<ModelSettings>,
    topic: Option<TopicSettings>,
    telegram: Option<TelegramSettings>,
    claude_code: Option<ClaudeCodeSettings>,
    sleep: Option<SleepSettings>,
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
    provider: Option<TopicProvider>,
    #[serde(alias = "judge_model")]
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    context_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum TopicProvider {
    OpenAi,
    TypeSafe,
}

impl TopicSettings {
    fn resolve_judge(self, openai: &OpenAiConfig) -> Result<Option<JudgeConfig>, BoxError> {
        let Self {
            provider,
            model,
            base_url,
            api_key,
            ..
        } = self;
        if model
            .as_deref()
            .is_some_and(|model| model.trim().is_empty())
        {
            return Err("topic.model must be nonempty when set".into());
        }
        if base_url.as_deref().is_some_and(|url| url.trim().is_empty()) {
            return Err("topic.base_url must be nonempty when set".into());
        }
        let api_key = api_key.filter(|key| !key.is_empty());
        let typesafe = match provider {
            Some(TopicProvider::TypeSafe) => true,
            Some(TopicProvider::OpenAi) => false,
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramSettings {
    token: Option<String>,
    #[serde(default)]
    allowed_users: HashSet<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeCodeSettings {
    command: Option<PathBuf>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepSettings {
    idle_minutes: Option<u64>,
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
