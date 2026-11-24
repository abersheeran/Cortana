use super::*;
use serde_json::json;

const CONFIG_DIR: &str = "/tmp/cortana-config";
const MINIMAL: &str = "[model]\nname = 'example-model'\n";
const MODEL_WITH_ENDPOINT: &str = "
[model]
name = 'example-model'
base_url = 'http://localhost:8000/v1'
api_key = 'main-key'
";

fn parse(text: &str, telegram: bool) -> Result<Config, BoxError> {
    Config::parse(text, Path::new(CONFIG_DIR), telegram)
}

fn parse_error(text: &str, telegram: bool) -> String {
    parse(text, telegram)
        .err()
        .expect("invalid config should be rejected")
        .to_string()
}

#[test]
fn minimal_config_uses_defaults() {
    let config = parse(MINIMAL, false).unwrap();
    let defaults = OpenAiConfig::default();
    assert_eq!(config.data_dir, Path::new(CONFIG_DIR));
    assert_eq!(config.persona, DEFAULT_PERSONA);
    assert_eq!(config.live.idle, Duration::from_secs(30 * 60));
    assert_eq!(config.live.offset.to_string(), "+00:00");
    assert_eq!(
        config.live.tasks_path,
        Path::new(CONFIG_DIR).join("tasks.json")
    );
    assert_eq!(config.openai.model, "example-model");
    assert_eq!(config.openai.base_url, defaults.base_url);
    assert_eq!(config.openai.max_retries, defaults.max_retries);
    assert_eq!(config.openai.connect_timeout, defaults.connect_timeout);
    assert_eq!(config.openai.read_timeout, defaults.read_timeout);
    assert!(config.openai.api_key.is_none());
    assert!(config.openai.extra.is_empty());
    assert!(!config.openai.echo_reasoning);
    assert!(config.judge.is_none());
    assert_eq!(config.context_tokens, 64_000);
    assert!(config.telegram.is_none());
    assert!(config.claude_code.is_none());
}

#[test]
fn full_config_maps_all_fields() {
    let config = parse(
        r#"
data_dir = "agent-data"
timezone = "+08:00"
system_prompt = """
Custom persona.
Second line.
"""

[model]
name = "custom-model"
base_url = "http://localhost:8000/v1/"
api_key = "test-key"
echo_reasoning = true

[model.extra]
temperature = 0.3
stop = ["first", "second"]

[model.extra.stream_options]
include_usage = true

[topic]
judge_model = "fast-model"
context_tokens = 16000

[telegram]
token = "123:fake-key"
allowed_users = [14, 23, 14]

[sleep]
idle_minutes = 6
"#,
        true,
    )
    .unwrap();
    assert_eq!(config.data_dir, Path::new(CONFIG_DIR).join("agent-data"));
    assert_eq!(config.persona, "Custom persona.\nSecond line.\n");
    assert_eq!(config.openai.model, "custom-model");
    assert_eq!(config.openai.base_url, "http://localhost:8000/v1/");
    assert_eq!(config.openai.api_key.as_deref(), Some("test-key"));
    assert!(config.openai.echo_reasoning);
    assert_eq!(
        json!(config.openai.extra),
        json!({
            "temperature": 0.3,
            "stop": ["first", "second"],
            "stream_options": {"include_usage": true}
        })
    );
    let Some(JudgeConfig::OpenAi(judge)) = config.judge else {
        panic!("judge_model should configure an OpenAI judge");
    };
    assert_eq!(judge.model, "fast-model");
    assert_eq!(judge.base_url, config.openai.base_url);
    assert_eq!(judge.api_key, config.openai.api_key);
    assert!(judge.extra.is_empty());
    assert!(!judge.echo_reasoning);
    assert_eq!(config.context_tokens, 16_000);
    let telegram = config.telegram.unwrap();
    assert_eq!(telegram.token, "123:fake-key");
    assert_eq!(telegram.allowed_users, HashSet::from([14, 23]));
    assert_eq!(telegram.api_base, "https://api.telegram.org");
    assert_eq!(telegram.poll_timeout, Duration::from_secs(30));
    assert_eq!(config.live.idle, Duration::from_secs(6 * 60));
    assert_eq!(config.live.offset.to_string(), "+08:00");
    assert_eq!(config.live.tasks_path, config.data_dir.join("tasks.json"));
}

#[test]
fn data_dir_resolves_relative_to_config_dir() {
    for (dir, expected) in [
        (".", "/tmp/cortana-config"),
        ("nested/data", "/tmp/cortana-config/nested/data"),
        ("/tmp/agent-data", "/tmp/agent-data"),
    ] {
        let config = parse(&format!("data_dir = '{dir}'\n{MINIMAL}"), false).unwrap();
        assert_eq!(config.data_dir, Path::new(expected));
    }
    assert_eq!(
        parse_error(&format!("data_dir = ''\n{MINIMAL}"), false),
        "data_dir must be a directory path"
    );
}

#[test]
fn claude_code_section_enables_defaults_and_accepts_command_and_args() {
    let defaults = parse(&format!("{MINIMAL}[claude_code]"), false).unwrap();
    let code = defaults.claude_code.unwrap();
    assert_eq!(code.command, Path::new("claude"));
    assert!(code.args.is_empty());
    assert_eq!(
        code.sessions_path,
        defaults.data_dir.join("claude-code-sessions.json")
    );

    let configured = parse(&format!(
        "data_dir = 'custom'\n{MINIMAL}[claude_code]\ncommand = '/opt/bin/claude'\nargs = ['--model', 'haiku']"
    ), false).unwrap();
    let code = configured.claude_code.unwrap();
    assert_eq!(code.command, Path::new("/opt/bin/claude"));
    assert_eq!(code.args, ["--model", "haiku"]);
    assert_eq!(
        code.sessions_path,
        Path::new(CONFIG_DIR).join("custom/claude-code-sessions.json")
    );
}

#[test]
fn model_name_is_required() {
    for text in ["", "[model]", "[model]\nname = ''", "[model]\nname = '  '"] {
        assert_eq!(parse_error(text, false), "model.name must be set");
    }
}

#[test]
fn topic_settings_default_independently() {
    let config = parse(&format!("{MINIMAL}[topic]"), false).unwrap();
    assert_eq!(config.context_tokens, 64_000);
    assert!(config.judge.is_none());
    let config = parse(&format!("{MINIMAL}[topic]\ncontext_tokens = 1"), false).unwrap();
    assert_eq!(config.context_tokens, 1);
    assert!(config.judge.is_none());
}

#[test]
fn topic_settings_reject_an_invalid_budget() {
    assert_eq!(
        parse_error(&format!("{MINIMAL}[topic]\ncontext_tokens = 0"), false),
        "topic.context_tokens must be greater than zero"
    );
    for value in ["-1", "2.5", "'9000'"] {
        let error = parse_error(
            &format!("{MINIMAL}[topic]\ncontext_tokens = {value}"),
            false,
        );
        assert!(error.contains("topic.context_tokens"), "{error}");
    }
}

#[test]
fn typesafe_judge_has_its_own_defaults() {
    let config = parse(
        &format!("{MODEL_WITH_ENDPOINT}[topic]\nprovider = 'typesafe'"),
        false,
    )
    .unwrap();
    assert_eq!(config.context_tokens, 64_000);
    let Some(JudgeConfig::TypeSafe(judge)) = config.judge else {
        panic!("expected a TypeSafe judge");
    };
    assert_eq!(judge.model, "jev-latest");
    assert_eq!(judge.base_url, "https://api.typesafe.ai/v1");
    assert!(judge.api_key.is_none());
    let defaults = TypeSafeConfig::default();
    assert_eq!(judge.criteria, defaults.criteria);
    assert_eq!(judge.max_retries, defaults.max_retries);
    assert_eq!(judge.connect_timeout, defaults.connect_timeout);
    assert_eq!(judge.read_timeout, defaults.read_timeout);
}

#[test]
fn typesafe_judge_accepts_custom_connection_settings() {
    let config = parse(
        &format!(
            "{MODEL_WITH_ENDPOINT}[topic]\nprovider = 'typesafe'\nmodel = 'custom-jev'\nbase_url = 'http://localhost:9000/v1'\napi_key = 'judge-key'"
        ),
        false,
    )
    .unwrap();
    let Some(JudgeConfig::TypeSafe(judge)) = config.judge else {
        panic!("expected a TypeSafe judge");
    };
    assert_eq!(judge.model, "custom-jev");
    assert_eq!(judge.base_url, "http://localhost:9000/v1");
    assert_eq!(judge.api_key.as_deref(), Some("judge-key"));
}

#[test]
fn jev_model_names_select_typesafe_when_provider_is_omitted() {
    for model in ["jev-latest", "JeV", "JEV-1.14.0"] {
        let config = parse(&format!("{MINIMAL}[topic]\nmodel = '{model}'"), false).unwrap();
        let Some(JudgeConfig::TypeSafe(judge)) = config.judge else {
            panic!("{model} should select TypeSafe");
        };
        assert_eq!(judge.model, model);
        assert_eq!(judge.base_url, "https://api.typesafe.ai/v1");
    }
}

#[test]
fn openai_judge_inherits_the_main_key_only_for_the_main_endpoint() {
    for (topic, base_url, api_key) in [
        (
            "provider = 'openai'",
            "http://localhost:8000/v1",
            Some("main-key"),
        ),
        (
            "base_url = 'http://localhost:8000/v1'",
            "http://localhost:8000/v1",
            Some("main-key"),
        ),
        (
            "base_url = 'http://localhost:9000/v1'",
            "http://localhost:9000/v1",
            None,
        ),
        (
            "base_url = 'http://localhost:9000/v1'\napi_key = 'judge-key'",
            "http://localhost:9000/v1",
            Some("judge-key"),
        ),
    ] {
        let config = parse(&format!("{MODEL_WITH_ENDPOINT}[topic]\n{topic}"), false).unwrap();
        let Some(JudgeConfig::OpenAi(judge)) = config.judge else {
            panic!("expected an OpenAI judge");
        };
        assert_eq!(judge.model, config.openai.model);
        assert_eq!(judge.base_url, base_url);
        assert_eq!(judge.api_key.as_deref(), api_key);
    }
}

#[test]
fn explicit_openai_provider_overrides_jev_model_inference() {
    let config = parse(
        &format!("{MINIMAL}[topic]\nprovider = 'openai'\nmodel = 'jev-latest'"),
        false,
    )
    .unwrap();
    let Some(JudgeConfig::OpenAi(judge)) = config.judge else {
        panic!("expected an OpenAI judge");
    };
    assert_eq!(judge.model, "jev-latest");
}

#[test]
fn topic_settings_reject_invalid_providers_and_blank_overrides() {
    let error = parse_error(&format!("{MINIMAL}[topic]\nprovider = 'invalid'"), false);
    assert!(
        error.contains("topic.provider") && error.contains("typesafe"),
        "{error}"
    );
    for (field, message) in [
        ("model", "topic.model must be nonempty when set"),
        ("judge_model", "topic.model must be nonempty when set"),
        ("base_url", "topic.base_url must be nonempty when set"),
    ] {
        assert_eq!(
            parse_error(&format!("{MINIMAL}[topic]\n{field} = '  '"), false),
            message
        );
    }
}

#[test]
fn unknown_keys_are_rejected_in_each_settings_table() {
    for (text, key) in [
        (
            format!("data_directory = 'data'\n{MINIMAL}"),
            "data_directory",
        ),
        (format!("{MINIMAL}echo_reasong = true"), "echo_reasong"),
        (
            format!("{MINIMAL}[topic]\ncontext_token = 10"),
            "context_token",
        ),
        (format!("{MINIMAL}[telegram]\ntokn = 'fake'"), "tokn"),
        (format!("{MINIMAL}[sleep]\nidle_minute = 30"), "idle_minute"),
        (format!("{MINIMAL}[claude_code]\nargument = []"), "argument"),
    ] {
        let error = parse_error(&text, false);
        assert!(error.contains("unknown field"), "{error}");
        assert!(error.contains(&format!("`{key}`")), "{error}");
    }
}

#[test]
fn legacy_proxy_keys_are_rejected_in_model_and_telegram() {
    for (text, table) in [
        (format!("{MINIMAL}proxy = 'http://127.0.0.1:7890'"), "model"),
        (
            format!("{MINIMAL}[telegram]\ntoken = 'fake'\nproxy = 'socks5h://127.0.0.1:1080'"),
            "telegram",
        ),
    ] {
        let error = parse_error(&text, false);
        assert!(error.contains("unknown field `proxy`"), "{error}");
        assert!(error.contains(&format!("in `{table}`")), "{error}");
    }
}

#[test]
fn telegram_table_is_required_only_for_telegram() {
    assert!(parse(MINIMAL, false).unwrap().telegram.is_none());
    assert_eq!(
        parse_error(MINIMAL, true),
        "telegram.token must be set for the telegram command"
    );
    for users in ["", "allowed_users = []"] {
        let text = format!("{MINIMAL}[telegram]\ntoken = '123:fake'\n{users}");
        let config = parse(&text, false).unwrap().telegram.unwrap();
        assert_eq!(config.token, "123:fake");
        assert!(config.allowed_users.is_empty());
    }
}

#[test]
fn telegram_table_is_validated_even_when_optional() {
    for token in ["", "token = ''", "token = '  '"] {
        assert_eq!(
            parse_error(&format!("{MINIMAL}[telegram]\n{token}"), false),
            "telegram.token must be set"
        );
    }
    let error = parse_error(
        &format!("{MINIMAL}[telegram]\ntoken = '123:fake'\nallowed_users = ['14']"),
        false,
    );
    assert!(error.contains("telegram.allowed_users"), "{error}");
}

#[test]
fn empty_api_key_is_unset() {
    let config = parse(&format!("{MINIMAL}api_key = ''"), false).unwrap();
    assert!(config.openai.api_key.is_none());
    let config = parse(
        &format!("{MODEL_WITH_ENDPOINT}[topic]\napi_key = ''"),
        false,
    )
    .unwrap();
    assert!(config.judge.is_none());
    let config = parse(
        &format!("{MODEL_WITH_ENDPOINT}[topic]\nprovider = 'typesafe'\napi_key = ''"),
        false,
    )
    .unwrap();
    let Some(JudgeConfig::TypeSafe(judge)) = config.judge else {
        panic!("expected a TypeSafe judge");
    };
    assert!(judge.api_key.is_none());
}

#[test]
fn sleep_idle_supports_zero_and_rejects_values_outside_range() {
    let config = parse(&format!("{MINIMAL}[sleep]\nidle_minutes = 0"), false).unwrap();
    assert!(config.live.idle.is_zero());
    let config = parse(&format!("{MINIMAL}[sleep]"), false).unwrap();
    assert_eq!(config.live.idle, Duration::from_secs(30 * 60));
    assert_eq!(
        parse_error(
            &format!("{MINIMAL}[sleep]\nidle_minutes = {}", u64::MAX),
            false
        ),
        INVALID_IDLE
    );
    for value in ["-1", "2.5"] {
        let text = format!("{MINIMAL}[sleep]\nidle_minutes = {value}");
        assert!(parse_error(&text, false).contains("sleep.idle_minutes"));
    }
}

#[test]
fn dream_table_is_an_unknown_key() {
    let error = parse_error(&format!("{MINIMAL}[dream]\ninterval_hours = 24"), false);
    assert!(error.contains("unknown field `dream`"), "{error}");
}

#[test]
fn timezone_requires_a_fixed_offset_within_fourteen_hours() {
    for offset in ["-05:30", "+00:00", "+14:00", "-14:00"] {
        let config = parse(&format!("timezone = '{offset}'\n{MINIMAL}"), false).unwrap();
        assert_eq!(config.live.offset.to_string(), offset);
    }
    for offset in [
        "+14:01", "-15:00", "+02:60", "UTC", "+8:00", "08:00", "+08:00 ",
    ] {
        let error = parse_error(&format!("timezone = '{offset}'\n{MINIMAL}"), false);
        assert!(
            error.contains("timezone") && error.contains("±HH:MM"),
            "{error}"
        );
    }
}

#[test]
fn toml_errors_do_not_include_the_source_excerpt() {
    let error = parse_error(
        &format!("{MINIMAL}api_key = 'test-secret-key' trailing"),
        false,
    );
    assert!(error.contains("TOML error"), "{error}");
    assert!(!error.contains("test-secret-key"), "{error}");
}

fn parse_command(args: &[&str]) -> Result<(Command, Option<PathBuf>), BoxError> {
    Command::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
}

#[test]
fn cli_routes_chat_telegram_and_dream_with_or_without_config() {
    for (args, command) in [
        (&["chat"][..], Command::Chat),
        (&["telegram"], Command::Telegram),
        (&["dream"], Command::Dream),
    ] {
        assert_eq!(parse_command(args).unwrap(), (command, None));
    }
    for (args, command) in [
        (&["--config", "custom.toml", "chat"][..], Command::Chat),
        (&["--config", "custom.toml", "telegram"], Command::Telegram),
        (&["--config", "custom.toml", "dream"], Command::Dream),
    ] {
        assert_eq!(
            parse_command(args).unwrap(),
            (command, Some(PathBuf::from("custom.toml")))
        );
    }
}

#[test]
fn cli_keeps_global_and_subcommand_help() {
    for args in [
        &[][..],
        &["--help"],
        &["-h"],
        &["chat", "--help"],
        &["telegram", "-h"],
        &["dream", "--help"],
        &["--config", "missing.toml", "--help"],
        &["--config", "missing.toml", "chat", "-h"],
    ] {
        let (command, _) = parse_command(args).unwrap();
        assert!(
            matches!(command, Command::Help(text) if text.contains("[--config PATH]")
            && text.contains("$HOME/.cortana/config.toml") && !text.contains("--tape")
            && !text.contains("cortana:"))
        );
    }
}

#[test]
fn cli_rejects_missing_config_path_and_invalid_arguments() {
    for args in [
        &["--config"][..],
        &["--config", "--help"],
        &["--config", "", "chat"],
    ] {
        assert_eq!(
            parse_command(args).unwrap_err().to_string(),
            "--config requires a path"
        );
    }
    for args in [
        &["chat", "--tape", "  "][..],
        &["chat", "--tape"],
        &["telegram", "unexpected"],
        &["--config", "custom.toml"],
        &["chat", "--config", "custom.toml"],
    ] {
        assert!(parse_command(args).is_err(), "{args:?}");
    }
}

#[test]
fn cli_rejects_removed_tape_argument() {
    assert_eq!(
        parse_command(&["chat", "--tape", "x"])
            .unwrap_err()
            .to_string(),
        "Invalid command or arguments. Run cortana --help for usage."
    );
}
