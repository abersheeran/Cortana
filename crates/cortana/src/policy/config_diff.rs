use std::collections::BTreeMap;

use cortana_core::ToolError;
use cortana_files::{ApprovalRequest, FileAction, FileSnapshot};
use toml::{Table, Value};

pub(super) enum ConfigEdit {
    Unchanged(FileSnapshot),
    Credentials,
}

pub(super) async fn inspect(request: &ApprovalRequest<'_>) -> Result<ConfigEdit, ToolError> {
    let path = request.resolved_path.to_owned();
    let action = match request.action {
        FileAction::Write { content } => (None, content.to_owned(), false),
        FileAction::Edit {
            old_text,
            new_text,
            replace_all,
        } => (Some(old_text.to_owned()), new_text.to_owned(), replace_all),
        FileAction::Read { .. } => unreachable!("config inspection is only for mutations"),
    };
    tokio::task::spawn_blocking(move || inspect_text(&path, action)).await?
}

fn inspect_text(
    path: &std::path::Path,
    (old_text, new_text, replace_all): (Option<String>, String, bool),
) -> Result<ConfigEdit, ToolError> {
    let snapshot = match FileSnapshot::read(path) {
        Ok(snapshot) => snapshot,
        Err(_) if old_text.is_none() => {
            return Ok(ConfigEdit::Credentials);
        }
        Err(error) => return Err(error),
    };
    let old = match &snapshot {
        FileSnapshot::Text(text) => text,
        FileSnapshot::Missing => "",
    };
    let proposed;
    let new = match old_text {
        None => &new_text,
        Some(old_text) => {
            match FileSnapshot::preview_edit(old, &old_text, &new_text, replace_all) {
                Ok(text) => {
                    proposed = text;
                    &proposed
                }
                // Preserve the execution crate's normal errors for invalid edits.
                Err(_) => return Ok(ConfigEdit::Unchanged(snapshot)),
            }
        }
    };
    Ok(if unchanged(old, new) {
        ConfigEdit::Unchanged(snapshot)
    } else {
        ConfigEdit::Credentials
    })
}

fn unchanged(old: &str, new: &str) -> bool {
    match (old.parse::<Table>(), new.parse::<Table>()) {
        (Ok(old), Ok(new)) => snapshot(&old) == snapshot(&new),
        _ => false,
    }
}

type Entries = BTreeMap<Vec<String>, Value>;

fn snapshot(root: &Table) -> Entries {
    let model_auth = root.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("model") && value.as_table().is_some_and(has_auth)
    });
    let mut entries = Entries::new();
    visit_table(root, &mut Vec::new(), model_auth, &mut entries);
    entries
}

fn is_header(key: &str) -> bool {
    ["token", "secret", "key", "auth"]
        .iter()
        .any(|needle| key.contains(needle))
}

fn is_oauth_auth(key: &str, value: &Value) -> bool {
    key == "auth"
        && value
            .as_str()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("oauth"))
}

fn has_auth(table: &Table) -> bool {
    table.iter().any(|(key, value)| {
        let key = key.to_ascii_lowercase();
        matches!(key.as_str(), "api_key" | "token")
            || is_oauth_auth(&key, value)
            || key == "headers"
                && value.as_table().is_some_and(|headers| {
                    headers
                        .keys()
                        .any(|name| is_header(&name.to_ascii_lowercase()))
                })
    })
}

fn visit_table(table: &Table, path: &mut Vec<String>, model_auth: bool, entries: &mut Entries) {
    // These settings can inherit the main model credential. Other tables use their own.
    let inherits = model_auth
        && matches!(
            (
                path.first().map(String::as_str),
                path.get(1).map(String::as_str),
                path.len()
            ),
            (Some("shell" | "topic"), _, 1) | (Some("topic"), Some("compact"), 2)
        );
    let credentialed = inherits || has_auth(table);
    for (key, value) in table {
        let normalized = key.to_ascii_lowercase();
        let protected = matches!(
            normalized.as_str(),
            "api_key" | "token" | "secret" | "password"
        ) || is_oauth_auth(&normalized, value)
            || (credentialed && matches!(normalized.as_str(), "base_url" | "api_base" | "url"))
            || path
                .last()
                .is_some_and(|parent| match parent.to_ascii_lowercase().as_str() {
                    "headers" => is_header(&normalized),
                    "env" => [
                        "api_key",
                        "token",
                        "secret",
                        "password",
                        "private_key",
                        "credential",
                    ]
                    .iter()
                    .any(|needle| normalized.contains(needle)),
                    _ => false,
                });
        // Preserve key locations, including case. Case-only renames can change the
        // application's effective settings or remove a case-sensitive env variable.
        path.push(key.clone());
        if protected {
            entries.insert(path.clone(), value.clone());
        } else {
            visit(value, path, model_auth, entries);
        }
        path.pop();
    }
}

fn visit(value: &Value, path: &mut Vec<String>, model_auth: bool, entries: &mut Entries) {
    match value {
        Value::Table(table) => visit_table(table, path, model_auth, entries),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                visit(item, path, model_auth, entries);
                path.pop();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_authentication_and_endpoints_are_credentials() {
        for field in ["url", "base_url", "api_base"] {
            let original = format!(
                "[mcp.servers.fixture]\ntype = 'http'\nAuth = 'oAuTh'\n{field} = 'https://fixture.invalid/mcp'\n"
            );
            assert!(!unchanged(
                &original,
                &original.replace("fixture.invalid", "other.invalid")
            ));
            let no_auth = original.replace("Auth = 'oAuTh'\n", "");
            assert!(!unchanged(&original, &no_auth));
            assert!(!unchanged(&no_auth, &original));
            assert!(unchanged(
                &no_auth,
                &no_auth.replace("fixture.invalid", "other.invalid")
            ));
            assert!(unchanged(
                &original,
                &format!("{original}enabled = false\n")
            ));
        }
    }

    #[test]
    fn detects_credentials_in_nested_tables_and_arrays_and_inherited_endpoints() {
        let old = r#"
persona = "original"
[model]
api_key = "dummy"
model = "model-a"
base_url = "https://fixture.invalid"
[shell]
base_url = "https://fixture.invalid"
[telegram]
token = "dummy"
api_base = "https://fixture.invalid"
[mcp.servers.fixture]
url = "https://fixture.invalid"
[mcp.servers.fixture.headers]
X-API-Key = "dummy"
[mcp.servers.fixture.env]
MY_PRIVATE_KEY = "dummy"
[[sample]]
secret = "dummy"
"#;
        for field in [
            "api_key",
            "base_url",
            "token",
            "api_base",
            "url",
            "X-API-Key",
            "MY_PRIVATE_KEY",
            "secret",
        ] {
            let index = old.find(&format!("{field} = ")).unwrap();
            let end = old[index..].find('\n').unwrap() + index;
            assert!(
                !unchanged(old, &format!("{}{}", &old[..index], &old[end..])),
                "{field}"
            );
        }
        assert!(!unchanged(
            old,
            &old.replace("fixture.invalid", "other.invalid")
        ));
        assert!(!unchanged(old, &old.replace("dummy", "different")));
        assert!(!unchanged(old, &format!("password = 'added'\n{old}")));
        assert!(!unchanged(old, "[invalid"));
        assert!(unchanged(
            old,
            &old.replace("original", "updated")
                .replace("model-a", "model-b")
        ));
        assert!(unchanged(
            old,
            &format!("{old}\n[files]\nenabled = false\n")
        ));
        assert!(unchanged(
            old,
            &old.replace("[shell]", "[shell]\nask = ['git push *']")
        ));
    }
}
