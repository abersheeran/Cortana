use std::os::unix::fs::symlink;

use serde_json::{Value as Json, json};

use super::*;
use crate::test_support::{TOKEN, Temp, USER};

fn golden() -> String {
    format!(
        r#"# Owner configuration
data_dir = "runtime"
timezone = "+08:00"
max_steps = 23

[model] # loopback-only fixture
name = "scripted"
base_url = "http://127.0.0.1:10100/v1"
api_key = "TEST-model-placeholder"

[model.extra]
temperature = 0.4

# Topic preferences
[topic]
context_tokens = 5000  # leave this comment

[sleep]
idle_minutes = 0

[telegram]
token  = '{TOKEN}' # keep the credential line
allowed_users   = [{USER}] # replace only the list

[claude_code]

# Shell preferences
[shell]  # an explicit table
approval = 'ask'
env = {{ EXAMPLE = '${{CORTANA_TEST_UNSET:-fallback}}' }}

# An implicit parent table
[mcp.servers.edge]
command = '/usr/bin/false' # offline fixture
args = ['${{CORTANA_TEST_UNSET:-fixture}}']

"#
    )
}

fn request(path: &Path, fields: Json) -> Update {
    let mut value = json!({"name": "telegram", "revision": read(path).revision});
    value
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

fn present_files(path: &Path) -> Vec<String> {
    let mut names = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn golden_update_preserves_the_document_and_tightens_permissions_through_a_symlink() {
    let dir = Temp::new();
    let real_dir = dir.0.join("real");
    fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("owner.toml");
    let alias = dir.0.join("config.toml");
    let text = golden();
    fs::write(&real, &text).unwrap();
    fs::set_permissions(&real, Permissions::from_mode(0o644)).unwrap();
    symlink(&real, &alias).unwrap();

    let edit = request(
        &alias,
        json!({"settings": {"allowed_users": [USER, 100000003]}}),
    );
    let prepared = prepare(&alias, edit).unwrap();
    assert!(!prepared.verify_token);
    let revision = prepared.commit(&alias).unwrap();
    assert_eq!(revision, read(&alias).revision.unwrap());
    assert_ne!(revision, super::revision(text.as_bytes()));
    assert_eq!(
        fs::read_to_string(&real).unwrap(),
        text.replace(
            &format!("allowed_users   = [{USER}]"),
            &format!("allowed_users   = [{USER}, 100000003]"),
        )
    );
    assert!(fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(present_files(&real_dir), ["owner.toml", "owner.toml.lock"]);
    let parsed = Config::load(&alias, false).unwrap();
    assert_eq!(parsed.max_steps, Some(23));
    assert_eq!(parsed.telegram.unwrap().token.as_deref(), Some(TOKEN));
}

#[test]
fn enabled_is_removed_on_enable_and_false_is_written_on_disable() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    let original = golden();
    fs::write(&path, &original).unwrap();
    let disabled = prepare(&path, request(&path, json!({"enabled": false}))).unwrap();
    assert!(!disabled.telegram.as_ref().unwrap().enabled);
    disabled.commit(&path).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        original.replace(
            "# replace only the list\n",
            "# replace only the list\nenabled = false\n"
        )
    );
    let enabled = prepare(&path, request(&path, json!({"enabled": true}))).unwrap();
    enabled.commit(&path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn update_can_create_telegram_remove_the_base_and_keep_an_expanded_token() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    fs::write(&path, "[model]\nname = 'scripted'").unwrap();
    let edit = request(
        &path,
        json!({"settings": {
            "token": format!("${{CORTANA_TEST_BOT:-{TOKEN}}}"), "api_base": "http://127.0.0.1:18000"
        }}),
    );
    let prepared = prepare(&path, edit).unwrap();
    assert!(prepared.verify_token);
    prepared.commit(&path).unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("[telegram]\n"));
    let edit = request(&path, json!({"settings": {"api_base": null}}));
    let prepared = prepare(&path, edit).unwrap();
    assert!(!prepared.verify_token);
    prepared.commit(&path).unwrap();
    let saved = read(&path).telegram.unwrap().unwrap();
    assert!(saved.enabled);
    assert!(saved.api_base.is_none());
    assert_eq!(saved.token.as_deref(), Some(TOKEN));
}

#[test]
fn conflicts_and_invalid_candidates_preserve_all_bytes_and_redact_values() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    let original = golden();
    fs::write(&path, &original).unwrap();
    let err = |result: Result<Prepared, ChannelError>| result.err().expect("edit should fail");
    let bad = err(prepare(
        &path,
        request(&path, json!({"settings": {"token": ""}})),
    ));
    assert_eq!(bad.code, "invalid");
    assert!(!bad.to_string().contains(TOKEN));
    let bad = err(prepare(
        &path,
        request(
            &path,
            json!({"settings": {
                "api_base": format!("file:///{TOKEN}")
            }}),
        ),
    ));
    assert_eq!(bad.code, "invalid");
    assert!(!bad.to_string().contains(TOKEN));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let edit = request(&path, json!({"enabled": false}));
    let staged = prepare(&path, request(&path, json!({"enabled": false}))).unwrap();
    let changed = format!("{original}# changed externally\n");
    fs::write(&path, &changed).unwrap();
    assert_eq!(err(prepare(&path, edit)).code, "revision_conflict");
    assert_eq!(staged.commit(&path).unwrap_err().code, "revision_conflict");
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);

    let wrong = format!("{original}\n[unterminated\nsecret = '{TOKEN}'\n");
    fs::write(&path, &wrong).unwrap();
    let error = read(&path).telegram.err().unwrap();
    assert!(error.message.contains("行") && !error.message.contains(TOKEN));
    assert_eq!(fs::read_to_string(&path).unwrap(), wrong);
    assert_eq!(present_files(&dir.0), ["config.toml", "config.toml.lock"]);
}

#[test]
fn a_failed_rename_removes_the_temporary_file() {
    let dir = Temp::new();
    let existing = dir.0.join("config.toml");
    fs::create_dir(&existing).unwrap();
    assert!(atomic_write(&existing, TOKEN.as_bytes()).is_err());
    assert_eq!(present_files(&dir.0), ["config.toml"]);
}

#[test]
fn removing_a_field_preserves_its_comments_and_mixed_line_endings() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    let text = format!(
        "[model]\r\nname = 'scripted'\n\n[telegram]\r\ntoken = '{TOKEN}'\n\r\n# Switch comment\nenabled = false  # Inline note\r\n\n[claude_code]"
    );
    fs::write(&path, &text).unwrap();
    let edit = prepare(&path, request(&path, json!({"enabled":true}))).unwrap();
    edit.commit(&path).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        text.replace("enabled = false", "")
    );
}

#[test]
fn updates_inline_and_dotted_telegram_sections_without_moving_other_settings() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    for (source, expected) in [
        (
            format!(
                "telegram = {{token = '{TOKEN}', allowed_users = []}} # config\r\n[model]\nname = 'scripted'"
            ),
            format!(
                "telegram = {{token = '{TOKEN}', allowed_users = [{USER}]}} # config\r\n[model]\nname = 'scripted'"
            ),
        ),
        (
            format!("telegram.token = '{TOKEN}'\nmax_steps = 101\n[model]\nname = 'scripted'"),
            format!(
                "telegram.token = '{TOKEN}'\ntelegram.allowed_users = [{USER}]\nmax_steps = 101\n[model]\nname = 'scripted'"
            ),
        ),
    ] {
        fs::write(&path, source).unwrap();
        let edit = prepare(
            &path,
            request(&path, json!({"settings":{"allowed_users":[USER]}})),
        )
        .unwrap();
        edit.commit(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

#[test]
fn lark_creation_and_targeted_edits_preserve_the_other_toml_sections() {
    let dir = Temp::new();
    let path = dir.0.join("config.toml");
    let original = golden();
    fs::write(&path, &original).unwrap();
    let update = |settings: Json, verify: Option<bool>| {
        let mut req = json!({"name":"lark","revision":read(&path).revision,"settings":settings});
        if let Some(verify) = verify {
            req["verify"] = json!(verify);
        }
        serde_json::from_value(req).unwrap()
    };

    let create = prepare(&path, update(json!({}), None)).unwrap();
    assert!(create.verify_lark && !create.verify_token);
    assert_eq!(create.lark.as_ref().unwrap().config.poll_interval_secs, 30);
    create.commit(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(&original));
    assert!(text.ends_with("[lark]\n"));
    let change = prepare(
        &path,
        update(
            json!({
                "command":"${CORTANA_TEST_LARK_BIN:-lark-cli}", "auto_reply":false,
                "poll_interval_secs":45, "never_auto_reply_chats":["oc_secret"]
            }),
            Some(false),
        ),
    )
    .unwrap();
    assert!(!change.verify_lark);
    change.commit(&path).unwrap();
    let saved = read(&path);
    assert_eq!(
        saved.telegram.unwrap().unwrap().allowed_users,
        [USER].into()
    );
    let lark = saved.lark.unwrap().unwrap();
    assert_eq!(lark.command, "${CORTANA_TEST_LARK_BIN:-lark-cli}");
    assert_eq!(lark.config.poll_interval_secs, 45);
    assert!(!lark.config.auto_reply);
    assert!(lark.config.never_auto_reply_chats.contains("oc_secret"));
    assert!(fs::read_to_string(&path).unwrap().starts_with(&original));
    assert!(prepare(&path, update(json!({"poll_interval_secs":11.5}), None)).is_err());
    assert!(
        prepare(
            &path,
            update(json!({"token":"does not belong in Lark"}), None)
        )
        .is_err()
    );
    let disable: Update =
        serde_json::from_value(json!({"name":"lark","revision":saved.revision,"enabled":false}))
            .unwrap();
    let disable = prepare(&path, disable).unwrap();
    assert!(!disable.verify_lark);
    disable.commit(&path).unwrap();
    assert!(!read(&path).lark.unwrap().unwrap().enabled);
}
