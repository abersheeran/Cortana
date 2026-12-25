#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;
use crate::test_support::Temp;

fn change(path: &Path, base: &Json, edits: Json) -> Result<Json, Error> {
    let request = json!({"action":"save", "revision":base["revision"], "edits":edits});
    handle(path, serde_json::from_value(request).unwrap())
}

#[test]
fn create_at_first_launch_and_validate_before_overwriting() {
    let temp = Temp::new();
    let path = temp.0.join(".cortana/config.toml");
    let missing = handle(&path, Request::Read).unwrap();
    assert_eq!(missing["revision"], MISSING);
    assert!(!path.exists());
    assert!(change(&path, &missing, json!([{"path":["max_steps"], "value":1}])).is_err());
    assert!(!path.exists());
    let edits = json!([
        {"path":["model", "name"], "value":"offline"},
        {"path":["model", "base_url"], "value":"http://127.0.0.1:1024/v1"},
        {"path":["model", "api_key"], "value":"fixture-private"},
        {"path":["model", "extra", "options"], "value":{"candidates":[1,true,{"text":"x"}]}},
        {"path":["topic", "compact", "timeout_secs"], "value":20},
        {"path":["sleep","idle_minutes"], "value":0},
        {"path":["system_prompt"], "value":"第一行\n第二行"},
        {"path":["files", "enabled"], "value":false},
        {"path":["shell"], "value":{}},
        {"path":["claude_code"], "value":{}},
        {"path":["mcp"], "value":{}}
    ]);
    let current = change(&path, &missing, edits.clone()).unwrap();
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!current.to_string().contains("fixture-private"));
    assert_eq!(current["settings"]["model"]["api_key"], Json::Null);
    assert_eq!(
        current["settings"]["model"]["extra"]["options"]["candidates"][2]["text"],
        "x"
    );
    assert_eq!(
        change(&path, &missing, edits).unwrap_err().code,
        "revision_conflict"
    );
    let original = fs::read(&path).unwrap();
    for (target, value) in [
        (json!(["model", "name"]), json!(" ")),
        (
            json!(["model", "base_url"]),
            json!("http://user:fixture-private@example.invalid/"),
        ),
        (json!(["model", "extra", "messages"]), json!([])),
        (json!(["model", "api_key"]), json!("fixture-private\n")),
        (json!(["topic", "compact", "timeout_secs"]), json!(0)),
        (json!(["topic", "context_tokens"]), json!(0)),
        (json!(["max_steps"]), json!(1)),
        (json!(["timezone"]), json!("+25:00")),
        (json!(["files", "enabled"]), json!("fixture-private")),
        (json!(["files", "unknown"]), json!(true)),
        (
            json!(["mcp", "servers", "bad"]),
            json!({"type":"http","url":"broken"}),
        ),
        (json!(["telegram", "token"]), json!("fixture-private")),
        (json!(["lark", "auto_reply"]), json!(true)),
        (
            json!(["shell", "env", "A"]),
            json!("${CORTANA_MISSING_SETTING_FOR_TEST}"),
        ),
    ] {
        let error = change(&path, &current, json!([{"path":target, "value":value}])).unwrap_err();
        assert!(!error.message.contains("fixture-private"));
        assert_eq!(fs::read(&path).unwrap(), original, "target {target}");
    }
}

#[test]
fn credentials_and_comments_survive_targeted_updates_and_renames() {
    let temp = Temp::new();
    #[cfg(unix)]
    let path = temp.0.join("current.toml");
    let real = temp.0.join("config.toml");
    let original = r#"# file comment
timezone = "+00:00"
[model] # keep section comment
name   = 'alpha'  # keep value comment
api_key = 'fixture-private-model'
[model.extra]
max_tokens = 512
nested = { token = 'fixture-private-extra' }
[topic]
judge_model = 'alternate'
[telegram]
enabled = false
api_base = 'http://127.0.0.1:1111'
[claude_code]
args = ['--api-key', 'fixture-private-arg']
[shell.env]
LOCAL = 'fixture-private-env'
[mcp.servers.env]
type = 'http'
url = 'https://example.invalid/mcp'
headers = { Authorization = 'Bearer fixture-private-header' }
[mcp.servers.notes]
enabled = false
command = 'fixture'
env = { EXAMPLE = 'fixture-private-mcp' }
"#;
    fs::write(&real, original).unwrap();
    #[cfg(windows)]
    let path = real.clone();
    #[cfg(unix)]
    symlink(&real, &path).unwrap();
    let base = handle(&path, Request::Read).unwrap();
    assert!(!base.to_string().contains("fixture-private"));
    assert!(base["settings"].get("telegram").is_none());
    assert_eq!(base["settings"]["claude_code"]["args"], Json::Null);
    assert_eq!(base["settings"]["mcp"]["servers"]["env"]["type"], "http");
    let saved = change(
        &path,
        &base,
        json!([
            {"path":["model","name"], "value":"beta"},
            {"path":["topic","judge_model"], "value":"light"},
            {"path":["mcp","servers","notes","args"], "value":["arg 1","arg 2"]},
            {"rename_server":"notes","to":"docs"},
            {"path":["shell","env","WITH.DOT"], "value":"fixture-private-new"},
            {"path":["timezone"], "value":null}
        ]),
    )
    .unwrap();
    assert!(!saved.to_string().contains("fixture-private"));
    let updated = fs::read_to_string(&real).unwrap();
    #[cfg(unix)]
    assert!(path.is_symlink());
    for line in [
        "# file comment",
        "[model] # keep section comment",
        "name   = \"beta\"  # keep value comment",
        "api_key = 'fixture-private-model'",
        "args = ['--api-key', 'fixture-private-arg']",
        "LOCAL = 'fixture-private-env'",
        "headers = { Authorization = 'Bearer fixture-private-header' }",
        "[mcp.servers.docs]",
        "env = { EXAMPLE = 'fixture-private-mcp' }",
        "api_base = 'http://127.0.0.1:1111'",
    ] {
        assert!(updated.contains(line), "lost {line}");
    }
    let changed = change(&path,&saved,json!([
        {"path":["model","api_key"], "value":null},
        {"path":["shell","env","LOCAL"], "value":null},
        {"path":["mcp","servers","env","headers","Authorization"], "value":"Bearer fixture-private-replacement"},
        {"path":["mcp","servers","docs"], "value":null}
    ])).unwrap();
    assert!(!changed.to_string().contains("fixture-private"));
    let text = fs::read_to_string(&real).unwrap();
    assert!(!text.contains("fixture-private-model"));
    assert!(!text.contains("fixture-private-mcp"));
    assert!(text.contains("fixture-private-replacement"));
    fs::write(&real, format!("{text}\n# external edit")).unwrap();
    let error = change(
        &path,
        &changed,
        json!([{"path":["model","name"],"value":"conflict"}]),
    )
    .unwrap_err();
    assert_eq!(error.code, "revision_conflict");
    assert!(
        fs::read_to_string(&real)
            .unwrap()
            .ends_with("# external edit")
    );
}

#[test]
fn resetting_the_last_field_keeps_implicit_tools_until_explicitly_removed() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    fs::write(&path, "model.name = 'a'\nshell.approval = 'ask'\nclaude_code.args = ['one']\n[mcp.servers.notes]\ncommand='notes'\n").unwrap();
    let base = handle(&path, Request::Read).unwrap();
    let saved = change(
        &path,
        &base,
        json!([
            {"path":["shell","approval"],"value":null},
            {"path":["claude_code","args"],"value":null},
            {"path":["mcp","servers","notes"],"value":null}
        ]),
    )
    .unwrap();
    for key in ["mcp", "shell", "claude_code"] {
        assert_eq!(saved["settings"][key], json!({}));
    }
    let removed = change(&path, &saved, json!([{"path":["mcp"],"value":null}])).unwrap();
    assert!(removed["settings"].get("mcp").is_none());
}

#[test]
fn supports_inline_and_dotted_tables_and_recoverable_validation_errors() {
    let temp = Temp::new();
    let path = temp.0.join("c.toml");
    for text in [
        "model = {name = 'model'}\n",
        "model.name = 'model'\n",
        "[model]\r\nname = 'model'\r\n",
    ] {
        fs::write(&path, text).unwrap();
        let before = handle(&path, Request::Read).unwrap();
        let after = change(
            &path,
            &before,
            json!([
                {"path":["model","extra","temperature"], "value":0.25},
                {"path":["model","api_key"], "value":"private"},
                {"path":["model","echo_reasoning"], "value":true}
            ]),
        )
        .unwrap();
        assert_eq!(after["settings"]["model"]["extra"]["temperature"], 0.25);
        assert_eq!(after["settings"]["model"]["echo_reasoning"], true);
        if text.contains('\r') {
            assert!(
                !fs::read_to_string(&path)
                    .unwrap()
                    .replace("\r\n", "")
                    .contains('\n')
            );
        }
    }
    fs::write(&path, "max_steps = 1\n[model]\nname = 'fixture'\n").unwrap();
    let repair = handle(&path, Request::Read).unwrap();
    assert!(repair["issue"].is_string());
    let fixed = change(&path, &repair, json!([{"path":["max_steps"],"value":2}])).unwrap();
    assert!(fixed["issue"].is_null());
    fs::write(&path, "[model]\napi_key = 'test-malformed\n").unwrap();
    let err = handle(&path, Request::Read).unwrap_err();
    assert!(err.message.contains("第 2 行"));
    assert!(!err.message.contains("test-malformed"));
}

#[test]
fn changing_codex_approval_preserves_hidden_args_and_other_sections_verbatim() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    let original = r#"# shared configuration
[model]
name = 'offline'
api_key = 'fixture-private-model' # keep

[claude_code]
approval = 'ask'

[codex] # local agent
command = '/opt/homebrew/bin/codex'
args = ['--api-key', 'fixture-private-codex'] # keep both arguments
approval = "auto" # once per request

[telegram]
enabled = false
api_base = 'http://127.0.0.1:1111'
"#;
    fs::write(&path, original).unwrap();
    let base = handle(&path, Request::Read).unwrap();
    let saved = change(
        &path,
        &base,
        json!([{"path":["codex","approval"], "value":"ask"}]),
    )
    .unwrap();
    for snapshot in [&base, &saved] {
        assert!(!snapshot.to_string().contains("fixture-private"));
        let settings = &snapshot["settings"];
        assert_eq!(settings["model"].get("api_key"), Some(&Json::Null));
        assert_eq!(settings["codex"].get("args"), Some(&Json::Null));
        assert_eq!(settings["codex"]["command"], "/opt/homebrew/bin/codex");
        assert_eq!(settings["claude_code"]["approval"], "ask");
        assert!(settings.get("telegram").is_none());
    }
    assert_eq!(base["settings"]["codex"]["approval"], "auto");
    assert_eq!(saved["settings"]["codex"]["approval"], "ask");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        original.replace("\"auto\"", "\"ask\"")
    );
}

#[test]
fn codex_survives_settings_saves_and_removal_of_last_dotted_key() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    fs::write(&path, "codex.approval = 'ask'\n[model]\nname='offline'\n").unwrap();
    let base = handle(&path, Request::Read).unwrap();
    let next = change(&path, &base, json!([{"path":["max_steps"],"value":3}])).unwrap();
    assert_eq!(next["settings"]["codex"]["approval"], "ask");
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("codex.approval = 'ask'")
    );
    let next = change(
        &path,
        &next,
        json!([{"path":["codex","approval"],"value":null}]),
    )
    .unwrap();
    assert_eq!(next["settings"]["codex"], json!({}));
    assert!(fs::read_to_string(&path).unwrap().contains("[codex]"));
    assert!(
        change(
            &path,
            &next,
            json!([{"path":["codex","args"],"value":["--yolo"]}])
        )
        .is_err()
    );
}

#[test]
fn code_agent_preference_round_trips_without_editing_agent_settings() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    let rest = r#"[model]
name = "offline"
[claude_code]
approval = "auto"
args = []
[codex]
args = ["--token", "fixture-secret"] # hidden
[telegram]
enabled = false
"#;
    fs::write(
        &path,
        format!("# header\n[code_agent] # preferred\n# note\ndefault = 'codex' # chosen\n{rest}"),
    )
    .unwrap();
    let initial = handle(&path, Request::Read).unwrap();
    assert_eq!(initial["settings"]["code_agent"]["default"], "codex");
    for value in [json!("unknown"), json!(true)] {
        let error = change(
            &path,
            &initial,
            json!([{"path":["code_agent","default"],"value":value}]),
        )
        .unwrap_err();
        assert!(error.message.contains("code_agent"), "{}", error.message);
    }
    let mut current = initial;
    for (edit, expected) in [
        (
            json!({"path":["code_agent","default"],"value":"claude_code"}),
            Some("claude_code"),
        ),
        (json!({"path":["code_agent","default"],"value":null}), None),
        (
            json!({"path":["code_agent"],"value":{"default":"codex"}}),
            Some("codex"),
        ),
        (json!({"path":["code_agent"],"value":null}), None),
        (
            json!({"path":["code_agent","default"],"value":"codex"}),
            Some("codex"),
        ),
    ] {
        current = change(&path, &current, json!([edit])).unwrap();
        let settings = &current["settings"];
        assert_eq!(settings["code_agent"]["default"].as_str(), expected);
        assert_eq!(settings.get("code_agent").is_some(), expected.is_some());
        assert_eq!(settings["claude_code"]["approval"], "auto");
        assert_eq!(settings["claude_code"]["args"], json!([]));
        assert_eq!(settings["codex"].get("args"), Some(&Json::Null));
        assert!(!current.to_string().contains("fixture-secret"));
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved.contains("[code_agent]"),
            expected.is_some(),
            "{saved}"
        );
        for item in [rest, "# header", "# preferred", "# note", "# chosen"] {
            assert!(saved.contains(item), "{saved}");
        }
    }
}

#[test]
fn reset_preference_cleans_up_inline_dotted_and_empty_sections() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    for syntax in [
        "code_agent = {default='codex'}",
        "code_agent.default='codex'",
        "[code_agent]",
        "[code_agent]\ndefault='codex'",
    ] {
        fs::write(&path, format!("model.name='local'\n{syntax}\n")).unwrap();
        let initial = handle(&path, Request::Read).unwrap();
        let after = change(
            &path,
            &initial,
            json!([{"path":["code_agent","default"],"value":null}]),
        )
        .unwrap();
        assert!(after["settings"].get("code_agent").is_none(), "{syntax}");
    }
}
