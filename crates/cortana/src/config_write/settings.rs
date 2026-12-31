//! One-shot editor used by the desktop even before a host can start.
//! The host's live channel settings stay on the verified channel_update path.

use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use cortana_core::BoxError;
use cortana_provider_openai::OpenAiModel;
use serde::Deserialize;
use serde_json::{Value as Json, json};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

use super::{ChannelError as Error, atomic_write, document, lock, parse, revision, source};
use crate::config::{DEFAULT_PERSONA, ShellApproval};

const MISSING: &str = "missing";
const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read,
    Save { revision: String, edits: Vec<Edit> },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Edit {
    Set { path: Vec<String>, value: Json },
    Rename { rename_server: String, to: String },
}

/// Accept a single JSON request over stdin. Do not log the input or parser diagnostics.
pub(crate) fn run(path: &Path) -> Result<(), BoxError> {
    let mut input = Vec::new();
    io::stdin().take(LIMIT + 1).read_to_end(&mut input)?;
    let result = if input.len() as u64 > LIMIT {
        Err(Error::invalid("本次修改超过了 4 MiB。"))
    } else {
        serde_json::from_slice(&input)
            .map_err(|_| Error::invalid("设置请求格式无效。"))
            .and_then(|request| handle(path, request))
    };
    let response = match result {
        Ok(snapshot) => json!({"ok": true, "snapshot": snapshot}),
        Err(error) => json!({"ok": false, "code": error.code, "error": error.message}),
    };
    serde_json::to_writer(io::stdout().lock(), &response)?;
    Ok(())
}

fn read(path: &Path) -> Result<(String, String), Error> {
    match fs::read(path) {
        Ok(bytes) => Ok((source(&bytes)?.to_owned(), revision(&bytes))),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            Ok((String::new(), MISSING.into()))
        }
        Err(_) => Err(Error::io()),
    }
}

fn handle(path: &Path, request: Request) -> Result<Json, Error> {
    let Request::Save {
        revision: expected,
        edits,
    } = request
    else {
        let (text, version) = read(path)?;
        return snapshot(path, &text, &version, false);
    };
    if edits.is_empty() {
        return Err(Error::invalid("没有需要保存的更改。"));
    }
    if expected == MISSING
        && let Some(parent) = path.parent()
    {
        cortana_platform::private_dir(parent).map_err(|_| Error::io())?;
    }
    // Follow a symlink to a real file, never replace the link or a dangling target.
    let target = if expected == MISSING {
        path.parent()
            .and_then(|dir| dir.canonicalize().ok())
            .zip(path.file_name())
            .map(|(dir, name)| dir.join(name))
            .ok_or_else(Error::io)?
    } else {
        path.canonicalize().map_err(|_| Error::conflict())?
    };
    let _lock = lock(&target)?;
    let (old, current) = read(&target)?;
    if expected != current {
        return Err(Error::conflict());
    }
    let mut doc = document(&old)?.into_mut();
    // An implicit [mcp] may only exist because of one server. Removing the
    // server or a last dotted field must not disable its parent tool.
    let mut enabled =
        ["mcp", "shell", "claude_code", "codex", "dsh"].map(|key| (key, doc.contains_key(key)));
    for edit in edits {
        if let Edit::Set { path, value } = &edit
            && let [section] = path.as_slice()
            && let Some((_, present)) = enabled.iter_mut().find(|(key, _)| *key == section)
        {
            *present = !value.is_null();
        }
        apply(&mut doc, edit)?;
    }
    let mut next = doc.to_string();
    let rendered = document(&next)?;
    let missing_sections: Vec<_> = enabled
        .into_iter()
        .filter_map(|(name, present)| (present && !rendered.contains_key(name)).then_some(name))
        .collect();
    for name in missing_sections {
        next.push_str(&format!("\n[{name}]\n"));
    }
    if old.contains("\r\n") && !old.replace("\r\n", "").contains('\n') {
        next = next.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    let updated = snapshot(path, &next, &revision(next.as_bytes()), true)?;
    // External text editors may not use the sidecar lock.
    if read(path)?.1 != expected
        || (expected != MISSING && path.canonicalize().ok().as_ref() != Some(&target))
    {
        return Err(Error::conflict());
    }
    atomic_write(&target, next.as_bytes()).map_err(|_| Error::io())?;
    Ok(updated)
}

// Validate with the real loaders, without making inference requests, invoking
// commands, taking a lease, creating a transcript database or opening MCP storage.
fn validate(path: &Path, text: &str) -> Result<(), Error> {
    let config = parse(path, text.as_bytes())?;
    if config.data_dir.exists() && !config.data_dir.is_dir() {
        return Err(Error::invalid("数据目录指向了文件，请选择一个目录。"));
    }
    if let Some(mcp) = config.mcp {
        mcp.validate()
            .map_err(|_| Error::invalid("请检查 MCP 服务器地址、请求头和 OAuth 回调地址。"))?;
    }
    if let Some(shell) = config.shell
        && let ShellApproval::Auto(Some(judge)) = shell.approval
    {
        crate::build_configured_judge(judge)
            .map_err(|_| Error::invalid("请检查 Shell 审批模型的地址和密钥。"))?;
    }
    OpenAiModel::new(config.openai)
        .map_err(|_| Error::invalid("请检查主模型的接口地址、密钥和附加参数。"))?;
    OpenAiModel::new(config.compact.openai)
        .map_err(|_| Error::invalid("请检查压缩模型的接口地址、密钥和附加参数。"))?;
    Ok(())
}

fn editable(key: &str) -> bool {
    matches!(
        key,
        "bypass"
            | "system_prompt"
            | "data_dir"
            | "max_steps"
            | "timezone"
            | "model"
            | "topic"
            | "sleep"
            | "files"
            | "shell"
            | "code_agent"
            | "claude_code"
            | "codex"
            | "dsh"
            | "mcp"
    )
}

fn snapshot(path: &Path, text: &str, version: &str, saving: bool) -> Result<Json, Error> {
    let mut table = text.parse::<toml::Table>().map_err(|_| {
        document(text)
            .err()
            .unwrap_or_else(|| Error::invalid("无法读取配置表。"))
    })?;
    let issue = match validate(path, text) {
        Err(error) if saving => return Err(error),
        Err(error) if version != MISSING => Some(error.message),
        _ => None,
    };
    // Read only the owner's literal fields, never resolved credentials, process
    // variables, the channel sections or the rest of the runtime configuration.
    table.retain(|key, _| editable(key));
    let mut settings =
        serde_json::to_value(table).map_err(|_| Error::invalid("无法读取配置项。"))?;
    redact(&mut settings);
    Ok(json!({
        "revision": version, "settings": settings, "default_prompt": DEFAULT_PERSONA, "issue": issue
    }))
}

fn sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    [
        "api_key",
        "apikey",
        "password",
        "credential",
        "secret",
        "authorization",
        "private_key",
        "access_token",
        "refresh_token",
        "auth_token",
        "bearer_token",
    ]
    .iter()
    .any(|part| key.contains(part))
        || key == "token"
        || key.ends_with("_token")
}

// A credential flag can take its value in the next argument. Treat such a list
// as a unit so that editing or reordering other entries cannot unmask a value.
fn sensitive_args(value: &Json) -> bool {
    value.as_array().is_some_and(|args| {
        args.iter().filter_map(Json::as_str).any(|arg| {
            let name = arg
                .trim_start_matches('-')
                .split(['=', ':', ' '])
                .next()
                .unwrap_or("");
            sensitive(name)
                || arg.to_ascii_lowercase().contains("bearer ")
                || (arg.contains("://") && (arg.contains('@') || arg.contains('?')))
        })
    })
}

fn redact(value: &mut Json) {
    match value {
        Json::Object(fields) => {
            for (name, value) in fields {
                if name == "servers"
                    && let Some(servers) = value.as_object_mut()
                {
                    // Server names are owner-chosen identifiers, including "env" or "token".
                    servers.values_mut().for_each(redact);
                } else if sensitive(name) || name == "args" && sensitive_args(value) {
                    *value = Json::Null;
                } else if matches!(name.as_str(), "env" | "headers") {
                    if let Some(fields) = value.as_object_mut() {
                        for field in fields.values_mut() {
                            *field = Json::Null;
                        }
                    } else {
                        *value = Json::Null;
                    }
                } else if matches!(name.as_str(), "url" | "base_url" | "redirect_uri")
                    && value
                        .as_str()
                        .is_some_and(|s| s.contains('@') || s.contains('?'))
                {
                    *value = Json::Null;
                } else {
                    redact(value);
                }
            }
        }
        Json::Array(items) => items.iter_mut().for_each(redact),
        _ => (),
    }
}

fn malformed() -> Error {
    Error::invalid("无法修改此配置项，请检查配置层级和字段类型。")
}

// In toml_edit, comments before an assignment belong to its key. Remove only
// the assignment itself so that a field reset cannot erase the file header.
fn remove_assignment(doc: &mut DocumentMut, path: &[String]) -> Result<bool, Error> {
    let mut rendered = doc.to_string();
    let source = document(&rendered)?;
    let mut item = source.as_item();
    for key in path {
        if item.is_inline_table() {
            return Ok(false);
        }
        let Some(next) = item.get(key) else {
            return Ok(true);
        };
        item = next;
    }
    // The Code Agent preference and LayerFS tables have no bare-header enablement semantics.
    // Removing empty headers like an assignment also preserves the header comments.
    let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
    let empty_preference = matches!(
        path_refs.as_slice(),
        ["code_agent"] | ["code_agent", "layerfs"]
    ) && item.as_table().is_some_and(Table::is_empty);
    let Some(span) = item.span().filter(|_| item.is_value() || empty_preference) else {
        return Ok(false);
    };
    let start = rendered[..span.start].rfind('\n').map_or(0, |at| at + 1);
    let end = super::line_end(&rendered, span.end);
    let with_comment = rendered[span.end..end].trim_start().starts_with('#');
    rendered.replace_range(start..if with_comment { span.end } else { end }, "");
    *doc = document(&rendered)?.into_mut();
    Ok(true)
}

fn apply(doc: &mut DocumentMut, edit: Edit) -> Result<(), Error> {
    let (path, value) = match edit {
        Edit::Set { path, value } => (path, value),
        Edit::Rename { rename_server, to } => {
            let servers = doc
                .get_mut("mcp")
                .and_then(|item| item.get_mut("servers"))
                .and_then(Item::as_table_like_mut)
                .ok_or_else(malformed)?;
            if servers.contains_key(&to) || to.parse::<cortana_mcp::ServerName>().is_err() {
                return Err(Error::invalid("服务器名称无效或已存在。"));
            }
            let item = servers.remove(&rename_server).ok_or_else(malformed)?;
            servers.insert(&to, item);
            return Ok(());
        }
    };
    // A whole-table edit and a single-field edit have the same semantics.
    // Apply both through the field path to retain any existing decorations.
    let (path, value) = match value {
        Json::Object(mut fields)
            if path == ["code_agent"] && fields.len() == 1 && fields.contains_key("default") =>
        {
            (
                vec!["code_agent".into(), "default".into()],
                fields.remove("default").unwrap(),
            )
        }
        Json::Null
            if path == ["code_agent"]
                && doc
                    .get("code_agent")
                    .and_then(Item::as_table_like)
                    .is_some_and(|table| table.iter().all(|(k, _)| k == "default")) =>
        {
            (vec!["code_agent".into(), "default".into()], Json::Null)
        }
        value => (path, value),
    };
    let clear_code_agent = path.first().map(String::as_str) == Some("code_agent")
        && path.len() >= 2
        && value.is_null();
    set_field(doc, &path, value)?;
    if clear_code_agent {
        if path.len() >= 3
            && path[1] == "layerfs"
            && doc
                .get("code_agent")
                .and_then(|item| item.get("layerfs"))
                .and_then(Item::as_table_like)
                .is_some_and(|table| table.is_empty())
        {
            remove_assignment(doc, &["code_agent".into(), "layerfs".into()])?;
        }
        if doc
            .get("code_agent")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.is_empty())
        {
            remove_assignment(doc, &["code_agent".into()])?;
        }
    }
    Ok(())
}

fn set_field(doc: &mut DocumentMut, path: &[String], value: Json) -> Result<(), Error> {
    let (key, parents) = path.split_last().ok_or_else(malformed)?;
    if !editable(&path[0])
        || path.len() > 5
        || path
            .iter()
            .any(|k| k.is_empty() || k.contains(char::is_control))
    {
        return Err(malformed());
    }
    if value.is_null() && remove_assignment(doc, path)? {
        return Ok(());
    }
    let mut item = doc.as_item_mut();
    for parent in parents {
        let inline = item.is_inline_table();
        let table = item.as_table_like_mut().ok_or_else(malformed)?;
        if !table.contains_key(parent) {
            if value.is_null() {
                return Ok(());
            }
            let child = if inline {
                Item::Value(Value::InlineTable(InlineTable::new()))
            } else {
                let mut child = Table::new();
                child.set_implicit(true);
                child.set_dotted(table.is_dotted());
                Item::Table(child)
            };
            table.insert(parent, child);
        }
        item = table.get_mut(parent).ok_or_else(malformed)?;
    }
    let inline = item.is_inline_table();
    let table = item.as_table_like_mut().ok_or_else(malformed)?;
    if value.is_null() {
        table.remove(key);
    } else if !inline
        && value.as_object().is_some_and(|object| object.is_empty())
        && !parents.iter().any(|k| k == "extra")
    {
        // An explicit empty section enables a coding agent, Shell or MCP.
        if !table.contains_key(key) {
            table.insert(key, Item::Table(Table::new()));
        }
    } else {
        let mut replacement = to_value(value)?;
        if let Some(old) = table.get_mut(key) {
            if let Some(old) = old.as_value() {
                *replacement.decor_mut() = old.decor().clone();
            }
            *old = Item::Value(replacement);
        } else {
            table.insert(key, Item::Value(replacement));
        }
    }
    Ok(())
}

fn to_value(value: Json) -> Result<Value, Error> {
    match value {
        Json::Bool(b) => Ok(Value::from(b)),
        Json::String(s) => Ok(Value::from(s)),
        Json::Number(n) if n.is_f64() => Ok(Value::from(n.as_f64().ok_or_else(malformed)?)),
        Json::Number(n) => Ok(Value::from(n.as_i64().ok_or_else(malformed)?)),
        Json::Array(values) => {
            let mut array = Array::new();
            for item in values {
                array.push(to_value(item)?);
            }
            Ok(Value::Array(array))
        }
        Json::Object(fields) => {
            let mut pairs = InlineTable::new();
            for (name, item) in fields {
                pairs.insert(&name, to_value(item)?);
            }
            Ok(Value::InlineTable(pairs))
        }
        Json::Null => Err(Error::invalid("附加参数中不支持 null。")),
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
