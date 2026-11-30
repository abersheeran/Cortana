//! Option parsing for commands whose operands have different security implications.

#[derive(Clone, Copy)]
pub(super) enum Search {
    Grep,
    Ripgrep,
    Git,
}

#[derive(Clone, Copy)]
enum Argument {
    Switch,
    OptionalValue,
    Value,
    Pattern,
    Path,
}

pub(super) fn search_paths(args: &[String], search: Search) -> Option<Vec<&str>> {
    let mut paths = Vec::new();
    let mut positionals = Vec::new();
    let mut explicit_pattern = false;
    let mut options = true;
    let mut args = args.iter().map(String::as_str);
    while let Some(word) = args.next() {
        if word == "--" && options {
            options = false;
        } else if options && let Some(long) = word.strip_prefix("--") {
            let (flag, attached) = split_option(long);
            match search_long(search, flag)? {
                Argument::Switch if attached.is_none() => explicit_pattern |= flag == "files",
                Argument::OptionalValue => (),
                Argument::Value => {
                    attached.or_else(|| args.next())?;
                }
                Argument::Pattern => {
                    attached.or_else(|| args.next())?;
                    explicit_pattern = true;
                }
                Argument::Path => {
                    paths.push(attached.or_else(|| args.next())?);
                    explicit_pattern |= flag == "file";
                }
                Argument::Switch => return None,
            }
        } else if options && word.starts_with('-') && word.len() > 1 {
            for (index, flag) in word[1..].char_indices() {
                let kind = search_short(search, flag)?;
                if matches!(kind, Argument::Switch) {
                    continue;
                }
                let attached = &word[index + 1 + flag.len_utf8()..];
                let value = if attached.is_empty() {
                    args.next()?
                } else {
                    attached
                };
                if matches!(kind, Argument::Path) {
                    paths.push(value);
                }
                explicit_pattern |= matches!(kind, Argument::Pattern | Argument::Path);
                break;
            }
        } else {
            positionals.push(word);
        }
    }
    // Only a fully understood option list lets us exclude the positional pattern.
    if !explicit_pattern && !positionals.is_empty() {
        positionals.remove(0);
    }
    paths.extend(positionals);
    Some(paths)
}

fn search_long(search: Search, flag: &str) -> Option<Argument> {
    use Argument::*;
    use Search::*;
    Some(match (search, flag) {
        (_, "regexp") => Pattern,
        (_, "file") | (Ripgrep, "ignore-file") | (Grep, "exclude-from") => Path,
        (_, "after-context" | "before-context" | "context" | "max-count")
        | (
            Grep,
            "exclude" | "exclude-dir" | "include" | "directories" | "devices" | "binary-files",
        )
        | (
            Ripgrep,
            "encoding" | "engine" | "type" | "type-not" | "max-columns" | "max-depth"
            | "max-filesize" | "threads" | "sort" | "sortr",
        )
        | (Git, "threads") => Value,
        (_, "color" | "colour") => OptionalValue,
        (
            _,
            "fixed-strings"
            | "extended-regexp"
            | "ignore-case"
            | "invert-match"
            | "word-regexp"
            | "line-number"
            | "count"
            | "files-with-matches"
            | "files-without-match"
            | "quiet"
            | "only-matching"
            | "with-filename"
            | "no-filename"
            | "text"
            | "help"
            | "version",
        )
        | (
            Grep,
            "basic-regexp" | "perl-regexp" | "line-regexp" | "byte-offset" | "no-messages"
            | "recursive" | "null" | "null-data" | "line-buffered" | "initial-tab",
        )
        | (
            Ripgrep,
            "smart-case" | "case-sensitive" | "column" | "pretty" | "no-heading" | "heading"
            | "stats" | "json" | "files" | "line-regexp" | "no-config" | "no-follow" | "multiline"
            | "pcre2" | "no-messages" | "count-matches" | "no-line-number" | "null" | "null-data"
            | "byte-offset",
        )
        | (
            Git,
            "full-name" | "break" | "heading" | "cached" | "basic-regexp" | "perl-regexp"
            | "name-only" | "line-regexp" | "and" | "or" | "not" | "all-match" | "no-textconv",
        ) => Switch,
        _ => return None,
    })
}

fn search_short(search: Search, flag: char) -> Option<Argument> {
    use Argument::*;
    use Search::*;
    Some(match (search, flag) {
        (_, 'e') => Pattern,
        (_, 'f') => Path,
        (_, 'A' | 'B' | 'C' | 'm')
        | (Ripgrep, 'j' | 'M' | 't' | 'T' | 'E' | 'd')
        | (Grep, 'D' | 'd') => Value,
        (_, 'F' | 'E' | 'i' | 'v' | 'w' | 'n' | 'c' | 'l' | 'q' | 'o' | 'H' | 'h' | 'a' | 'x') => {
            Switch
        }
        (Grep, 'G' | 'P' | 'b' | 's' | 'r' | 'I' | 'L' | 'Z' | 'z' | 'T' | '0'..='9')
        | (Ripgrep, 's' | 'S' | 'p' | 'N' | 'P' | 'U' | 'b' | '0')
        | (Git, 'G' | 'P' | 'I' | 'L' | 'z') => Switch,
        _ => return None,
    })
}

fn split_option(option: &str) -> (&str, Option<&str>) {
    option
        .split_once('=')
        .map_or((option, None), |(name, value)| (name, Some(value)))
}

pub(super) fn blocked(args: &[String], short: &str, long: &[&str]) -> bool {
    // A preceding option can consume `--` as its value. Scan for dangerous flags on both sides.
    args.iter().filter(|arg| *arg != "--").any(|arg| {
        if let Some(option) = arg.strip_prefix("--") {
            let (name, _) = split_option(option);
            // getopt_long can accept unique prefixes of long options.
            long.iter().any(|blocked| blocked.starts_with(name)) || name.starts_with("no-ignore-")
        } else {
            arg.strip_prefix('-')
                .is_some_and(|options| options.chars().any(|c| short.contains(c)))
        }
    })
}

pub(super) fn uniq_has_output(args: &[String]) -> bool {
    let mut positionals = 0;
    let mut options = true;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
        } else if options && let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = split_option(long);
            match name {
                "skip-fields" | "skip-chars" | "check-chars" => {
                    if attached
                        .or_else(|| args.next())
                        .is_none_or(|value| !decimal(value))
                    {
                        return true;
                    }
                }
                "count" | "repeated" | "unique" | "ignore-case" | "zero-terminated"
                    if attached.is_none() => {}
                _ => return true,
            }
        } else if options && arg.starts_with('-') && arg.len() > 1 {
            for (index, flag) in arg[1..].char_indices() {
                match flag {
                    'c' | 'd' | 'i' | 'u' | 'z' => (),
                    'f' | 's' | 'w' => {
                        let attached = &arg[index + 2..];
                        let value = if attached.is_empty() {
                            args.next()
                        } else {
                            Some(attached)
                        };
                        if value.is_none_or(|value| !decimal(value)) {
                            return true;
                        }
                        break;
                    }
                    _ => return true,
                }
            }
        } else {
            positionals += 1;
        }
    }
    positionals > 1
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn jq_input(args: &[String]) -> Option<(Vec<&str>, bool)> {
    let mut paths = Vec::new();
    let mut positionals = Vec::new();
    let mut from_file = false;
    let mut options = true;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with('-') && arg.len() > 1 {
            match arg {
                "-f" | "--from-file" => {
                    paths.push(args.next()?);
                    from_file = true;
                }
                "-L" => paths.push(args.next()?),
                "--argfile" | "--slurpfile" | "--rawfile" => {
                    args.next()?;
                    paths.push(args.next()?);
                }
                "--arg" | "--argjson" => {
                    args.next()?;
                    args.next()?;
                }
                "--indent" => {
                    args.next().filter(|value| decimal(value))?;
                }
                "--null-input"
                | "--raw-input"
                | "--slurp"
                | "--compact-output"
                | "--raw-output"
                | "--raw-output0"
                | "--join-output"
                | "--ascii-output"
                | "--sort-keys"
                | "--color-output"
                | "--monochrome-output"
                | "--tab"
                | "--unbuffered"
                | "--stream"
                | "--stream-errors"
                | "--seq"
                | "--exit-status" => (),
                arg if arg.starts_with("-L") => paths.push(&arg[2..]),
                arg if arg[1..].chars().all(|c| "nRscrjaSCMe".contains(c)) => (),
                _ => return None,
            }
        } else {
            positionals.push(arg);
        }
    }
    // An external filter could read the environment, including through another module.
    // Its input and filter paths are still checked before it is sent for review.
    if from_file {
        paths.extend(positionals);
        return Some((paths, false));
    }
    let filter = *positionals.first()?;
    paths.extend(positionals.into_iter().skip(1));
    Some((paths, jq_filter_is_local(filter)))
}

fn jq_filter_is_local(filter: &str) -> bool {
    let mut input = filter;
    let mut field = false;
    let mut string = false;
    while let Some(ch) = input.chars().next() {
        let start = input;
        input = &input[ch.len_utf8()..];
        if string {
            match ch {
                '"' => string = false,
                '\\' => {
                    let Some(escaped) = input.chars().next() else {
                        return false;
                    };
                    if escaped == '(' {
                        return false;
                    }
                    input = &input[escaped.len_utf8()..];
                }
                _ => (),
            }
        } else {
            match ch {
                ' ' | '\t' => (),
                '.' => field = true,
                '"' => {
                    string = true;
                    field = false;
                }
                '#' => break,
                '$' => return false,
                ch if ch.is_ascii_alphabetic() || ch == '_' => {
                    let end = input
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                        .count();
                    let token = &start[..end + 1];
                    let object_key = input[end..]
                        .trim_start()
                        .strip_prefix(':')
                        .is_some_and(|rest| !rest.starts_with(':'));
                    if !field && !object_key && matches!(token, "env" | "include" | "import") {
                        return false;
                    }
                    input = &input[end..];
                    field = false;
                }
                _ => field = false,
            }
        }
    }
    !string
}

pub(super) fn git_listing(args: &[String], branch: bool) -> bool {
    let explicit_list = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.as_str(), "-l" | "--list"));
    if args.is_empty() {
        return true;
    }
    if !branch && !explicit_list {
        return false;
    }
    let mut options = true;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (flag, value) = split_option(arg);
        match flag {
            "--" if value.is_none() && options => options = false,
            _ if !options || !flag.starts_with('-') => {
                if !explicit_list {
                    return false;
                }
            }
            "-l" | "--list" | "-i" | "--ignore-case" | "--no-color" if value.is_none() => (),
            "--color" | "--merged" | "--no-merged" | "--contains" | "--no-contains" => (),
            "--sort" | "--format" if value.is_some() => (),
            "--points-at" => {
                if value
                    .or_else(|| args.next().filter(|word| !word.starts_with('-')))
                    .is_none()
                {
                    return false;
                }
            }
            "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose"
            | "--no-abbrev"
                if branch && value.is_none() => {}
            "--abbrev" if branch && value.is_none_or(decimal) => (),
            "-n" if !branch && value.is_none() => (),
            _ if !branch && flag.strip_prefix("-n").is_some_and(decimal) && value.is_none() => (),
            _ => return false,
        }
    }
    // -v, --format, etc. alone list branches in current Git when there is no positional.
    true
}

pub(super) fn git_remote(args: &[String]) -> bool {
    match args {
        [] => true,
        [arg] => matches!(arg.as_str(), "-v" | "--verbose"),
        [cmd, options @ .., remote] if cmd == "get-url" => {
            !remote.starts_with('-')
                && !remote.is_empty()
                && options
                    .iter()
                    .all(|arg| matches!(arg.as_str(), "--push" | "--all"))
        }
        _ => false,
    }
}

pub(super) fn git_config(args: &[String]) -> bool {
    let mut read = false;
    let mut key = None;
    for arg in args {
        match arg.as_str() {
            "--local" | "--global" | "--show-origin" | "--show-scope" => (),
            "--get" | "--get-all" if !read => read = true,
            _ if key.is_none()
                && matches!(
                    arg.to_ascii_lowercase().as_str(),
                    "user.name"
                        | "user.email"
                        | "init.defaultbranch"
                        | "core.autocrlf"
                        | "core.editor"
                        | "core.ignorecase"
                        | "core.bare"
                        | "core.filemode"
                        | "pull.rebase"
                        | "push.default"
                        | "merge.ff"
                ) =>
            {
                key = Some(arg)
            }
            _ => return false,
        }
    }
    read && key.is_some()
}
