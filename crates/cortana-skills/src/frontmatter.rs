use cortana_core::BoxError;

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

pub(crate) fn parse(text: &str) -> Result<(String, String), BoxError> {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if !lines.next().is_some_and(|line| line.trim_end() == "---") {
        return Err("SKILL.md 必须以 --- 开头并包含 frontmatter".into());
    }
    let mut fields = Vec::new();
    loop {
        match lines.next() {
            Some(line) if line.trim_end() == "---" => break,
            Some(line) => fields.push(line),
            None => return Err("SKILL.md 的 frontmatter 缺少结束的 ---".into()),
        }
    }
    let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let base = fields
        .iter()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| indent(line))
        .min()
        .unwrap_or(0);
    let (mut name, mut description) = (None, None);
    for (index, line) in fields.iter().enumerate() {
        if indent(line) != base {
            continue;
        }
        let Some((key, value)) = line.trim_start().split_once(':') else {
            continue;
        };
        let target = match key.trim_end() {
            "name" => &mut name,
            "description" => &mut description,
            _ => continue,
        };
        if target.is_some() {
            return Err(format!("SKILL.md 的 frontmatter 重复定义了 {}", key.trim_end()).into());
        }
        let continuation = fields[index + 1..]
            .iter()
            .take_while(|line| line.trim().is_empty() || indent(line) > base)
            .copied();
        *target = Some(scalar(value.trim(), continuation)?);
    }
    let name = name.filter(|name| valid_name(name)).ok_or(
        "SKILL.md 的 name 必须是 1–64 个小写字母、数字或连字符，连字符不能出现在首尾或连续出现",
    )?;
    let description = description
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if description.is_empty() || description.chars().count() > 1024 {
        return Err("SKILL.md 的 description 必须包含 1–1,024 个字符".into());
    }
    Ok((name, description))
}

fn scalar<'a>(
    value: &'a str,
    continuation: impl Iterator<Item = &'a str>,
) -> Result<String, BoxError> {
    let plain = |line: &'a str| {
        let mut previous_space = true;
        for (at, ch) in line.char_indices() {
            if ch == '#' && previous_space {
                return line[..at].trim_end();
            }
            previous_space = ch.is_whitespace();
        }
        line.trim()
    };
    match value.chars().next() {
        Some(quote @ ('\'' | '"')) => {
            let value = std::iter::once(value)
                .chain(continuation.map(str::trim))
                .collect::<Vec<_>>()
                .join("\n");
            quoted(&value[1..], quote)
        }
        Some('|' | '>') => {
            let modifiers = &plain(value)[1..];
            if !matches!(
                modifiers.as_bytes(),
                [] | [b'+' | b'-' | b'1'..=b'9']
                    | [b'+' | b'-', b'1'..=b'9']
                    | [b'1'..=b'9', b'+' | b'-']
            ) {
                return Err("SKILL.md 的 frontmatter 块标记无效".into());
            }
            // Only the normalized scalar is used, so chomping and folding of trailing
            // line breaks do not affect either field.
            Ok(continuation
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .into())
        }
        _ => Ok(std::iter::once(value)
            .chain(continuation)
            .map(plain)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")),
    }
}

fn quoted(value: &str, quote: char) -> Result<String, BoxError> {
    let invalid = || "SKILL.md 的 frontmatter 引号或转义无效";
    let mut chars = value.chars().peekable();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        if ch == quote {
            if quote == '\'' && chars.next_if_eq(&'\'').is_some() {
                result.push('\'');
                continue;
            }
            let trailing = chars.collect::<String>();
            if trailing.trim().is_empty() || trailing.trim_start().starts_with('#') {
                return Ok(result);
            }
            break;
        }
        if ch != '\\' || quote == '\'' {
            result.push(if ch == '\n' { ' ' } else { ch });
            continue;
        }
        let escape = chars.next().ok_or_else(invalid)?;
        let unescaped = match escape {
            '0' => '\0',
            'a' => '\x07',
            'b' => '\x08',
            't' | '\t' => '\t',
            'n' => '\n',
            'v' => '\x0b',
            'f' => '\x0c',
            'r' => '\r',
            'e' => '\x1b',
            ' ' | '"' | '/' | '\\' => escape,
            'N' => '\u{85}',
            '_' => '\u{a0}',
            'L' => '\u{2028}',
            'P' => '\u{2029}',
            '\n' => continue,
            'x' | 'u' | 'U' => {
                let count = match escape {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut code = 0;
                for _ in 0..count {
                    let hex = chars
                        .next()
                        .and_then(|digit| digit.to_digit(16))
                        .ok_or_else(invalid)?;
                    code = code * 16 + hex;
                }
                char::from_u32(code).ok_or_else(invalid)?
            }
            _ => return Err(invalid().into()),
        };
        result.push(unescaped);
    }
    Err(invalid().into())
}
