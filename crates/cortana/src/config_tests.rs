use super::*;
use cortana_provider_openai::OpenAiModel;
use serde_json::json;

const CONFIG_DIR: &str = "/tmp/cortana-config";
const HOME: &str = if cfg!(windows) {
    "C:/home/owner"
} else {
    "/home/owner"
};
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
    for clause in [
        "carry out the necessary steps directly with your available tools",
        "Do not ask the owner to repeat permission in chat",
        "turn an executable task into advice or manual instructions",
        "generic disclaimers, defensive caveats, or vague claims of internal limitations",
        "key information is genuinely missing",
        "real irreversible high risk",
        "a tool or permission boundary blocks execution",
        "a real platform constraint applies",
    ] {
        assert!(
            config.persona.contains(clause),
            "{clause:?} missing from DEFAULT_PERSONA"
        );
    }
    assert_eq!(config.max_steps, None);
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
    let files = config.files.unwrap();
    assert_eq!(config.local_policy.file_mode, ApprovalMode::Auto);
    assert_eq!(files.max_images, 3);
    assert_eq!(files.images_dir, Path::new(CONFIG_DIR).join("file-images"));
}

#[test]
fn compact_defaults_inherit_main_settings_without_reasoning() {
    let settings = "
echo_reasoning = true
[model.extra]
reasoning_effort = 'max'
reasoning = { enabled = true }
thinking = { type = 'enabled' }
temperature = 0.2
";
    let config = parse(&format!("{MODEL_WITH_ENDPOINT}{settings}"), false).unwrap();
    let compact = config.compact;
    assert_eq!(compact.timeout, Duration::from_secs(60));
    assert_eq!(compact.openai.model, config.openai.model);
    assert_eq!(compact.openai.base_url, config.openai.base_url);
    assert_eq!(compact.openai.api_key, config.openai.api_key);
    assert!(!compact.openai.echo_reasoning);
    assert_eq!(json!(compact.openai.extra), json!({"temperature": 0.2}));
    assert!(config.openai.echo_reasoning);
    assert_eq!(config.openai.extra.len(), 4);
}

#[test]
fn reused_non_reasoning_openai_preserves_endpoint_and_non_reasoning_fields() {
    let mut main = parse(MODEL_WITH_ENDPOINT, false).unwrap().openai;
    main.echo_reasoning = true;
    main.extra = json!({
        "reasoning_effort": "high",
        "reasoning": {"enabled": true},
        "thinking": {"type": "enabled"},
        "temperature": 0.5,
        "service_tier": "default",
    })
    .as_object()
    .unwrap()
    .clone();
    let reused = reused_non_reasoning_openai(&main);
    assert_eq!(reused.model, main.model);
    assert_eq!(reused.base_url, main.base_url);
    assert_eq!(reused.api_key, main.api_key);
    assert_eq!(
        json!(reused.extra),
        json!({"temperature": 0.5, "service_tier": "default"})
    );
    assert!(!reused.echo_reasoning);
}

#[test]
fn browser_judge_prefers_openai_shell_then_topic_then_main_for_enabled_site_servers() {
    let shell = "[shell]\nprovider = 'openai'\nmodel = 'shell-fast'\n";
    let topic = "[topic]\nprovider = 'openai'\nmodel = 'topic-fast'\n";
    let typesafe = "provider = 'typesafe'\nmodel = 'jev-fixture'\n";
    let type_shell = format!("[shell]\n{typesafe}");
    let type_topic = format!("[topic]\n{typesafe}");
    let mcp = "[mcp.servers.edge]\ncommand = 'fixture-mcp'\nsites = true\n";
    for (shell, topic, expected) in [
        (shell, topic, "shell-fast"),
        (&type_shell, topic, "topic-fast"),
        ("", topic, "topic-fast"),
        (&type_shell, &type_topic, "example-model"),
        ("", "", "example-model"),
    ] {
        let text = format!(
            "{MODEL_WITH_ENDPOINT}echo_reasoning = true\n[model.extra]\nreasoning_effort = 'max'\n{shell}{topic}{mcp}"
        );
        let config = Config::parse_with(&text, Path::new("/tmp/fixture.toml"), false, &|key| {
            (key == "HOME").then(|| HOME.into())
        })
        .unwrap();
        assert!(crate::browser_judge_enabled(&config));
        let fast = crate::fast_judge_config(&config);
        assert_eq!(fast.model, expected);
        assert!(!fast.echo_reasoning);
        assert!(!fast.extra.contains_key("reasoning_effort"));
    }
    for mcp in [
        "",
        "[mcp.servers.edge]\ncommand = 'fixture-mcp'\n",
        &format!("{mcp}enabled = false\n"),
    ] {
        let config = parse(&format!("{MINIMAL}{mcp}"), false).unwrap();
        assert!(!crate::browser_judge_enabled(&config));
    }
}

#[test]
fn compact_accepts_explicit_settings_and_uses_extra_verbatim() {
    let settings = "
[model.extra]
temperature = 0.4

[topic.compact]
model = 'summary-model'
base_url = 'http://localhost:9000/v1'
api_key = 'summary-key'
timeout_secs = 12

[topic.compact.extra]
reasoning_effort = 'low'
thinking = { type = 'off' }
";
    let config = parse(&format!("{MODEL_WITH_ENDPOINT}{settings}"), false).unwrap();
    let compact = config.compact;
    assert_eq!(compact.openai.model, "summary-model");
    assert_eq!(compact.openai.base_url, "http://localhost:9000/v1");
    assert_eq!(compact.openai.api_key.as_deref(), Some("summary-key"));
    assert_eq!(compact.timeout, Duration::from_secs(12));
    assert!(!compact.openai.echo_reasoning);
    assert_eq!(
        json!(compact.openai.extra),
        json!({"reasoning_effort": "low", "thinking": {"type": "off"}})
    );
    assert!(OpenAiModel::new(compact.openai).is_ok());
}

#[test]
fn compact_only_inherits_credentials_for_the_main_endpoint() {
    for (settings, api_key) in [
        ("model = 'summary-model'", Some("main-key")),
        (
            "base_url = 'http://localhost:8000/v1'\napi_key = ''",
            Some("main-key"),
        ),
        ("base_url = 'http://localhost:9000/v1'", None),
        ("base_url = 'http://localhost:9000/v1'\napi_key = ''", None),
    ] {
        let config = parse(
            &format!(
                "{MODEL_WITH_ENDPOINT}[model.extra]\ntemperature = 0.2\n[topic.compact]\n{settings}"
            ),
            false,
        )
        .unwrap();
        assert_eq!(
            config.compact.openai.api_key.as_deref(),
            api_key,
            "{settings}"
        );
        assert!(config.compact.openai.extra.is_empty(), "{settings}");
    }
}

#[test]
fn compact_rejects_invalid_settings_and_reserved_request_fields() {
    for (setting, expected) in [
        (
            "timeout_secs = 0",
            "topic.compact.timeout_secs must be greater than zero",
        ),
        (
            "model = ''",
            "topic.compact.model must be nonempty when set",
        ),
        (
            "base_url = '  '",
            "topic.compact.base_url must be nonempty when set",
        ),
    ] {
        assert_eq!(
            parse_error(&format!("{MINIMAL}[topic.compact]\n{setting}"), false),
            expected
        );
    }
    for key in ["model", "messages", "tools", "stream"] {
        let config = parse(
            &format!("{MINIMAL}[topic.compact.extra]\n{key} = 'reserved'"),
            false,
        )
        .unwrap();
        let error = OpenAiModel::new(config.compact.openai).err().unwrap();
        assert_eq!(
            error.to_string(),
            format!("OpenAI extra contains reserved key {key:?}")
        );
    }
}

#[test]
fn files_resolves_settings_and_supports_an_unset_home() {
    let path = Path::new(CONFIG_DIR).join("config.toml");
    for (setting, approval) in [
        ("auto", ApprovalMode::Auto),
        ("ask", ApprovalMode::Ask),
        ("allow", ApprovalMode::Allow),
    ] {
        let text = format!(
            "data_dir = 'data'\n{MINIMAL}[files]\nenabled = true\napproval = '{setting}'\nmax_images = 0"
        );
        let config = Config::parse_with(&text, &path, false, &|name| {
            (name == "HOME").then(|| HOME.into())
        })
        .unwrap();
        let files = config.files.unwrap();
        let data = Path::new(CONFIG_DIR).join("data");
        assert_eq!(config.local_policy.file_mode, approval);
        assert_eq!(files.home.as_deref(), Some(Path::new(HOME)));
        assert_eq!(files.max_images, 0);
        assert_eq!(files.images_dir, data.join("file-images"));
    }
    for home in [None, Some(String::new()), Some("relative/home".into())] {
        let files = Config::parse_with(MINIMAL, &path, false, &|_| home.clone())
            .unwrap()
            .files
            .unwrap();
        assert!(files.home.is_none());
    }
    assert!(
        parse(&format!("{MINIMAL}[files]\nenabled = false"), false)
            .unwrap()
            .files
            .is_none()
    );
}

#[test]
fn files_protects_the_actual_custom_config_path() {
    let temp = crate::test_support::Temp::new();
    let path = temp.0.join("example-custom.toml");
    fs::write(&path, format!("data_dir = 'another-directory'\n{MINIMAL}")).unwrap();
    let config = Config::load(&path, false).unwrap();
    let policy = config.local_policy;
    let resolved = cortana_files::resolve(&path).unwrap();
    assert!(matches!(
        policy.send(&path, &resolved, 42, || true),
        crate::policy::Verdict::Ask { once: true, .. }
    ));
    assert_eq!(
        policy.send(
            &temp.0.join("another-directory/notes.txt"),
            &temp.0.join("another-directory/notes.txt"),
            42,
            || false
        ),
        crate::policy::Verdict::Allow("auto")
    );
}

#[test]
fn files_rejects_unknown_fields_and_invalid_values() {
    for (setting, expected) in [
        ("unknown = true", "unknown field"),
        ("approval = 'sometimes'", "unknown variant"),
        ("max_images = -1", "files.max_images"),
        ("enabled = 'true'", "files.enabled"),
    ] {
        let error = parse_error(&format!("{MINIMAL}[files]\n{setting}"), false);
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn full_config_maps_all_fields() {
    let config = parse(
        r#"
data_dir = "agent-data"
timezone = "+08:00"
max_steps = 300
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
    assert_eq!(config.max_steps, Some(300));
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
    assert_eq!(telegram.token.as_deref(), Some("123:fake-key"));
    assert_eq!(telegram.allowed_users, HashSet::from([14, 23]));
    assert!(telegram.enabled);
    assert_eq!(telegram.api_base, None);
    let transport = telegram.client_config().unwrap();
    assert_eq!(transport.api_base, "https://api.telegram.org");
    assert_eq!(transport.poll_timeout, Duration::from_secs(30));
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
fn claude_code_approval_is_independent_and_never_unconditional() {
    let disabled = parse(MINIMAL, false).unwrap();
    assert!(!crate::claude_code_judge_enabled(&disabled));
    for (settings, expected) in [
        ("", "example-model"),
        ("[topic]\nmodel = 'topic-fast'", "topic-fast"),
        (
            "[topic]\nmodel = 'topic-fast'\n[shell]\nmodel = 'shell-fast'",
            "shell-fast",
        ),
    ] {
        let text = format!(
            "{MODEL_WITH_ENDPOINT}echo_reasoning = true\n[model.extra]\nreasoning_effort='max'\n[claude_code]\n{settings}"
        );
        let config = Config::parse_with(&text, Path::new("/tmp/fixture.toml"), false, &|key| {
            (key == "HOME").then(|| HOME.into())
        })
        .unwrap();
        assert_eq!(config.claude_code_approval, ClaudeCodeApproval::Auto);
        assert!(crate::claude_code_judge_enabled(&config));
        let fast = crate::fast_judge_config(&config);
        assert_eq!(fast.model, expected);
        assert!(!fast.echo_reasoning && !fast.extra.contains_key("reasoning_effort"));
    }
    let ask = parse(&format!("{MINIMAL}[claude_code]\napproval='ask'"), false).unwrap();
    assert_eq!(ask.claude_code_approval, ClaudeCodeApproval::Ask);
    assert!(!crate::claude_code_judge_enabled(&ask));
    assert!(
        parse_error(&format!("{MINIMAL}[claude_code]\napproval='allow'"), false).contains("allow")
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
        assert_eq!(config.token.as_deref(), Some("123:fake"));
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
fn max_steps_accepts_unlimited_or_a_limit_of_at_least_two() {
    for (limit, expected) in [(0, None), (2, Some(2)), (125, Some(125))] {
        let config = parse(&format!("max_steps = {limit}\n{MINIMAL}"), false).unwrap();
        assert_eq!(config.max_steps, expected);
    }
    assert_eq!(
        parse_error(&format!("max_steps = 1\n{MINIMAL}"), false),
        "max_steps must be 0 (unlimited) or at least 2"
    );
    let error = parse_error(&format!("max_steps = -1\n{MINIMAL}"), false);
    assert!(
        error.contains("TOML error") && error.contains("max_steps"),
        "{error}"
    );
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
        (
            &["mcp-login", "linear"],
            Command::McpLogin("linear".to_owned()),
        ),
    ] {
        assert_eq!(parse_command(args).unwrap(), (command, None));
    }
    for (args, command) in [
        (&["--config", "custom.toml", "chat"][..], Command::Chat),
        (&["--config", "custom.toml", "telegram"], Command::Telegram),
        (&["--config", "custom.toml", "dream"], Command::Dream),
        (
            &["--config", "custom.toml", "mcp-login", "linear"],
            Command::McpLogin("linear".to_owned()),
        ),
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
        &["mcp-login", "--help"],
        &["mcp-login", "linear", "-h"],
        &["--config", "missing.toml", "--help"],
        &["--config", "missing.toml", "chat", "-h"],
    ] {
        let (command, _) = parse_command(args).unwrap();
        assert!(
            matches!(command, Command::Help(text) if text.contains("[--config PATH]")
            && text.contains("$HOME/.cortana/config.toml") && text.contains("mcp-login SERVER")
            && !text.contains("--tape")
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
        &["mcp-login"],
        &["mcp-login", " "],
        &["mcp-login", "--all"],
        &["mcp-login", "a", "b"],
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

fn parse_shell(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Config, BoxError> {
    Config::parse_with(
        &format!("{MINIMAL}{text}"),
        &Path::new(CONFIG_DIR).join("config.toml"),
        false,
        lookup,
    )
}

#[test]
fn shell_is_disabled_when_the_table_is_absent() {
    assert!(parse_shell("", &|_| None).unwrap().shell.is_none());
}

#[test]
fn shell_defaults_to_zsh_auto_approval_and_the_environment_allow_list() {
    let lookup = |key: &str| match key {
        "HOME" => Some(HOME.to_owned()),
        "LC_ALL" => None,
        _ => Some(format!("fixture-{key}")),
    };
    let shell = parse_shell("[shell]\n", &lookup).unwrap().shell.unwrap();
    assert_eq!(shell.home, Path::new(HOME));
    assert!(matches!(shell.approval, ShellApproval::Auto(None)));
    assert!(shell.rules.allow.is_empty());
    let mut expected = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "LANG",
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
        #[cfg(unix)]
        "https_proxy",
        #[cfg(unix)]
        "http_proxy",
        #[cfg(unix)]
        "all_proxy",
        #[cfg(unix)]
        "no_proxy",
    ]
    .into_iter()
    .map(|key| (key.to_owned(), lookup(key).unwrap()))
    .collect::<BTreeMap<_, _>>();
    #[cfg(windows)]
    for key in [
        "SystemRoot",
        "WINDIR",
        "PATHEXT",
        "ComSpec",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramData",
        "TEMP",
        "TMP",
    ] {
        expected.insert(key.into(), lookup(key).unwrap());
    }
    expected.insert("TERM".into(), "dumb".into());
    assert_eq!(shell.env, expected);
    for key in ["OPENROUTER_APIKEY", "EDGE_EXTENSION_TOKEN", "EXAMPLE_TOKEN"] {
        assert!(lookup(key).is_some());
        assert!(!shell.env.contains_key(key));
    }
}

#[cfg(windows)]
#[test]
fn shell_env_overrides_replace_case_variants_and_policy_sees_them() {
    let lookup = |key: &str| match key {
        "HOME" => Some(HOME.to_owned()),
        "HTTP_PROXY" | "http_proxy" | "ComSpec" => Some(key.to_owned()),
        _ => None,
    };
    let shell = parse_shell("[shell]", &lookup).unwrap().shell.unwrap();
    assert_eq!(shell.env["HTTP_PROXY"], "HTTP_PROXY");
    assert!(!shell.env.contains_key("http_proxy"));
    let shell = parse_shell(
        r#"
[shell.env]
http_proxy = "override"
COMSPEC = "custom"
home = 'C:\owner'
term = "test"
ripgrep_config_path = "config"
"#,
        &lookup,
    )
    .unwrap()
    .shell
    .unwrap();
    assert_eq!(shell.env.len(), 5);
    for (key, value) in [
        ("HTTP_PROXY", "override"),
        ("ComSpec", "custom"),
        ("HOME", r"C:\owner"),
        ("TERM", "test"),
        ("RIPGREP_CONFIG_PATH", "config"),
    ] {
        assert_eq!(shell_env(&shell.env, key).unwrap(), value);
    }
}

#[test]
fn shell_requires_a_nonempty_home() {
    for home in [None, Some("")] {
        let error = parse_shell("[shell]\n", &|_| home.map(str::to_owned))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("[shell] requires HOME"));
    }
}

#[test]
fn shell_interpreter_is_optional_and_accepts_only_known_versions() {
    use cortana_shell::PowerShellVersion::{Auto, Seven, Windows};

    for (setting, expected) in [
        ("", Auto),
        ("powershell = 'auto'", Auto),
        ("powershell = '7'", Seven),
        ("powershell = '5.1'", Windows),
    ] {
        let config = parse_shell(&format!("[shell]\n{setting}"), &|_| Some(HOME.into())).unwrap();
        assert_eq!(config.shell.unwrap().powershell, expected);
    }
    assert!(parse_shell("[shell]\npowershell = 'other.exe'", &|_| Some(HOME.into())).is_err());
}

#[test]
fn shell_environment_expansion_can_override_the_baseline() {
    let shell = parse_shell(r#"
[shell]
approval = "allow"
allow = ["  df -h  ", "uptime"]
env = { PATH = "/example/bin:${PATH}", TERM = "vt100", LANG = "${LANG:-en_US.UTF-8}", HOME = "/other/home", LITERAL = "$${HOME}" }
"#, &|key| match key {
        "HOME" => Some(HOME.into()),
        "PATH" => Some("/usr/bin:/bin".into()),
        "LANG" => Some(String::new()),
        _ => None,
    }).unwrap().shell.unwrap();
    assert!(matches!(shell.approval, ShellApproval::Allow));
    assert_eq!(shell.rules.allow, ["  df -h  ", "uptime"]);
    assert_eq!(shell.home, Path::new(HOME));
    for (key, expected) in [
        ("PATH", "/example/bin:/usr/bin:/bin"),
        ("TERM", "vt100"),
        ("LANG", "en_US.UTF-8"),
        ("HOME", "/other/home"),
        ("LITERAL", "${HOME}"),
    ] {
        assert_eq!(shell.env[key], expected);
    }
}

#[test]
fn shell_environment_errors_name_the_field_without_echoing_values() {
    let error = parse_shell(
        r#"
[shell.env]
EXAMPLE = "literal-marker-${VALUE}-${MISSING}"
"#,
        &|key| match key {
            "HOME" => Some(HOME.into()),
            "VALUE" => Some("expanded-marker".into()),
            _ => None,
        },
    )
    .err()
    .unwrap()
    .to_string();
    assert_eq!(error, "shell.env.EXAMPLE: variable MISSING is not set");
}

#[test]
fn shell_rejects_unknown_fields_invalid_approval_and_blank_allow_entries() {
    for (settings, diagnostic) in [
        ("unexpected = true", "unknown field"),
        ("approval = 'always'", "approval"),
        ("approval = 'yes'", "approval"),
        ("allow = [ 'true', '   ' ]", "shell.allow[1]"),
        ("ask = [' ']", "shell.ask[0]"),
    ] {
        let error = parse_shell(&format!("[shell]\n{settings}"), &|_| Some(HOME.into()))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(diagnostic), "{error}");
    }
}

fn auto_shell_judge(settings: &str) -> Option<JudgeConfig> {
    let config = Config::parse_with(
        &format!("{MODEL_WITH_ENDPOINT}[shell]\napproval = 'auto'\n{settings}"),
        &Path::new(CONFIG_DIR).join("config.toml"),
        false,
        &|key| (key == "HOME").then(|| HOME.into()),
    )
    .unwrap();
    let ShellApproval::Auto(judge) = config.shell.unwrap().approval else {
        panic!("expected auto approval");
    };
    judge
}

#[test]
fn auto_shell_reuses_the_main_model_without_judge_overrides() {
    assert!(auto_shell_judge("").is_none());
    assert!(auto_shell_judge("api_key = ''").is_none());
}

#[test]
fn shell_openai_judge_inherits_the_main_key_only_at_the_main_endpoint() {
    for (settings, model, root, key) in [
        (
            "provider = 'openai'",
            "example-model",
            "http://localhost:8000/v1",
            Some("main-key"),
        ),
        (
            "model = 'fast-model'\nbase_url = 'http://localhost:8000/v1'",
            "fast-model",
            "http://localhost:8000/v1",
            Some("main-key"),
        ),
        (
            "base_url = 'http://localhost:9000/v1'\napi_key = ''",
            "example-model",
            "http://localhost:9000/v1",
            None,
        ),
        (
            "base_url = 'http://localhost:9000/v1'\napi_key = 'judge-key'",
            "example-model",
            "http://localhost:9000/v1",
            Some("judge-key"),
        ),
        (
            "provider = 'openai'\njudge_model = 'jev-fast'\napi_key = ''",
            "jev-fast",
            "http://localhost:8000/v1",
            Some("main-key"),
        ),
    ] {
        let Some(JudgeConfig::OpenAi(judge)) = auto_shell_judge(settings) else {
            panic!("{settings} should use an OpenAI judge");
        };
        assert_eq!(judge.model, model);
        assert_eq!(judge.base_url, root);
        assert_eq!(judge.api_key.as_deref(), key);
        assert!(judge.extra.is_empty());
    }
}

#[test]
fn shell_typesafe_judge_uses_shell_choices() {
    let expected: BTreeMap<_, _> = JUDGE_CHOICES
        .iter()
        .map(|&(name, description)| (name.to_owned(), description.to_owned()))
        .collect();
    for (settings, model, root, key) in [
        (
            "provider = 'typesafe'",
            "jev-latest",
            "https://api.typesafe.ai/v1",
            None,
        ),
        ("model = 'JeV'", "JeV", "https://api.typesafe.ai/v1", None),
        (
            "judge_model = 'JEV-fast'\nbase_url = 'http://localhost:9000/v1'\napi_key = 'judge-key'",
            "JEV-fast",
            "http://localhost:9000/v1",
            Some("judge-key"),
        ),
    ] {
        let Some(JudgeConfig::TypeSafe(judge)) = auto_shell_judge(settings) else {
            panic!("{settings} should use a TypeSafe judge");
        };
        assert_eq!(judge.model, model);
        assert_eq!(judge.base_url, root);
        assert_eq!(judge.api_key.as_deref(), key);
        assert_eq!(judge.criteria, expected);
    }
}

#[test]
fn shell_judge_settings_apply_in_the_default_auto_mode_only() {
    for (approval, expected) in [
        ("", "auto"),
        ("approval = 'auto'", "auto"),
        ("approval = 'ask'", "ask"),
        ("approval = 'allow'", "allow"),
    ] {
        let shell = parse_shell(
            &format!(
                "[shell]\n{approval}\nprovider = 'typesafe'\nmodel = 'jev-fast'\nbase_url = 'http://localhost:9000/v1'\napi_key = 'judge-key'"
            ),
            &|key| (key == "HOME").then(|| HOME.into()),
        )
        .unwrap()
        .shell
        .unwrap();
        let mode = match shell.approval {
            ShellApproval::Ask => "ask",
            ShellApproval::Allow => "allow",
            ShellApproval::Auto(Some(JudgeConfig::TypeSafe(judge))) => {
                assert_eq!(judge.model, "jev-fast");
                "auto"
            }
            ShellApproval::Auto(_) => panic!("{approval:?} should use the configured judge"),
        };
        assert_eq!(mode, expected, "{approval:?}");
    }
}

#[test]
fn shell_validates_judge_settings_for_every_approval_mode() {
    let lookup = |key: &str| (key == "HOME").then(|| HOME.into());
    for approval in [
        "",
        "approval = 'ask'",
        "approval = 'allow'",
        "approval = 'auto'",
    ] {
        for (setting, expected) in [
            ("model = ''", "shell.model must be nonempty when set"),
            (
                "judge_model = '  '",
                "shell.model must be nonempty when set",
            ),
            (
                "base_url = '  '",
                "shell.base_url must be nonempty when set",
            ),
        ] {
            let error = parse_shell(&format!("[shell]\n{approval}\n{setting}"), &lookup)
                .err()
                .unwrap()
                .to_string();
            assert_eq!(error, expected);
        }
        let error = parse_shell(
            &format!("[shell]\n{approval}\nprovider = 'invalid'"),
            &lookup,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            error.contains("shell.provider") && error.contains("typesafe"),
            "{error}"
        );
    }
}

fn parse_mcp(text: &str) -> Result<Config, BoxError> {
    let lookup = |name: &str| match name {
        "GITHUB_TOKEN" => Some("ghp-secret-value".to_owned()),
        "HASS_TOKEN" => Some("hass-secret-value".to_owned()),
        "HOME" => Some(HOME.to_owned()),
        _ => None,
    };
    Config::parse_with(
        &format!("{MINIMAL}{text}"),
        &Path::new(CONFIG_DIR).join("config.toml"),
        false,
        &lookup,
    )
}

fn mcp_error(text: &str) -> String {
    parse_mcp(text)
        .err()
        .expect("invalid MCP config should be rejected")
        .to_string()
}

fn stdio(server: &ServerConfig) -> (&Path, &[String], &BTreeMap<String, String>, Option<&Path>) {
    let Transport::Stdio {
        command,
        args,
        env,
        cwd,
    } = &server.transport
    else {
        panic!("{} is not a stdio server", server.name);
    };
    (command, args, env, cwd.as_deref())
}

#[test]
fn mcp_is_off_without_its_table() {
    assert!(parse(MINIMAL, false).unwrap().mcp.is_none());
}

#[test]
fn full_mcp_config_maps_every_field() {
    let config = parse_mcp(
        r#"
[mcp]
call_timeout_seconds = 120
idle_minutes = 5
max_result_chars = 9000
max_mounted = 4
max_images = 7

[mcp.servers.github]
type = "stdio"
command = "/opt/homebrew/bin/github-mcp-server"
args = ["stdio", "--home=${HOME}"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "${GITHUB_TOKEN}", LITERAL = "$$5" }
cwd = "${HOME}/work"
description = "主人的 GitHub 仓库"
include = ["*issue*"]
exclude = ["delete_*"]
max_tools = 60
approval = "allow"
trust_read_only = false
allow = ["add_issue_comment"]
ask = ["create_*"]
sites = true
resources = false
prompts = false
mount = true
always_load = ["list_*", "get_me"]
startup_timeout_seconds = 45
call_timeout_seconds = 600
idle_minutes = 0
enabled = true
"#,
    )
    .unwrap();
    let mcp = config.mcp.unwrap();
    let data_dir = Path::new(CONFIG_DIR);
    assert_eq!(mcp.catalog_path, data_dir.join("mcp-catalog.json"));
    assert_eq!(mcp.approvals_path, data_dir.join("mcp-approvals.json"));
    assert_eq!(mcp.resources_dir, data_dir.join("mcp-resources"));
    assert_eq!(mcp.images_dir, data_dir.join("mcp-images"));
    assert_eq!(mcp.credentials_path, data_dir.join("mcp-credentials.json"));
    assert_eq!((mcp.max_result_chars, mcp.max_mounted), (9000, 4));
    assert_eq!(mcp.max_images, 7);
    let [server] = &mcp.servers[..] else {
        panic!("expected one server: {:?}", mcp.servers);
    };
    assert_eq!(server.name.as_ref(), "github");
    let (command, args, env, cwd) = stdio(server);
    assert_eq!(command, Path::new("/opt/homebrew/bin/github-mcp-server"));
    assert_eq!(args, ["stdio", &format!("--home={HOME}")]);
    assert_eq!(
        env,
        &BTreeMap::from([
            (
                "GITHUB_PERSONAL_ACCESS_TOKEN".to_owned(),
                "ghp-secret-value".to_owned()
            ),
            ("LITERAL".to_owned(), "$5".to_owned()),
        ])
    );
    assert_eq!(cwd, Some(Path::new(HOME).join("work").as_path()));
    assert_eq!(server.description.as_deref(), Some("主人的 GitHub 仓库"));
    assert_eq!(
        server.filter,
        ToolFilter {
            include: vec!["*issue*".into()],
            exclude: vec!["delete_*".into()],
            max_tools: 60,
        }
    );
    assert_eq!(
        server.policy,
        ServerPolicy {
            approval: ApprovalDefault::Allow,
            trust_read_only: false,
            allow: vec!["add_issue_comment".into()],
            ask: vec!["create_*".into()],
        }
    );
    assert_eq!(
        (server.resources, server.prompts, server.mount),
        (false, false, true)
    );
    assert!(server.sites);
    assert_eq!(server.always_load, ["list_*", "get_me"]);
    assert_eq!(server.startup_timeout, Duration::from_secs(45));
    assert_eq!(server.call_timeout, Duration::from_secs(600));
    assert_eq!(server.idle_timeout, None);
    // Secrets never show in debug output.
    assert!(!format!("{server:?}").contains("ghp-secret-value"));
}

#[test]
fn mcp_defaults_apply_to_the_table_and_each_server() {
    let config = parse_mcp("[mcp]\n[mcp.servers.notes]\ncommand = 'notes-mcp'\n").unwrap();
    let mcp = config.mcp.unwrap();
    let defaults = McpConfig::default();
    assert_eq!(mcp.max_result_chars, defaults.max_result_chars);
    assert_eq!(mcp.max_mounted, defaults.max_mounted);
    assert_eq!(mcp.max_images, 3);
    let expected = ServerConfig::new(
        "notes".parse().unwrap(),
        Transport::Stdio {
            command: "notes-mcp".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        },
    );
    assert_eq!(mcp.servers, [expected]);
    assert!(!mcp.servers[0].sites);
    assert_eq!(mcp.servers[0].call_timeout, Duration::from_secs(300));
    assert_eq!(
        mcp.servers[0].idle_timeout,
        Some(Duration::from_secs(10 * 60))
    );
    assert_eq!(mcp.servers[0].startup_timeout, Duration::from_secs(30));
    assert_eq!(mcp.servers[0].policy.approval, ApprovalDefault::Ask);

    let empty = parse_mcp("[mcp]\n").unwrap().mcp.unwrap();
    assert!(empty.servers.is_empty());
    assert_eq!(empty.max_images, 3);
    assert_eq!(
        empty.catalog_path,
        Path::new(CONFIG_DIR).join("mcp-catalog.json")
    );
}

#[test]
fn mcp_accepts_zero_to_disable_images() {
    let mcp = parse_mcp("[mcp]\nmax_images = 0\n").unwrap().mcp.unwrap();
    assert_eq!(mcp.max_images, 0);
    assert!(mcp_error("[mcp]\nmax_images = -1\n").contains("max_images"));
}

#[test]
fn mcp_servers_inherit_global_limits_unless_they_override_them() {
    let config = parse_mcp(
        "
[mcp]
call_timeout_seconds = 60
idle_minutes = 0

[mcp.servers.a]
command = 'a'

[mcp.servers.b]
command = 'b'
call_timeout_seconds = 5
idle_minutes = 2
",
    )
    .unwrap();
    let servers = config.mcp.unwrap().servers;
    let limits = servers
        .iter()
        .map(|server| {
            (
                server.name.as_ref(),
                server.call_timeout,
                server.idle_timeout,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        limits,
        [
            ("a", Duration::from_secs(60), None),
            ("b", Duration::from_secs(5), Some(Duration::from_secs(120))),
        ]
    );
}

#[test]
fn disabled_mcp_servers_are_dropped_without_expanding_variables() {
    let config = parse_mcp(
        r#"
[mcp.servers.linear]
enabled = false
type = "http"
url = "${LINEAR_URL}"
auth = "oauth"
description = "工作任务和项目"

[mcp.servers.notes]
enabled = false
command = "${NOTES_COMMAND}"

[mcp.servers.github]
command = "github-mcp-server"
"#,
    )
    .unwrap();
    let names = config
        .mcp
        .unwrap()
        .servers
        .iter()
        .map(|server| server.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(names, ["github"]);

    assert_eq!(
        mcp_error("[mcp.servers.notes]\ncommand = '${NOTES_COMMAND}'\n"),
        "MCP server 'notes': command: variable NOTES_COMMAND is not set"
    );
    // A disabled server still has to have a valid TOML shape.
    let error = mcp_error("[mcp.servers.notes]\nenabled = false\ncolor = 'blue'\n");
    assert!(error.contains("unknown field `color`"), "{error}");
}

#[test]
fn mcp_expansion_errors_name_the_server_and_field_but_no_values() {
    for (setting, field) in [
        ("command = '${MISSING}'", "command"),
        ("command = 'x'\nargs = ['ok', '${MISSING}']", "args[1]"),
        (
            "command = 'x'\nenv = { GITHUB_TOKEN = '${MISSING}' }",
            "env.GITHUB_TOKEN",
        ),
        ("command = 'x'\ncwd = '${MISSING}'", "cwd"),
    ] {
        assert_eq!(
            mcp_error(&format!("[mcp.servers.github]\n{setting}\n")),
            format!("MCP server 'github': {field}: variable MISSING is not set")
        );
    }
    let error = mcp_error(
        "[mcp.servers.github]\ncommand = 'x'\nenv = { A = '${GITHUB_TOKEN}', B = '${oops' }\n",
    );
    assert_eq!(
        error,
        "MCP server 'github': env.B: unterminated ${ at character 1"
    );
    assert!(!error.contains("ghp-secret-value"));
}

#[test]
fn mcp_supports_stdio_and_http_transports_only() {
    let sse = mcp_error("[mcp.servers.home]\ntype = 'sse'\nurl = 'http://localhost/sse'\n");
    assert!(
        sse.starts_with("MCP server 'home' uses the sse transport") && sse.contains("mcp-remote"),
        "{sse}"
    );
    assert_eq!(
        mcp_error("[mcp.servers.home]\ntype = 'ws'\nurl = 'ws://localhost'\n"),
        "MCP server 'home' uses the ws transport, which is not supported. Use stdio or http."
    );
    assert_eq!(
        mcp_error("[mcp.servers.home]\nurl = 'http://localhost/mcp'\n"),
        "MCP server 'home' sets url without type. type is required when url is set."
    );
}

fn http(server: &ServerConfig) -> (&str, &BTreeMap<String, String>, &HttpAuth) {
    let Transport::Http { url, headers, auth } = &server.transport else {
        panic!("{} is not an http server", server.name);
    };
    (url, headers, auth)
}

#[test]
fn http_servers_expand_their_url_headers_and_redirect() {
    let config = parse_mcp(
        r#"
[mcp.servers.home]
type = "http"
url = "${HASS_URL:-http://homeassistant.local:8123}/api/mcp"
headers = { Authorization = "Bearer ${HASS_TOKEN}", X-Plain = "${HOME}" }

[mcp.servers.linear]
type = "streamable-http"
url = "https://mcp.linear.app/mcp"
auth = "oauth"

[mcp.servers.work]
type = "http"
url = "https://mcp.example.com/mcp"
auth = "oauth"
client_id = "${not-expanded}"
redirect_uri = "${HOME}/callback"
"#,
    )
    .unwrap();
    let servers = config.mcp.unwrap().servers;
    let (url, headers, auth) = http(&servers[0]);
    assert_eq!(url, "http://homeassistant.local:8123/api/mcp");
    assert_eq!(headers["Authorization"], "Bearer hass-secret-value");
    assert_eq!(headers["X-Plain"], HOME);
    assert_eq!(auth, &HttpAuth::None);
    assert_eq!(
        http(&servers[1]),
        (
            "https://mcp.linear.app/mcp",
            &BTreeMap::new(),
            &HttpAuth::OAuth {
                client_id: None,
                redirect_uri: None,
            }
        )
    );
    assert_eq!(
        http(&servers[2]).2,
        &HttpAuth::OAuth {
            client_id: Some("${not-expanded}".to_owned()),
            redirect_uri: Some(format!("{HOME}/callback")),
        }
    );
    let debug = format!("{:?}", servers[0].transport);
    assert!(!debug.contains("hass-secret-value"), "{debug}");
}

#[test]
fn http_server_errors_name_the_field_but_no_values() {
    for (setting, expected) in [
        ("", "url: must be set for the http transport"),
        (
            "url = '${EMPTY:-}'",
            "url: must be set for the http transport",
        ),
        ("url = '${MISSING}'", "url: variable MISSING is not set"),
        (
            "url = 'http://x'\nheaders = { Authorization = 'Bearer ${MISSING}' }",
            "headers.Authorization: variable MISSING is not set",
        ),
        (
            "url = 'http://x'\nauth = 'bearer'",
            "auth: must be \"oauth\" when set",
        ),
        (
            "url = 'http://x'\nclient_id = 'id'",
            "client_id: only applies with auth = \"oauth\"",
        ),
        (
            "url = 'http://x'\nredirect_uri = 'http://127.0.0.1/cb'",
            "redirect_uri: only applies with auth = \"oauth\"",
        ),
        (
            "url = 'http://x'\nauth = 'oauth'\nclient_id = ' '",
            "client_id: must be nonempty when set",
        ),
        (
            "url = 'http://x'\nauth = 'oauth'\nredirect_uri = '${MISSING}'",
            "redirect_uri: variable MISSING is not set",
        ),
        (
            "url = 'http://x'\ncommand = 'npx'",
            "command: only applies to the stdio transport, not http",
        ),
        (
            "url = 'http://x'\nargs = ['a']",
            "args: only applies to the stdio transport, not http",
        ),
        (
            "url = 'http://x'\nenv = { A = 'b' }",
            "env: only applies to the stdio transport, not http",
        ),
        (
            "url = 'http://x'\ncwd = '/tmp'",
            "cwd: only applies to the stdio transport, not http",
        ),
    ] {
        assert_eq!(
            mcp_error(&format!("[mcp.servers.home]\ntype = 'http'\n{setting}\n")),
            format!("MCP server 'home': {expected}"),
            "{setting}"
        );
    }
    let error = mcp_error(
        "[mcp.servers.home]\ntype = 'http'\nurl = 'http://x'\nheaders = { A = '${GITHUB_TOKEN}', B = '${oops' }\n",
    );
    assert_eq!(
        error,
        "MCP server 'home': headers.B: unterminated ${ at character 1"
    );
    assert!(!error.contains("ghp-secret-value"));
}

#[test]
fn mcp_server_names_must_be_valid() {
    assert_eq!(
        mcp_error("[mcp.servers.\"my server\"]\ncommand = 'x'\n"),
        "MCP server 'my server' has an invalid name: invalid character ' ' in server name (use A-Z, a-z, 0-9, '_', '-')"
    );
    assert!(
        mcp_error("[mcp.servers.a__b]\ncommand = 'x'\n").contains("server name contains \"__\"")
    );
    assert!(mcp_error("[mcp.servers.\"\"]\ncommand = 'x'\n").contains("empty server name"));
}

#[test]
fn mcp_rejects_unknown_keys_values_and_bad_limits() {
    for text in [
        "[mcp]\nunknown = 1\n",
        "[mcp.servers.a]\ncommand = 'x'\nunknown = 1\n",
        "[mcp.servers.a]\ncommand = 'x'\ntimeout = 1000\n",
    ] {
        let error = mcp_error(text);
        assert!(error.contains("unknown field"), "{text}: {error}");
    }
    for approval in ["maybe", "auto"] {
        let error = mcp_error(&format!(
            "[mcp.servers.a]\ncommand = 'x'\napproval = '{approval}'\n"
        ));
        assert!(
            error.contains(&format!("unknown variant `{approval}`")),
            "{error}"
        );
    }
    let error = mcp_error("[mcp.servers.a]\ncommand = 'x'\nsites = 'true'\n");
    assert!(error.contains("expected a boolean"), "{error}");
    for (text, expected) in [
        (
            "[mcp]\nmax_mounted = 0\n",
            "mcp.max_mounted must be greater than zero",
        ),
        (
            "[mcp]\nmax_result_chars = 0\n",
            "mcp.max_result_chars must be greater than zero",
        ),
        (
            "[mcp]\ncall_timeout_seconds = 0\n",
            "mcp.call_timeout_seconds must be a positive number of seconds within range",
        ),
        (
            "[mcp]\nidle_minutes = 18446744073709551615\n",
            "mcp.idle_minutes must be a nonnegative number of whole minutes within range",
        ),
        (
            "[mcp.servers.a]\ncommand = 'x'\nmax_tools = 0\n",
            "MCP server 'a': max_tools: must be greater than zero",
        ),
        (
            "[mcp.servers.a]\ncommand = 'x'\nstartup_timeout_seconds = 0\n",
            "MCP server 'a': startup_timeout_seconds: must be a positive number of seconds within range",
        ),
        (
            "[mcp.servers.a]\ncommand = 'x'\ncall_timeout_seconds = 0\n",
            "MCP server 'a': call_timeout_seconds: must be a positive number of seconds within range",
        ),
    ] {
        assert_eq!(mcp_error(text), expected, "{text}");
    }
}

#[test]
fn telegram_enabled_token_and_api_base_follow_the_same_startup_rules() {
    use crate::test_support::TOKEN;

    let disabled = format!("{MINIMAL}[telegram]\nenabled = false\n");
    let setup = parse(&disabled, false).unwrap().telegram.unwrap();
    assert!(!setup.enabled);
    assert!(setup.client_config().is_none());
    let error = parse_error(&disabled, true);
    assert_eq!(
        error,
        "Telegram 已在配置中停用（telegram.enabled = false）。在桌面应用中启用它，或删除这一行后再运行。"
    );
    assert!(!error.contains(TOKEN));

    let invalid = parse_error(&format!("{MINIMAL}[telegram]\nenabled = '{TOKEN}'"), false);
    assert!(!invalid.contains(TOKEN));
    assert!(invalid.contains("telegram.enabled"));

    let enabled = format!("{MINIMAL}[telegram]\ntoken = '${{BOT}}'\napi_base = '${{BOT_BASE}}'\n");
    let parsed = Config::parse_with(
        &enabled,
        &Path::new(CONFIG_DIR).join("config.toml"),
        true,
        &|name| match name {
            "BOT" => Some(TOKEN.into()),
            "BOT_BASE" => Some("http://127.0.0.1:8000/bot-api".into()),
            _ => None,
        },
    )
    .unwrap();
    let settings = parsed.telegram.unwrap();
    assert!(settings.enabled);
    assert_eq!(
        settings.client_config().unwrap().api_base,
        "http://127.0.0.1:8000/bot-api"
    );

    for base in [
        "file:///tmp/api",
        "/tmp/api",
        "http://127.0.0.1/?token=fake",
        "https://name:test@localhost",
    ] {
        let error = parse_error(
            &format!("{disabled}token = '{TOKEN}'\napi_base = '{base}'"),
            false,
        );
        assert!(error.contains("API base"));
        assert!(!error.contains(TOKEN) && !error.contains(base));
    }
}

#[test]
fn file_rules_are_validated_even_when_file_tools_are_disabled() {
    for field in ["allow", "ask"] {
        for malformed in [
            "",
            "notes.txt",
            "~other/private",
            "/tmp/**/doc",
            "/tmp/*.txt",
        ] {
            let text = format!("{MINIMAL}[files]\nenabled = false\n{field} = [{malformed:?}]");
            assert!(parse_error(&text, false).contains(&format!("files.{field}[0]")));
        }
    }
    let text = format!("{MINIMAL}[files]\nallow = ['~/work/**']\nask = ['~/fixture']");
    let config = Config::parse_with(&text, Path::new("/tmp/test.toml"), false, &|key| {
        (key == "HOME").then(|| HOME.into())
    })
    .unwrap();
    assert_eq!(config.local_policy.file_rules.allow.len(), 1);
    assert_eq!(config.local_policy.file_rules.ask.len(), 1);
}

#[test]
fn configured_typesafe_shell_builds_a_single_stage_judge() {
    let config = parse_shell(
        "[shell]\nprovider = 'typesafe'\nmodel = 'jev-fixture'",
        &|key| (key == "HOME").then(|| HOME.into()),
    )
    .unwrap();
    let main: std::sync::Arc<dyn cortana_core::Model> =
        std::sync::Arc::new(OpenAiModel::new(config.openai.clone()).unwrap());
    let (_, policy) = crate::build_shell_config(
        config.shell.unwrap(),
        config.local_policy,
        &config.openai,
        &main,
    )
    .unwrap();
    assert!(matches!(
        policy.judge,
        Some(crate::policy::AutoJudge::Single(_))
    ));
}

#[test]
fn lark_command_defaults_timezones_and_expansion_match_the_host() {
    assert_eq!(Command::parse(&["lark".into()]).unwrap().0, Command::Lark);
    assert!(matches!(
        Command::parse(&["lark".into(), "--help".into()]).unwrap().0,
        Command::Help(_)
    ));
    assert!(parse(MINIMAL, false).unwrap().lark.is_none());
    let setup = parse(&format!("{MINIMAL}[lark]\n"), false)
        .unwrap()
        .lark
        .unwrap();
    assert!(setup.enabled);
    let defaults = LarkConfig::default();
    assert_eq!(
        setup.config,
        LarkConfig {
            data_dir: std::path::absolute(Path::new(CONFIG_DIR).join("lark")).unwrap(),
            ..defaults
        }
    );
    let lookup = |key: &str| match key {
        "HOME" => Some(HOME.into()),
        "LARK_BIN" => Some("lark-tools".into()),
        _ => None,
    };
    let text = format!(
        "timezone = '-03:30'\ndata_dir = 'data'\n{MINIMAL}[lark]\nenabled=false\ncommand='~/${{LARK_BIN}}/lark-cli'\nmin_confidence=0.95\nmax_auto_replies_per_chat_6h=0\n"
    );
    let config = Config::parse_with(
        &text,
        &Path::new(CONFIG_DIR).join("config.toml"),
        false,
        &lookup,
    )
    .unwrap();
    let lark = config.lark.unwrap();
    assert!(!lark.enabled);
    assert_eq!(lark.command, "~/${LARK_BIN}/lark-cli");
    assert_eq!(
        lark.config.command,
        Path::new(HOME).join("lark-tools/lark-cli")
    );
    assert_eq!(
        lark.config.data_dir,
        std::path::absolute(Path::new(CONFIG_DIR).join("data/lark")).unwrap()
    );
    assert_eq!(lark.config.timezone_offset_secs, -12600);
    assert_eq!(lark.config.min_confidence, 0.95);
    assert_eq!(lark.config.max_auto_replies_per_chat_6h, 0);
}

#[test]
fn lark_settings_fail_closed_on_invalid_intervals_sizes_prefix_and_fields() {
    for invalid in [
        "poll_interval_secs=9",
        "full_poll_interval_secs=29",
        "fast_poll_chats=0",
        "max_chats=0",
        "poll_concurrency=0",
        "poll_concurrency=17",
        "lookback_hours=0",
        "overlap_secs=-1",
        "max_auto_replies_per_chat_6h=-1",
        "min_confidence=-0.1",
        "min_confidence=1.1",
        "min_confidence=nan",
        "pre_send_min_interval_secs=-1",
        "max_attachment_bytes=0",
        "cli_timeout_secs=0",
        "doc_cache_ttl_secs=-1",
        "identity_prefix='  '",
        "identity_prefix=\"line\\nbreak\"",
        "identity_prefix=\"\\u202e text\"",
        "command='  '",
        "command='${CORTANA_TEST_LARK_DOES_NOT_EXIST}'",
        "not_a_setting=true",
    ] {
        let text = format!("{MINIMAL}[lark]\n{invalid}\n");
        assert!(parse(&text, false).is_err(), "{invalid}");
    }
}

#[test]
fn codex_is_optional_independent_and_rejects_sandbox_bypasses() {
    assert!(parse(MINIMAL, false).unwrap().codex.is_none());
    let default = parse(&format!("{MINIMAL}[codex]"), false).unwrap();
    assert_eq!(default.codex_approval, ClaudeCodeApproval::Auto);
    let code = default.codex.unwrap();
    assert_eq!(code.command, Path::new("codex"));
    assert!(code.args.is_empty());
    assert_eq!(
        code.sessions_path,
        Path::new(CONFIG_DIR).join("codex-sessions.json")
    );
    let config = parse(&format!("data_dir='custom'\n{MINIMAL}[claude_code]\napproval='auto'\n[codex]\napproval='ask'\ncommand='bin/codex'\nargs=['--model','fake']"),false).unwrap();
    assert_eq!(config.claude_code_approval, ClaudeCodeApproval::Auto);
    assert_eq!(config.codex_approval, ClaudeCodeApproval::Ask);
    assert_eq!(config.openai.model, "example-model");
    let code = config.codex.unwrap();
    assert_eq!(code.command, std::path::absolute("bin/codex").unwrap());
    assert_eq!(code.args, ["--model", "fake"]);
    assert_eq!(
        code.sessions_path,
        Path::new(CONFIG_DIR).join("custom/codex-sessions.json")
    );
    for bad in [
        "command=''",
        "command='  '",
        "approval='allow'",
        "unknown=1",
        "args=['--dangerously-bypass-approvals-and-sandbox']",
        "args=['--yolo']",
        "args=['--yolo=true']",
    ] {
        assert!(
            parse(&format!("{MINIMAL}[codex]\n{bad}"), false).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn code_agent_preference_is_optional_and_only_falls_back_on_disable() {
    use CodeAgentId::{ClaudeCode, Codex};
    for (sections, configured, effective) in [
        ("", None, None),
        (
            "[code_agent]\n[claude_code]\n[codex]",
            None,
            Some(ClaudeCode),
        ),
        ("[codex]", None, Some(Codex)),
        ("[code_agent]\ndefault='codex'", Some(Codex), None),
        (
            "[code_agent]\ndefault='codex'\n[claude_code]",
            Some(Codex),
            Some(ClaudeCode),
        ),
        (
            "[code_agent]\ndefault='claude_code'\n[codex]",
            Some(ClaudeCode),
            Some(Codex),
        ),
        (
            "[code_agent]\ndefault='codex'\n[claude_code]\n[codex]\ncommand='missing-codex'",
            Some(Codex),
            Some(Codex),
        ),
    ] {
        let config = parse(&format!("{MINIMAL}{sections}"), false).unwrap();
        assert_eq!(config.configured_default, configured, "{sections}");
        assert_eq!(
            config.code_agent_policy().effective_default(),
            effective,
            "{sections}"
        );
    }
    for invalid in [
        "default='claude'",
        "default='Codex'",
        "default=42",
        "other='codex'",
    ] {
        let error = parse_error(&format!("{MINIMAL}[code_agent]\n{invalid}"), false);
        assert!(error.contains("code_agent"), "{error}");
        if invalid.starts_with("default='") {
            assert!(
                error.contains("claude_code") && error.contains("codex"),
                "{error}"
            );
        }
    }
}
