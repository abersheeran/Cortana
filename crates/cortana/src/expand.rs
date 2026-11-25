//! `${VAR}` expansion in MCP and shell settings.

/// Expands `${VAR}` and `${VAR:-default}` in `text` with values from `lookup`.
///
/// `$$` is a literal `$`, and a `$` not followed by `{` stays as is. `${VAR:-default}` uses
/// the default when the variable is unset or empty, as in a shell. Substituted text is not
/// scanned again. Errors name the variable but never include a value.
pub(super) fn expand(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut expanded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(dollar) = rest.find('$') {
        expanded.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        if let Some(after) = after.strip_prefix('$') {
            expanded.push('$');
            rest = after;
            continue;
        }
        let Some(body) = after.strip_prefix('{') else {
            expanded.push('$');
            rest = after;
            continue;
        };
        // Character position of this `$`, for errors that must not echo config text.
        let position = || text[..text.len() - rest.len() + dollar].chars().count() + 1;
        let Some(end) = body.find('}') else {
            return Err(format!("unterminated ${{ at character {}", position()));
        };
        let (name, default) = match body[..end].split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (&body[..end], None),
        };
        if name.is_empty() {
            return Err(format!("empty variable name at character {}", position()));
        }
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            return Err(format!(
                "invalid variable name at character {} (use A-Z, a-z, 0-9, and _)",
                position()
            ));
        }
        let value = lookup(name);
        match default {
            Some(default) => {
                expanded.push_str(
                    value
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .unwrap_or(default),
                );
            }
            None => {
                let value = value.ok_or_else(|| format!("variable {name} is not set"))?;
                expanded.push_str(&value);
            }
        }
        rest = &body[end + 1..];
    }
    expanded.push_str(rest);
    Ok(expanded)
}

#[cfg(test)]
#[path = "expand_tests.rs"]
mod tests;
