use std::{
    fmt::{self, Write as _},
    fs::{self, File},
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use toml_edit::{Array, Document, DocumentMut, Item, Table, Value};

use crate::config::{Config, LarkSetup, TelegramSetup};
use crate::lark::LARK;

pub(super) mod settings;

/// A protocol error with a redacted message and a stable code.
#[derive(Clone, Debug)]
pub(super) struct ChannelError {
    /// Machine-readable reason.
    pub code: &'static str,
    /// Human-readable diagnostic without configuration values.
    pub message: String,
}

impl ChannelError {
    /// Build a protocol error from a safe diagnostic and its code.
    pub(super) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Report a malformed request or a configuration that cannot be applied.
    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid", message)
    }

    fn conflict() -> Self {
        Self::new("revision_conflict", "配置文件已更改，请重新加载后再保存。")
    }

    fn io() -> Self {
        Self::new("io", "无法读写配置文件，请检查文件和目录的权限。")
    }
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChannelError {}

/// A targeted channel edit. Missing fields retain their existing values.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    /// Channel to update.
    pub name: String,
    /// Revision of the config the caller edited.
    pub revision: String,
    #[serde(default, deserialize_with = "supplied")]
    enabled: Option<bool>,
    #[serde(default)]
    settings: serde_json::Map<String, serde_json::Value>,
    /// Whether to verify a changed token or the Lark CLI before saving.
    #[serde(default, deserialize_with = "supplied")]
    pub verify: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramPatch {
    #[serde(default, deserialize_with = "supplied")]
    token: Option<String>,
    #[serde(default, deserialize_with = "supplied")]
    allowed_users: Option<Vec<i64>>,
    #[serde(default, deserialize_with = "supplied")]
    api_base: Option<Option<String>>,
}

type FieldEdit<'a> = (&'a str, Option<Option<Value>>);

fn lark_fields(
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<FieldEdit<'_>>, ChannelError> {
    use serde_json::Value as Json;
    let invalid = || ChannelError::invalid("飞书设置字段无效。");
    settings
        .iter()
        .map(|(key, value)| {
            // Only bare keys can be copied into the source document. The startup parser
            // validates the exact Lark fields and their types after applying the edit.
            if key.is_empty()
                || key == "enabled"
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return Err(invalid());
            }
            let value = match value {
                Json::String(text) => Value::from(text),
                Json::Bool(enabled) => Value::from(*enabled),
                Json::Number(number) => {
                    if let Some(integer) = number.as_i64() {
                        Value::from(integer)
                    } else if number.is_f64() {
                        Value::from(number.as_f64().ok_or_else(invalid)?)
                    } else {
                        return Err(invalid());
                    }
                }
                Json::Array(values) => Value::Array(
                    values
                        .iter()
                        .map(|value| value.as_str().ok_or_else(invalid))
                        .collect::<Result<Array, _>>()?,
                ),
                _ => return Err(invalid()),
            };
            Ok((key.as_str(), Some(Some(value))))
        })
        .collect()
}

fn supplied<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

/// The current revision and the outcome of parsing the config at that revision.
pub(super) struct Disk {
    /// Hash of the current config bytes, if readable.
    pub revision: Option<String>,
    /// Validated Telegram section or a redacted config error.
    pub telegram: Result<Option<TelegramSetup>, ChannelError>,
    /// Validated Lark section or a redacted config error.
    pub lark: Result<Option<LarkSetup>, ChannelError>,
}

/// Read the current config and parse it using startup rules.
pub(super) fn read(path: &Path) -> Disk {
    let (revision, parsed) = match fs::read(path) {
        Ok(bytes) => (Some(revision(&bytes)), parse(path, &bytes)),
        Err(_) => (None, Err(ChannelError::io())),
    };
    let (telegram, lark) = match parsed {
        Ok(config) => (Ok(config.telegram), Ok(config.lark)),
        Err(error) => (Err(error.clone()), Err(error)),
    };
    Disk {
        revision,
        telegram,
        lark,
    }
}

/// A validated channel edit that can be verified before it is committed.
pub(super) struct Prepared {
    target: PathBuf,
    previous: String,
    bytes: Vec<u8>,
    /// Telegram section that will take effect if the edit is committed.
    pub telegram: Option<TelegramSetup>,
    /// Lark section that will take effect if the edit is committed.
    pub lark: Option<LarkSetup>,
    /// Whether to verify the local Lark user before saving.
    pub verify_lark: bool,
    /// Whether the resolved credential needs to be checked before committing.
    pub verify_token: bool,
}

/// Stage a targeted edit against an exact config revision and validate the result.
pub(super) fn prepare(path: &Path, change: Update) -> Result<Prepared, ChannelError> {
    let target = path.canonicalize().map_err(|_| ChannelError::io())?;
    let _lock = lock(&target)?;
    let original = fs::read(&target).map_err(|_| ChannelError::io())?;
    let previous = revision(&original);
    if change.revision != previous {
        return Err(ChannelError::conflict());
    }
    let text = source(&original)?;
    let enabled = (
        "enabled",
        change
            .enabled
            .map(|enabled| (!enabled).then(|| false.into())),
    );
    let verify = change.verify != Some(false);
    let (bytes, verify_token, verify_lark) = match change.name.as_str() {
        "telegram" => {
            let settings: TelegramPatch =
                serde_json::from_value(serde_json::Value::Object(change.settings))
                    .map_err(|_| ChannelError::invalid("Telegram 设置字段无效。"))?;
            let token_supplied = settings.token.is_some();
            let fields = [
                enabled,
                ("token", settings.token.map(|token| Some(token.into()))),
                (
                    "allowed_users",
                    settings
                        .allowed_users
                        .map(|users| Some(Value::Array(users.into_iter().collect::<Array>()))),
                ),
                (
                    "api_base",
                    settings.api_base.map(|base| base.map(Value::from)),
                ),
            ];
            let bytes = edit_section(text, "telegram", token_supplied, fields)?.into_bytes();
            (bytes, token_supplied && verify, false)
        }
        LARK => {
            let mut fields = lark_fields(&change.settings)?;
            fields.push(enabled);
            let bytes = edit_section(text, LARK, true, fields)?.into_bytes();
            (bytes, false, verify && change.enabled != Some(false))
        }
        _ => return Err(ChannelError::invalid("未知通道。")),
    };
    let config = parse(path, &bytes)?;
    let verify_token = verify_token && {
        let before = parse(path, &original)
            .ok()
            .and_then(|config| config.telegram);
        let old = before.as_ref().and_then(|config| config.token.as_deref());
        let new = config
            .telegram
            .as_ref()
            .and_then(|config| config.token.as_deref());
        new.is_some() && new != old
    };
    Ok(Prepared {
        target,
        previous,
        bytes,
        telegram: config.telegram,
        lark: config.lark,
        verify_token,
        verify_lark,
    })
}

impl Prepared {
    /// Save the verified edit if the file still has the revision the owner changed.
    pub(super) fn commit(&self, path: &Path) -> Result<String, ChannelError> {
        let target = path.canonicalize().map_err(|_| ChannelError::io())?;
        if self.target != target {
            return Err(ChannelError::conflict());
        }
        let _lock = lock(&target)?;
        let current = fs::read(&target).map_err(|_| ChannelError::io())?;
        if revision(&current) != self.previous {
            return Err(ChannelError::conflict());
        }
        atomic_write(&target, &self.bytes).map_err(|_| ChannelError::io())?;
        Ok(revision(&self.bytes))
    }
}

fn parse(path: &Path, bytes: &[u8]) -> Result<Config, ChannelError> {
    let text = source(bytes)?;
    match Config::parse_at(text, path, false) {
        Ok(config) => Ok(config),
        Err(error) => {
            document(text)?;
            // The startup parser may include fields or descriptions authored by the owner.
            let message = match error.to_string().as_str() {
                "model.name must be set" => "请填写主模型名称。",
                "data_dir must be a directory path" => "请填写有效的数据目录。",
                "max_steps must be 0 (unlimited) or at least 2" => {
                    "步数上限应为 0 或不小于 2 的整数。"
                }
                "topic.context_tokens must be greater than zero" => "上下文预算必须大于 0。",
                "topic.compact.timeout_secs must be greater than zero" => "压缩超时必须大于 0 秒。",
                s if s.starts_with("Invalid timezone") => {
                    "请按 +08:00 或 -05:00 的格式填写 UTC 偏移。"
                }
                s if s.contains("in `code_agent") => {
                    "请检查 [code_agent]，default 只能是 claude_code 或 codex。"
                }
                s if s.starts_with("files.") => "请检查文件读写规则中的路径和匹配方式。",
                s if s.starts_with("shell.") || s.starts_with("[shell]") => {
                    "请检查 Shell 的命令规则、环境变量和审批模型。"
                }
                s if s.starts_with("MCP server ") => {
                    "请检查 MCP 服务器名称、连接方式、环境变量和限制。"
                }
                s if s.starts_with("mcp.") => "请检查 MCP 的超时时间和工具数量上限。",
                "telegram.token must be set" => "启用 Telegram 时必须提供 token。",
                "Invalid Telegram bot token" => "Telegram token 格式无效。",
                "telegram.token could not be expanded" => "无法展开 telegram.token 中的环境变量。",
                "telegram.api_base could not be expanded" => {
                    "无法展开 telegram.api_base 中的环境变量。"
                }
                "Invalid Telegram API base URL"
                | "Telegram API base must be an HTTP(S) URL without credentials, a query, or a fragment"
                | "telegram.api_base must not include the bot token" => {
                    "Telegram API 地址必须是 HTTP(S) URL，且不得包含凭据、查询参数或片段。"
                }
                "lark.command could not be expanded"
                | "lark.command requires an absolute HOME to expand ~/" => {
                    "无法展开 lark.command 中的环境变量或主目录。"
                }
                "lark.poll_interval_secs must be at least 10" => "飞书快速轮询间隔至少为 10 秒。",
                "lark.full_poll_interval_secs must be at least poll_interval_secs" => {
                    "飞书完整轮询间隔至少等于快速轮询间隔。"
                }
                "lark.poll_concurrency must be between 1 and 16" => {
                    "飞书轮询并发数必须在 1 到 16 之间。"
                }
                "lark.command must be a nonempty executable path" => "请提供有效的 lark-cli 命令。",
                "lark.min_confidence must be between 0 and 1" => "飞书代答置信度应在 0 到 1 之间。",
                s if s.starts_with("lark.identity_prefix") => {
                    "飞书代答前缀不能为空、包含控制字符或超过 1500 字。"
                }
                s if s.starts_with("lark.") => "请检查飞书的会话数量、附件大小和时间限制。",
                _ => "配置校验失败，请检查配置字段和环境变量。",
            };
            Err(ChannelError::invalid(message))
        }
    }
}

fn source(bytes: &[u8]) -> Result<&str, ChannelError> {
    std::str::from_utf8(bytes).map_err(|_| ChannelError::invalid("配置文件必须使用 UTF-8。"))
}

fn document(text: &str) -> Result<Document<&str>, ChannelError> {
    Document::parse(text).map_err(|error| {
        let Some(span) = error.span() else {
            return ChannelError::invalid("配置文件的 TOML 语法无效。");
        };
        let prefix = &text[..text.floor_char_boundary(span.start.min(text.len()))];
        let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1;
        ChannelError::invalid(format!(
            "配置文件的 TOML 语法无效（第 {line} 行，第 {column} 列）。"
        ))
    })
}

fn edit_section<'a>(
    original: &str,
    section: &str,
    allow_create: bool,
    fields: impl IntoIterator<Item = FieldEdit<'a>>,
) -> Result<String, ChannelError> {
    let source = document(original)?;
    let mut edited: DocumentMut = source.clone().into_mut();
    let creating = !edited.contains_key(section);
    if creating {
        if !allow_create {
            return Err(ChannelError::invalid("请提供 token 以创建 Telegram 配置。"));
        }
        edited.insert(section, Item::Table(Table::new()));
    }
    let config = edited.get_mut(section).expect("channel section exists");
    let table = config
        .as_table_like_mut()
        .ok_or_else(|| ChannelError::invalid("通道配置必须是一个 TOML 表。"))?;
    let mut changed = Vec::new();
    for (key, update) in fields {
        match update {
            Some(Some(mut value)) => {
                if let Some(old) = table.get_mut(key) {
                    if let Some(old) = old.as_value() {
                        *value.decor_mut() = old.decor().clone();
                    }
                    *old = Item::Value(value);
                } else {
                    table.insert(key, Item::Value(value));
                }
                changed.push(key);
            }
            Some(None) if table.remove(key).is_some() => changed.push(key),
            _ => (),
        }
    }
    if changed.is_empty() && !creating {
        return Ok(original.to_owned());
    }

    // Render only the edited values and use the parser spans to retain surrounding
    // bytes, including mixed line endings, trailing comments and interleaved dotted keys.
    let dotted = format!("{section}.");
    let (source, insert_at, prefix) = match source.get(section) {
        Some(Item::Table(table)) => {
            let end = table
                .iter()
                .filter_map(|(_, item)| item.span())
                .chain(table.span())
                .map(|span| span.end)
                .max()
                .unwrap_or(0);
            (
                Some(table),
                line_end(original, end),
                if table.is_dotted() { &dotted } else { "" },
            )
        }
        Some(old) => {
            let span = old
                .span()
                .ok_or_else(|| ChannelError::invalid("无法定位通道配置。"))?;
            let value = config
                .as_value()
                .ok_or_else(|| ChannelError::invalid("通道配置必须是一个 TOML 表。"))?;
            let mut output = original.to_owned();
            output.replace_range(span, &render(value));
            return Ok(output);
        }
        None => (None, original.len(), ""),
    };
    let mut patches = Vec::<(Range<usize>, String)>::new();
    let mut additions = Vec::new();
    let table = config.as_table_like().expect("channel section is a table");
    for key in changed {
        let new = table.get(key).and_then(Item::as_value);
        let previous = source.and_then(|table| table.get(key));
        match (previous, new) {
            (Some(item), Some(value)) => {
                let span = item
                    .as_value()
                    .and_then(Value::span)
                    .ok_or_else(|| ChannelError::invalid("通道设置必须使用键值对。"))?;
                patches.push((span, render(value)));
            }
            (Some(item), None) => {
                let span = item
                    .as_value()
                    .and_then(Value::span)
                    .ok_or_else(|| ChannelError::invalid("通道设置必须使用键值对。"))?;
                let start = original[..span.start].rfind('\n').map_or(0, |at| at + 1);
                let end = line_end(original, span.end);
                let kept_comment = original[span.end..end]
                    .trim_start_matches([' ', '\t'])
                    .starts_with('#');
                // Keep a comment on a deleted field as a comment line in the same place.
                patches.push((
                    start..if kept_comment { span.end } else { end },
                    String::new(),
                ));
            }
            (None, Some(value)) => additions.push(format!("{prefix}{key} = {}", render(value))),
            (None, None) => (),
        }
    }
    if !additions.is_empty() || creating {
        let newline = match original[..insert_at].rfind('\n') {
            Some(index) if original[..index].ends_with('\r') => "\r\n",
            _ => "\n",
        };
        let mut insert = String::new();
        if insert_at != 0 && !original[..insert_at].ends_with('\n') {
            insert.push_str(newline);
        }
        if source.is_none() {
            if !original.is_empty() {
                insert.push_str(newline);
            }
            insert.push('[');
            insert.push_str(section);
            insert.push(']');
            if !additions.is_empty() {
                insert.push_str(newline);
            }
        }
        insert.push_str(&additions.join(newline));
        if insert_at < original.len() || original.ends_with('\n') {
            insert.push_str(newline);
        }
        patches.push((insert_at..insert_at, insert));
    }
    let mut output = original.to_owned();
    patches.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    for (span, replacement) in patches {
        output.replace_range(span, &replacement);
    }
    Ok(output)
}

fn line_end(text: &str, after: usize) -> usize {
    text[after..]
        .find('\n')
        .map_or(text.len(), |index| after + index + 1)
}

fn render(value: &Value) -> String {
    let mut value = value.clone();
    value.decor_mut().clear();
    value.to_string()
}

fn revision(bytes: &[u8]) -> String {
    let mut revision = String::with_capacity(71);
    revision.push_str("sha256:");
    for byte in Sha256::digest(bytes) {
        let _ = write!(revision, "{byte:02x}");
    }
    revision
}

fn lock(path: &Path) -> Result<File, ChannelError> {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(".lock");
    let file = cortana_platform::private_options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(sidecar)
        .map_err(|_| ChannelError::io())?;
    file.lock().map_err(|_| ChannelError::io())?;
    Ok(file)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = path.parent().expect("canonical file has a parent");
    #[cfg(unix)]
    let parent = File::open(directory)?;
    let (temp, mut file) = loop {
        let name = format!(
            ".cortana-config-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let temp = directory.join(name);
        match cortana_platform::create_private(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        parent.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
#[path = "config_write_tests.rs"]
mod tests;
