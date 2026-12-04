use std::{
    ffi::CString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use cortana_files::resolve;

use super::paths::{LocalPaths, PathClass, hidden_path, hides_command_text, lexical, same};

const PRIVILEGED: &[&str] = &["sudo", "su", "doas", "pkexec"];
const DOWNLOAD: &[&str] = &["curl", "wget", "fetch"];
const NETWORK: &[&str] = &[
    "curl", "wget", "fetch", "scp", "rsync", "nc", "ncat", "socat",
];
const GLOB_SCAN_BUDGET: usize = 4096;
const INTERPRETERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
    "osascript",
];

pub(crate) struct CommandLine<'a> {
    pub(super) segments: Vec<Segment<'a>>,
    advanced: bool,
    pub(crate) original: &'a str,
}

pub(super) struct Segment<'a> {
    pub(super) raw: &'a str,
    words: Vec<String>,
    redirects: Vec<String>,
    pipe: bool,
    pipeline: usize,
}

impl Segment<'_> {
    pub(super) fn executable_words(&self) -> &[String] {
        executable_words(&self.words)
    }
}

impl<'a> CommandLine<'a> {
    pub(crate) fn parse(command: &'a str) -> Self {
        let mut line = Self {
            segments: Vec::new(),
            advanced: false,
            original: command,
        };
        let mut input = command;
        let mut pipeline = 0;
        scan(&mut input, &mut line, None, &mut pipeline, 0);
        line
    }

    pub(super) fn single_simple(&self) -> bool {
        !self.advanced
            && !self.original.contains(['\n', '\r'])
            && self.segments.len() == 1
            && !self.segments[0]
                .raw
                .contains(['\n', '\r', ';', '|', '&', '<', '>', '`'])
            && !self.segments[0].raw.contains("$(")
    }

    pub(super) fn words(&self) -> Option<&[String]> {
        self.single_simple()
            .then(|| self.segments[0].words.as_slice())
    }

    // A successful check reports whether the bounded glob scan completed.
    pub(super) fn check_redlines(
        &self,
        paths: &LocalPaths,
        cwd: &Path,
    ) -> Result<bool, &'static str> {
        if hidden_path(cwd) || hides_command_text(self.original) {
            return Err("命令或目录包含无法原样显示的字符");
        }
        let resolved_cwd = resolve(cwd).unwrap_or_else(|_| lexical(cwd));
        if hidden_path(&resolved_cwd) {
            return Err("命令或目录包含无法原样显示的字符");
        }
        if paths.classify(cwd, &resolved_cwd) == PathClass::SensitiveCredential {
            return Err("访问敏感凭据或私密库");
        }
        let mut download_pipes = std::collections::HashSet::new();
        let network_pipes: std::collections::HashSet<_> = self
            .segments
            .iter()
            .filter(|segment| {
                segment
                    .executable_words()
                    .first()
                    .is_some_and(|word| NETWORK.contains(&basename(word)))
            })
            .map(|segment| segment.pipeline)
            .collect();
        let mut glob_budget = GLOB_SCAN_BUDGET;
        let mut globs_complete = true;
        for segment in &self.segments {
            let words = segment.executable_words();
            let program = words.first().map_or("", |word| basename(word));
            let args = words.get(1..).unwrap_or_default();
            let network = network_pipes.contains(&segment.pipeline);
            if PRIVILEGED.contains(&program) {
                return Err("提权命令");
            }
            if program == "security"
                && args.iter().any(|arg| {
                    matches!(
                        arg.as_str(),
                        "find-generic-password"
                            | "find-internet-password"
                            | "dump-keychain"
                            | "export"
                            | "unlock-keychain"
                    )
                })
            {
                return Err("提取钥匙串凭据");
            }
            if download_pipes.contains(&segment.pipeline) && INTERPRETERS.contains(&program) {
                return Err("下载内容直接交给解释器执行");
            }
            if segment.pipe && DOWNLOAD.contains(&program) {
                download_pipes.insert(segment.pipeline);
            }
            if program == "rm" && catastrophic(args, cwd, &resolved_cwd, paths) {
                return Err("删除根目录或主目录");
            }
            let read = program != "mkdir" && self.segment_routine(segment, paths, cwd, false);
            let mut operand_cwd = cwd.to_owned();
            let search = match program {
                "grep" | "egrep" | "fgrep" | "rg" => Some(args),
                "git" => {
                    let (subcommand, operands) = git_subcommand(args, |dir| {
                        if let Some(path) = operand_path(dir, &operand_cwd, paths) {
                            operand_cwd = path;
                        }
                    });
                    (subcommand == Some("grep")).then_some(operands)
                }
                _ => None,
            };
            if operand_cwd != cwd
                && let Some(reason) = operand_redline(paths, &operand_cwd, network, read)
            {
                return Err(reason);
            }
            let operands = search.map_or_else(
                || args.iter().map(String::as_str).collect(),
                search_operands,
            );
            let inputs = operands
                .into_iter()
                .map(|word| (word, operand_cwd.as_path()));
            for (word, base) in words
                .first()
                .into_iter()
                .map(String::as_str)
                .chain(segment.redirects.iter().map(String::as_str))
                .chain(
                    segment
                        .words
                        .iter()
                        .take_while(|word| assignment(word).is_some())
                        .map(String::as_str),
                )
                .map(|word| (word, cwd))
                .chain(inputs)
            {
                for candidate in candidates(word) {
                    let Some(path) = operand_path(candidate, base, paths) else {
                        continue;
                    };
                    if let Some(reason) = operand_redline(paths, &path, network, read) {
                        return Err(reason);
                    }
                    if has_glob(candidate) {
                        let (targets, exhausted) = glob_paths(&path, &mut glob_budget);
                        globs_complete &= !exhausted;
                        for target in targets {
                            if let Some(reason) = operand_redline(paths, &target, network, read) {
                                return Err(reason);
                            }
                        }
                    }
                }
            }
        }
        Ok(globs_complete)
    }

    pub(crate) fn routine(&self, paths: &LocalPaths, cwd: &Path, rg_config: bool) -> bool {
        !self.advanced
            && !self.segments.is_empty()
            && self
                .segments
                .iter()
                .all(|segment| self.segment_routine(segment, paths, cwd, rg_config))
    }

    fn segment_routine(
        &self,
        segment: &Segment<'_>,
        paths: &LocalPaths,
        cwd: &Path,
        rg_config: bool,
    ) -> bool {
        let words = &segment.words;
        let assignments = words
            .iter()
            .take_while(|word| assignment(word).is_some())
            .count();
        if !words[..assignments]
            .iter()
            .all(|word| assignment(word).is_some_and(safe_assignment))
            || !segment.redirects.is_empty()
        {
            return false;
        }
        let Some((program, args)) = words[assignments..].split_first() else {
            return false;
        };
        let short = |flag| args.iter().any(|arg| short_option(arg, flag));
        let long = |flag| {
            args.iter()
                .any(|arg| arg == flag || arg.split_once('=').is_some_and(|(key, _)| key == flag))
        };
        let program = if ["/bin/", "/usr/bin/"].iter().any(|directory| {
            program
                .strip_prefix(directory)
                .is_some_and(|name| !name.contains('/'))
        }) {
            basename(program)
        } else {
            program
        };
        match program {
            "find" => !args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-delete"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                        | "-files0-from"
                )
            }),
            "fd" => !short('x') && !short('X') && !long("--exec") && !long("--exec-batch"),
            "rg" => !rg_config && !long("--pre") && !long("--config"),
            "sort" => {
                !short('o')
                    && !args
                        .iter()
                        .any(|arg| arg.starts_with("--o") || arg.starts_with("--c"))
                    && !long("--temporary-directory")
                    && !short('T')
            }
            "uniq" => uniq_inputs(args) <= 1,
            "git" => git_readonly(args),
            "mkdir" => {
                let mut budget = GLOB_SCAN_BUDGET;
                let ordinary = |path: &Path| {
                    let resolved = resolve(path).unwrap_or_else(|_| lexical(path));
                    matches!(
                        paths.classify(path, &resolved),
                        PathClass::Normal | PathClass::OwnData
                    )
                };
                args.iter().filter(|arg| !arg.starts_with('-')).all(|arg| {
                    operand_path(arg, cwd, paths).is_some_and(|path| {
                        ordinary(&path)
                            && (!has_glob(arg) || {
                                let (targets, exhausted) = glob_paths(&path, &mut budget);
                                !exhausted && targets.iter().all(|target| ordinary(target))
                            })
                    })
                })
            }
            "command" => args
                .first()
                .is_some_and(|arg| matches!(arg.as_str(), "-v" | "-V")),
            "env" => args.iter().all(|arg| {
                matches!(
                    arg.as_str(),
                    "-i" | "--ignore-environment" | "-0" | "--null"
                ) || assignment(arg).is_some()
            }),
            "jq" => {
                !short('L')
                    && !long("--run-tests")
                    && !args
                        .iter()
                        .any(|arg| arg.contains("import ") || arg.contains("include "))
            }
            "diff" => {
                !long("--from-file") && !long("--to-file") && !long("--unidirectional-new-file")
            }
            "tree" => !short('o'),
            "file" => !short('C') && !long("--compile"),
            "date" => {
                short('j')
                    || args.iter().all(|arg| {
                        arg.starts_with('+')
                            || matches!(arg.as_str(), "-u" | "--utc" | "--universal")
                    })
            }
            "ps" => {
                !short('E')
                    && !args
                        .first()
                        .is_some_and(|arg| !arg.starts_with('-') && arg.contains(['e', 'E']))
            }
            "printf" => !short('v'),
            "md5" => !short('o'),
            "shasum" | "sha256sum" => !short('c') && !long("--check"),
            "ls" | "pwd" | "cat" | "head" | "tail" | "wc" | "stat" | "realpath" | "readlink"
            | "basename" | "dirname" | "which" | "type" | "echo" | "tr" | "cut" | "cmp"
            | "comm" | "grep" | "egrep" | "fgrep" | "du" | "df" | "uname" | "sw_vers" | "cal"
            | "uptime" | "whoami" | "id" | "hostname" | "lsof" | "printenv" | "true" | "false"
            | "test" | "[" => true,
            _ => false,
        }
    }

    pub(crate) fn command_prefix(&self) -> Option<Vec<String>> {
        let words = self.words()?;
        let verb = words.first()?;
        if !verb
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            || UNSAFE_PREFIX.contains(&verb.as_str())
        {
            return None;
        }
        let len = if SUBCOMMAND.contains(&verb.as_str()) {
            if !words.get(1).is_some_and(|word| {
                !word.is_empty()
                    && word
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
                    && !word.starts_with('-')
            }) {
                return None;
            }
            2
        } else {
            1
        };
        Some(words[..len].to_vec())
    }

    pub(crate) fn local_script(&self, cwd: &Path) -> Option<(Option<String>, PathBuf)> {
        if self.original.contains(['*', '?', '[', ']', '$']) {
            return None;
        }
        let (first, args) = self.words()?.split_first()?;
        let name = basename(first);
        let (interpreter, script) =
            if INTERPRETERS.contains(&name) || matches!(name, "bun" | "deno") {
                let script = args.first()?;
                if matches!(name, "bun" | "deno") && !script.contains('/') {
                    return None;
                }
                (Some(first.clone()), script)
            } else if first.contains('/') {
                (None, first)
            } else {
                return None;
            };
        if script.is_empty()
            || script.starts_with(['-', '~'])
            || script.contains(['*', '?', '[', ']', '$'])
        {
            return None;
        }
        let resolved = cwd.join(script).canonicalize().ok()?;
        let metadata = resolved.metadata().ok()?;
        if hidden_path(&resolved)
            || !metadata.is_file()
            || (interpreter.is_none() && metadata.permissions().mode() & 0o111 == 0)
        {
            return None;
        }
        Some((interpreter, resolved))
    }
}

#[rustfmt::skip]
const UNSAFE_PREFIX: &[&str] = &[
    "rm", "rmdir", "unlink", "shred", "dd", "diskutil", "mv", "chmod", "chown", "kill",
    "pkill", "killall", "launchctl", "crontab", "defaults", "security", "curl", "wget",
    "fetch", "scp", "rsync", "ssh", "nc", "ncat", "socat", "sh", "bash", "zsh", "dash",
    "ksh", "fish", "python", "python3", "node", "deno", "bun", "perl", "ruby", "osascript",
    "eval", "exec", "env", "xargs", "command", "builtin", "time", "noglob", "nocorrect",
    "find", "fd", "rg", "awk", "gawk", "mawk", "sed", "cp", "ln", "tee", "tar", "php",
    "lua", "swift", "sqlite3", "open",
];

const SUBCOMMAND: &[&str] = &[
    "git", "gh", "brew", "docker", "npm", "pnpm", "yarn", "uv", "kubectl",
];

fn take(input: &mut &str) -> Option<char> {
    let ch = input.chars().next()?;
    *input = &input[ch.len_utf8()..];
    Some(ch)
}

fn scan<'a>(
    input: &mut &'a str,
    line: &mut CommandLine<'a>,
    end: Option<char>,
    next_pipeline: &mut usize,
    depth: usize,
) {
    let mut pipeline = *next_pipeline;
    *next_pipeline += 1;
    if depth > 32 {
        line.advanced = true;
        return;
    }
    while !input.is_empty() {
        let raw = *input;
        let mut words = Vec::new();
        let mut redirects = Vec::new();
        let mut redirect = false;
        let mut pipe = false;
        let mut stop = false;
        let mut suffix_len = 0;
        while let Some(ch) = input.chars().next() {
            if Some(ch) == end {
                suffix_len = ch.len_utf8();
                take(input);
                stop = true;
                break;
            }
            match ch {
                ' ' | '\t' => {
                    take(input);
                }
                '#' => {
                    line.advanced = true;
                    let rest = input.find('\n').map_or("", |index| &input[index..]);
                    suffix_len = input.len() - rest.len();
                    *input = rest;
                    break;
                }
                '&' if input.starts_with("&>") => {
                    line.advanced = true;
                    *input = &input[2..];
                    if input.starts_with('>') {
                        take(input);
                    }
                    redirect = true;
                }
                '\n' | '\r' | ';' | '&' | '|' => {
                    take(input);
                    suffix_len = 1;
                    pipe = ch == '|' && !input.starts_with('|');
                    if input.starts_with(ch) && matches!(ch, '&' | '|')
                        || ch == '|' && input.starts_with('&')
                    {
                        take(input);
                        suffix_len += 1;
                    }
                    line.advanced |= !matches!(ch, '\n' | '\r') && !pipe;
                    break;
                }
                '(' | ')' => {
                    line.advanced = true;
                    take(input);
                    suffix_len = 1;
                    if ch == '(' {
                        let before = input.len();
                        scan(input, line, Some(')'), next_pipeline, depth + 1);
                        suffix_len += before - input.len();
                    }
                    break;
                }
                '<' | '>' if !input[1..].starts_with('(') => {
                    line.advanced = true;
                    take(input);
                    if input.starts_with([ch, '&', '|']) {
                        take(input);
                    }
                    redirect = true;
                }
                _ => {
                    let word = read_word(input, line, end, next_pipeline, depth);
                    if redirect {
                        redirects.push(word);
                        redirect = false;
                    } else if !input.starts_with(['<', '>'])
                        || word.is_empty()
                        || !word.bytes().all(|byte| byte.is_ascii_digit())
                    {
                        words.push(word);
                    }
                }
            }
        }
        let raw = raw[..raw.len() - input.len() - suffix_len].trim();
        if !words.is_empty() || !redirects.is_empty() {
            line.segments.push(Segment {
                raw,
                words,
                redirects,
                pipe,
                pipeline,
            });
        }
        if stop {
            return;
        }
        if !pipe
            && (!raw.is_empty()
                || !line
                    .segments
                    .last()
                    .is_some_and(|segment| segment.pipe && segment.pipeline == pipeline))
        {
            pipeline = *next_pipeline;
            *next_pipeline += 1;
        }
    }
    line.advanced |= end.is_some();
}

fn read_word<'a>(
    input: &mut &'a str,
    line: &mut CommandLine<'a>,
    end: Option<char>,
    next_pipeline: &mut usize,
    depth: usize,
) -> String {
    let mut word = String::new();
    let mut quote = None;
    while let Some(ch) = input.chars().next() {
        let substitution = quote != Some('\'')
            && (input.starts_with("$(")
                || (quote.is_none() && (input.starts_with("<(") || input.starts_with(">("))));
        if substitution || quote != Some('\'') && ch == '`' && end != Some('`') {
            line.advanced = true;
            *input = &input[if substitution { 2 } else { 1 }..];
            scan(
                input,
                line,
                Some(if substitution { ')' } else { '`' }),
                next_pipeline,
                depth + 1,
            );
            word.push('$');
            continue;
        }
        if quote.is_none()
            && (Some(ch) == end
                || matches!(
                    ch,
                    ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')'
                ))
        {
            break;
        }
        take(input);
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '\\' && quote != Some('\'') {
            if let Some(next) = take(input) {
                if next != '\n' {
                    if quote == Some('"') && !matches!(next, '"' | '$' | '`' | '\\') {
                        word.push('\\');
                    }
                    word.push(next);
                } else {
                    line.advanced = true;
                }
            } else {
                line.advanced = true;
            }
        } else if quote != Some('\'') && ch == '$' {
            word.push(ch);
            let home = ["HOME", "{HOME}"].into_iter().find(|variable| {
                input.strip_prefix(variable).is_some_and(|rest| {
                    !rest.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
                })
            });
            if let Some(home) = home {
                word.push_str(home);
                *input = &input[home.len()..];
            } else {
                line.advanced = true;
            }
        } else {
            if quote.is_none() && matches!(ch, '{' | '}') {
                line.advanced = true;
            }
            word.push(ch);
        }
    }
    line.advanced |= quote.is_some();
    word
}

pub(super) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

pub(super) fn assignment(word: &str) -> Option<(&str, &str)> {
    let (key, value) = word.split_once('=')?;
    key.chars()
        .next()
        .filter(|ch| ch.is_ascii_alphabetic() || *ch == '_')?;
    key.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        .then_some((key, value))
}

fn safe_assignment((key, value): (&str, &str)) -> bool {
    match key {
        "LANG" | "LC_ALL" | "LC_CTYPE" | "LC_COLLATE" | "LC_MESSAGES" | "LC_NUMERIC"
        | "LC_MONETARY" | "LC_TIME" | "TZ" => value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '+' | ':')
        }),
        "GIT_OPTIONAL_LOCKS" => matches!(value, "0" | "1"),
        _ => false,
    }
}

fn executable_words(mut words: &[String]) -> &[String] {
    while let Some((word, rest)) = words.split_first() {
        if assignment(word).is_some()
            || matches!(
                basename(word),
                "then"
                    | "do"
                    | "else"
                    | "if"
                    | "elif"
                    | "while"
                    | "until"
                    | "!"
                    | "time"
                    | "noglob"
                    | "nocorrect"
                    | "exec"
                    | "builtin"
                    | "command"
            )
        {
            words = rest;
        } else if matches!(basename(word), "env" | "xargs") {
            let wrapper = basename(word);
            words = rest;
            while let Some((option, rest)) = words.split_first() {
                let has_value = match wrapper {
                    "env" => matches!(option.as_str(), "-u" | "--unset" | "-C" | "--chdir"),
                    _ => matches!(
                        option.as_str(),
                        "-n" | "-P"
                            | "-I"
                            | "-L"
                            | "-s"
                            | "--max-args"
                            | "--max-procs"
                            | "--replace"
                            | "--max-lines"
                            | "--max-chars"
                    ),
                };
                if has_value {
                    words = rest.get(1..).unwrap_or_default();
                } else if option.starts_with('-') || assignment(option).is_some() {
                    words = rest;
                    if option == "--" {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else if word == "--" {
            words = rest;
        } else {
            break;
        }
    }
    words
}

fn catastrophic(args: &[String], cwd: &Path, resolved: &Path, paths: &LocalPaths) -> bool {
    let options = args.iter().take_while(|arg| arg.as_str() != "--");
    options.clone().any(|arg| {
        arg == "--recursive"
            || arg == "--force"
            || ['r', 'R', 'f']
                .into_iter()
                .any(|flag| short_option(arg, flag))
    }) && args.iter().any(|arg| {
        let candidate = if arg == "/*" {
            "/"
        } else {
            arg.trim_end_matches("/*")
        };
        operand_path(candidate, cwd, paths).is_some_and(|path| {
            let path = lexical(&path);
            let target = resolve(&path).unwrap_or_else(|_| path.clone());
            same(&target, Path::new("/"))
                || paths
                    .home_roots()
                    .any(|home| same(&path, home) || same(&target, home))
                || matches!(arg.as_str(), "." | "./" | "./*" | "*" | ".*")
                    && (same(resolved, Path::new("/"))
                        || paths.home_roots().any(|home| same(home, resolved)))
        })
    })
}

fn operand_path(word: &str, cwd: &Path, paths: &LocalPaths) -> Option<PathBuf> {
    if word.is_empty() || word.starts_with('-') || word.contains("://") {
        return None;
    }
    for prefix in ["~", "$HOME", "${HOME}"] {
        if let Some(suffix) = word.strip_prefix(prefix)
            && (suffix.is_empty() || suffix.starts_with('/'))
        {
            return Some(paths.shell_home()?.join(suffix.trim_start_matches('/')));
        }
    }
    Some(cwd.join(word))
}

fn candidates(word: &str) -> impl Iterator<Item = &str> {
    let attached = word.split_once('=').map(|(_, value)| value);
    let tail = word
        .rsplit_once(':')
        .filter(|(_, value)| value.starts_with(['/', '~']))
        .map(|(_, value)| value);
    let short_file = word.strip_prefix("-T").or_else(|| word.strip_prefix("-K"));
    let at_file = word
        .strip_prefix('-')
        .and_then(|option| option.split_once('@'))
        .map(|(_, value)| value);
    std::iter::once(word)
        .chain(attached)
        .chain(tail)
        .chain(short_file)
        .chain(at_file)
        .map(|value| value.trim_start_matches('@'))
}

fn search_operands(args: &[String]) -> Vec<&str> {
    let mut seen_pattern = false;
    let mut options = true;
    let mut paths = Vec::new();
    let mut positionals = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with("--") {
            let (flag, value) = arg.split_once('=').unwrap_or((arg, ""));
            match flag {
                "--regexp" => {
                    seen_pattern = true;
                    if value.is_empty() {
                        args.next();
                    }
                }
                "--file" | "--ignore-file" | "--exclude-from" | "--pre" => {
                    seen_pattern |= flag == "--file";
                    paths.extend(if value.is_empty() {
                        args.next()
                    } else {
                        Some(value)
                    });
                }
                "--files" => seen_pattern = true,
                "--after-context" | "--before-context" | "--context" | "--max-count" | "--glob"
                | "--include" | "--exclude" | "--exclude-dir" | "--type" | "--type-not"
                | "--encoding" | "--max-depth" | "--max-filesize" | "--threads" | "--sort"
                | "--sortr" => {
                    if value.is_empty() {
                        args.next();
                    }
                }
                _ => paths.push(arg),
            }
        } else if options && arg.starts_with('-') && arg.len() > 1 {
            for (index, flag) in arg[1..].char_indices() {
                if matches!(flag, 'e' | 'f' | 'A' | 'B' | 'C' | 'm' | 'g') {
                    let value = &arg[index + 2..];
                    let value = if value.is_empty() {
                        args.next()
                    } else {
                        Some(value)
                    };
                    seen_pattern |= matches!(flag, 'e' | 'f');
                    if flag == 'f' {
                        paths.extend(value);
                    }
                    break;
                }
            }
        } else {
            positionals.push(arg);
        }
    }
    paths.extend(positionals.into_iter().skip(usize::from(!seen_pattern)));
    paths
}

fn short_option(arg: &str, option: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|flags| !flags.starts_with('-') && flags.contains(option))
}

fn uniq_inputs(args: &[String]) -> usize {
    let mut options = true;
    let mut skip = false;
    let mut operands = 0;
    for arg in args {
        if skip {
            skip = false;
        } else if options && arg == "--" {
            options = false;
        } else if options
            && matches!(
                arg.as_str(),
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            )
        {
            skip = true;
        } else if !options || !arg.starts_with('-') || arg == "-" {
            operands += 1;
        }
    }
    operands
}

fn git_subcommand(
    mut args: &[String],
    mut change_dir: impl FnMut(&str),
) -> (Option<&str>, &[String]) {
    while let Some((arg, rest)) = args.split_first() {
        match arg.as_str() {
            "--no-pager" | "-P" | "--no-optional-locks" => args = rest,
            "-C" => {
                let Some((dir, tail)) = rest.split_first() else {
                    break;
                };
                change_dir(dir);
                args = tail;
            }
            option if option.starts_with('-') => break,
            subcommand => return (Some(subcommand), rest),
        }
    }
    (None, args)
}

fn git_readonly(args: &[String]) -> bool {
    let (subcommand, args) = git_subcommand(args, |_| {});
    if args.iter().any(|arg| {
        [
            "--output",
            "--ext-diff",
            "--textconv",
            "--exec",
            "--open-files",
            "--config-env",
        ]
        .iter()
        .any(|flag| arg.split_once('=').map_or(arg.as_str(), |(key, _)| key) == *flag)
    }) {
        return false;
    }
    match subcommand {
        Some(
            "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "cat-file"
            | "blame" | "describe" | "shortlog" | "grep" | "rev-list" | "name-rev" | "merge-base"
            | "for-each-ref" | "show-ref" | "count-objects" | "version",
        ) => true,
        Some("branch") => {
            args.is_empty()
                || args.iter().all(|arg| {
                    matches!(
                        arg.as_str(),
                        "--list"
                            | "--show-current"
                            | "--all"
                            | "--remotes"
                            | "-a"
                            | "-r"
                            | "-v"
                            | "-vv"
                    )
                })
        }
        Some("tag") => args.is_empty() || args == ["--list"] || args == ["-l"],
        Some("remote") => args.is_empty() || args == ["-v"] || args == ["--verbose"],
        Some("config") => {
            args == ["-l"]
                || args == ["--list"]
                || matches!(args, [flag, _] if matches!(flag.as_str(), "--get" | "--get-all" | "--get-regexp"))
        }
        _ => false,
    }
}

fn operand_redline(
    paths: &LocalPaths,
    path: &Path,
    network: bool,
    read: bool,
) -> Option<&'static str> {
    let resolved = resolve(path).unwrap_or_else(|_| lexical(path));
    match paths.classify(path, &resolved) {
        PathClass::SensitiveCredential => Some("访问敏感凭据或私密库"),
        PathClass::OwnConfig | PathClass::OwnCredentials if network => {
            Some("通过网络发送 Cortana 的 API Key 或凭据")
        }
        PathClass::OwnCredentials if !read => Some("修改 Cortana 的凭据"),
        _ => None,
    }
}

fn has_glob(word: &str) -> bool {
    word.contains(['*', '?']) || (word.contains('[') && word.contains(']'))
}

// Check concrete paths matched by ordinary globs, including symlinks in a
// matched component. Cap the scan so an authorization check stays bounded.
fn glob_paths(path: &Path, budget: &mut usize) -> (Vec<PathBuf>, bool) {
    let mut paths = vec![PathBuf::new()];
    for part in path.components() {
        let Some(pattern) = part.as_os_str().to_str().filter(|part| has_glob(part)) else {
            for path in &mut paths {
                path.push(part);
            }
            continue;
        };
        if pattern.contains("**") {
            return (Vec::new(), true);
        }
        let Ok(pattern) = CString::new(pattern) else {
            return (Vec::new(), *budget == 0);
        };
        let mut matches = Vec::new();
        for path in paths {
            if *budget == 0 {
                break;
            }
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.take(*budget) {
                    *budget -= 1;
                    let Ok(entry) = entry else { continue };
                    let Ok(name) = CString::new(entry.file_name().as_encoded_bytes()) else {
                        continue;
                    };
                    // Both strings are NUL-terminated and live across the call.
                    if unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), libc::FNM_PERIOD) }
                        == 0
                    {
                        matches.push(entry.path());
                    }
                }
            }
        }
        paths = matches;
    }
    (paths, *budget == 0)
}
