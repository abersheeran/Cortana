use std::{error::Error, fmt, str::FromStr};

use serde::{Deserialize, Deserializer, de};

/// Longest accepted server name, in characters.
const MAX_NAME: usize = 32;
/// Longest tool identifier, matching the common function name limit `^[a-zA-Z0-9_-]{1,64}$`.
const MAX_ID: usize = 64;
/// Characters kept from an over-long identifier before `_` and the hash suffix.
const CUT: usize = 57;
/// Hex digits of the hash suffix on an over-long identifier.
const SUFFIX: usize = 6;

/// A validated MCP server name.
///
/// A name is 1 to 32 ASCII letters, digits, `_`, or `-`, contains no `__`, and does not end
/// with `_`. That keeps `server__tool` splittable at its first `__`, and `server@uri` at its
/// first `@`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerName(String);

impl FromStr for ServerName {
    type Err = NameError;

    fn from_str(name: &str) -> Result<Self, NameError> {
        if name.is_empty() {
            return Err(NameError::Empty);
        }
        if name.chars().count() > MAX_NAME {
            return Err(NameError::TooLong);
        }
        if let Some(invalid) = name.chars().find(|&c| !is_id_char(c)) {
            return Err(NameError::InvalidCharacter(invalid));
        }
        if name.contains("__") {
            return Err(NameError::DoubleUnderscore);
        }
        if name.ends_with('_') {
            return Err(NameError::TrailingUnderscore);
        }
        Ok(Self(name.to_owned()))
    }
}

impl<'de> Deserialize<'de> for ServerName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.parse()
            .map_err(|error| de::Error::custom(format_args!("{error}: {name:?}")))
    }
}

impl fmt::Display for ServerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ServerName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Why a server name was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    /// The name is empty.
    Empty,
    /// The name is longer than 32 characters.
    TooLong,
    /// The name contains a character other than ASCII letters, digits, `_`, and `-`.
    InvalidCharacter(char),
    /// The name contains `__`, which separates a server from its tool.
    DoubleUnderscore,
    /// The name ends with `_`, which would run into the `__` separator.
    TrailingUnderscore,
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty server name"),
            Self::TooLong => write!(f, "server name longer than {MAX_NAME} characters"),
            Self::InvalidCharacter(c) => write!(
                f,
                "invalid character {c:?} in server name (use A-Z, a-z, 0-9, '_', '-')"
            ),
            Self::DoubleUnderscore => f.write_str("server name contains \"__\""),
            Self::TrailingUnderscore => f.write_str("server name ends with '_'"),
        }
    }
}

impl Error for NameError {}

/// Builds the identifier `server__tool` used by the gateway, the catalog, and approvals.
///
/// Characters of `tool` outside `[A-Za-z0-9_-]` become `_`. An identifier longer than 64
/// characters keeps its first 57 characters, then `_` and six hex digits hashed from the
/// original tool name, so distinct long names stay distinct and every identifier fits 64.
pub fn tool_id(server: &str, tool: &str) -> String {
    let id = cleaned_id(server, tool);
    if id.chars().count() <= MAX_ID {
        return id;
    }
    suffixed(&id, tool)
}

/// [`tool_id`] with the hash suffix even when it fits, for a tool whose cleaned identifier
/// collides with another tool's on the same server.
pub(crate) fn hashed_id(server: &str, tool: &str) -> String {
    suffixed(&cleaned_id(server, tool), tool)
}

fn cleaned_id(server: &str, tool: &str) -> String {
    server
        .chars()
        .chain("__".chars())
        .chain(tool.chars().map(|c| if is_id_char(c) { c } else { '_' }))
        .collect()
}

fn suffixed(id: &str, tool: &str) -> String {
    let mut cut = id.chars().take(CUT).collect::<String>();
    cut.push('_');
    cut.push_str(&hash64(tool)[..SUFFIX]);
    cut
}

/// Splits `server__tool` at its first `__`.
///
/// Returns `None` when there is no `__` or either side is empty. Server names never contain
/// `__`, so a tool name that does stays whole.
pub fn split_id(id: &str) -> Option<(&str, &str)> {
    id.split_once("__")
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// Builds the "always allow" key `server@uri` for a resource URI or URI template.
///
/// Server names never contain `@`, so the key splits at its first `@`.
pub fn resource_key(server: &str, uri_or_template: &str) -> String {
    format!("{server}@{uri_or_template}")
}

/// FNV-1a 64-bit hash of `text`, as 16 lowercase hex digits.
///
/// Stable across builds and platforms, so it can be stored in files and identifiers.
pub(crate) fn hash64(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

#[cfg(test)]
#[path = "names_tests.rs"]
mod tests;
