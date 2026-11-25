//! Inline arguments of `/mcp prompt <server> <name> [key=value …]`.

use std::collections::BTreeMap;

use cortana_mcp::PromptInfo;

/// One word after the prompt name.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Word {
    /// `key=value`, with the value unquoted and unescaped.
    Pair(String, String),
    /// A word without `=`, or with nothing before it.
    Bare(String),
}

/// Splits `text` into words.
///
/// An unquoted value runs to the next whitespace and keeps any `"` in it. A value that starts
/// with `"` runs to the matching `"`, which must end the word. Inside quotes `\"`, `\\`, and
/// `\n` are the only escapes; any other `\x` stays as written. Fails for an unclosed quote or
/// text right after a closing one.
pub(super) fn parse(text: &str) -> Result<Vec<Word>, String> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(words);
        }
        let mut key = String::new();
        while let Some(ch) = chars.next_if(|ch| !ch.is_whitespace() && *ch != '=') {
            key.push(ch);
        }
        if key.is_empty() || chars.next_if_eq(&'=').is_none() {
            // A word with nothing before its `=` names no argument.
            while let Some(ch) = chars.next_if(|ch| !ch.is_whitespace()) {
                key.push(ch);
            }
            words.push(Word::Bare(key));
            continue;
        }
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next() {
                    None => return Err(format!("{key}= 的引号没有闭合。")),
                    Some('"') => break,
                    Some('\\') => match chars.next_if(|ch| matches!(ch, '"' | '\\' | 'n')) {
                        Some('n') => value.push('\n'),
                        Some(ch) => value.push(ch),
                        None => value.push('\\'),
                    },
                    Some(ch) => value.push(ch),
                }
            }
            if chars.peek().is_some_and(|ch| !ch.is_whitespace()) {
                return Err(format!("{key}= 的右引号后面要有空格。"));
            }
        } else {
            while let Some(ch) = chars.next_if(|ch| !ch.is_whitespace()) {
                value.push(ch);
            }
        }
        words.push(Word::Pair(key, value));
    }
}

/// The arguments in `words` for `prompt`. Fails for a word without `=`, an argument the
/// prompt does not take, or one given twice, listing the arguments it takes.
pub(super) fn check(
    words: Vec<Word>,
    prompt: &PromptInfo,
) -> Result<BTreeMap<String, String>, String> {
    let mut arguments = BTreeMap::new();
    for word in words {
        let problem = match word {
            Word::Bare(word) => format!("{word} 不是 参数=值 的写法。"),
            Word::Pair(key, _) if !prompt.arguments.iter().any(|arg| arg.name == key) => {
                format!("{} 没有参数 {key}。", prompt.name)
            }
            Word::Pair(key, value) => match arguments.insert(key.clone(), value) {
                None => continue,
                Some(_) => format!("参数 {key} 给了不止一次。"),
            },
        };
        return Err(format!("{problem}{}", names(prompt)));
    }
    Ok(arguments)
}

/// The arguments `prompt` takes, with `*` after required ones, as `team*、tone`.
pub(super) fn signature(prompt: &PromptInfo) -> String {
    prompt
        .arguments
        .iter()
        .map(|arg| {
            if arg.required {
                format!("{}*", arg.name)
            } else {
                arg.name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

fn names(prompt: &PromptInfo) -> String {
    if prompt.arguments.is_empty() {
        format!("{} 不接受参数。", prompt.name)
    } else {
        format!("可用参数：{}（* 表示必填）。", signature(prompt))
    }
}

#[cfg(test)]
#[path = "prompt_args_tests.rs"]
mod tests;
