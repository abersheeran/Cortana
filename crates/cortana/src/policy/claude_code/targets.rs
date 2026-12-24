use std::{
    fs,
    path::{Path, PathBuf},
};

use cortana_claude_code::{Permission, SessionInfo};
use cortana_files::{expand, resolve};
use serde::Serialize;

use super::{Category, ClaudeCodePolicy, input};
use crate::policy::{
    CommandLine, LocalPaths, PathClass, hidden_path, hides_command_text, paths::lexical, shell,
    under,
};

pub(super) const INVALID: &str = "无法核实请求路径";
pub(super) const HIDDEN: &str = "工具名、命令或路径含隐形控制字符";

/// One addressed path as written and as resolved through existing symlinks.
#[derive(PartialEq, Serialize)]
pub(super) struct Target {
    /// Normalized absolute path before following links.
    path: PathBuf,
    resolved_path: PathBuf,
    outside_cwd: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unresolved: bool,
}

impl Target {
    fn new(
        raw: &Path,
        cwd: &Path,
        resolved_cwd: &Path,
        shell_operand: bool,
    ) -> Result<Self, &'static str> {
        if hidden_path(raw) {
            return Err(HIDDEN);
        }
        if !raw.is_absolute() {
            return Err(INVALID);
        }
        // On shell operands a trailing slash can hide a broken link from
        // symlink_metadata. Keep strict paths exactly as supplied.
        let raw = if shell_operand {
            raw.components().as_path()
        } else {
            raw
        };
        // Resolve before collapsing .. so a symlink followed by .. cannot
        // silently redirect the operation outside the lexical directory.
        let (resolved_path, unresolved) = match resolve(raw) {
            Ok(path) => (path, false),
            Err(_) if shell_operand => (unresolved_operand(raw), true),
            Err(_) => return Err(INVALID),
        };
        if hidden_path(&resolved_path) {
            return Err(HIDDEN);
        }
        let path = lexical(raw);
        let outside_cwd = !under(&path, cwd) || !under(&resolved_path, resolved_cwd);
        Ok(Self {
            path,
            resolved_path,
            outside_cwd,
            unresolved,
        })
    }

    /// Both spellings participate in cross-tool denial matching.
    pub(super) fn paths(&self) -> [&Path; 2] {
        [&self.path, &self.resolved_path]
    }
}

// An argument may be a revision or expression, but a dangling link can
// still point into a protected location. Preserve the suffix below a link
// and bound the walk in case of a cycle.
fn unresolved_operand(raw: &Path) -> PathBuf {
    let mut path = raw.to_owned();
    for _ in 0..40 {
        let Some(next) = path
            .ancestors()
            .take_while(|p| !p.exists())
            .find_map(|link| {
                let target = link.parent()?.join(fs::read_link(link).ok()?);
                Some(target.join(path.strip_prefix(link).ok()?))
            })
        else {
            break;
        };
        path = next.components().as_path().to_owned();
        if let Ok(resolved) = resolve(&path) {
            return resolved;
        }
    }
    lexical(&path)
}

/// Screened targets of one permission request.
#[derive(Default, PartialEq)]
pub(super) struct Targets {
    /// Explicit operands and implicit file-tool roots.
    pub(super) items: Vec<Target>,
    resolved_cwd: PathBuf,
    /// May modify a system or persistence location.
    pub(super) system_write: bool,
    /// A verified local read with no dynamic operations.
    pub(super) routine: bool,
    /// A verified, non-destructive local development command under Shell allow mode.
    pub(super) routine_dev: bool,
    /// A verified local write covered by the file authorization configuration.
    pub(super) routine_write: bool,
}

impl Targets {
    /// Apply local hard gates without consulting allow rules or topic grants.
    pub(super) fn inspect(
        &mut self,
        policy: &ClaudeCodePolicy,
        session: &SessionInfo,
        request: &Permission,
    ) -> Result<(), &'static str> {
        if hides_command_text(&request.tool) || hidden_path(&session.cwd) {
            return Err(HIDDEN);
        }
        let paths = &policy.local.paths;
        let cwd = &session.cwd;
        self.resolved_cwd = resolve(cwd).map_err(|_| INVALID)?;
        let resolved = &self.resolved_cwd;
        let base = lexical(cwd);
        let category = Category::of(&request.tool);
        let mut candidates = Vec::new();
        if let Some(path) = &request.blocked_path {
            candidates.push(file_path(path, cwd, paths)?);
        }
        let start = candidates.len();
        if let Some(values) = request.input.get("paths") {
            for value in values.as_array().ok_or(INVALID)? {
                let path = value
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or(INVALID)?;
                candidates.push(file_path(path, cwd, paths)?);
            }
        }
        if request.tool == "ApplyPatch"
            && candidates.len() == start
            && request.input["file_path"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(INVALID);
        }
        if matches!(category, Category::ReadLocal | Category::WriteLocal) {
            for key in ["file_path", "notebook_path", "path"] {
                if let Some(value) = request.input.get(key) {
                    let path = file_path(value.as_str().ok_or(INVALID)?, cwd, paths)?;
                    if !candidates[start..].contains(&path) {
                        candidates.push(path);
                    }
                }
            }
            if candidates.len() == start {
                if !matches!(request.tool.as_str(), "Glob" | "Grep" | "LS") {
                    return Err(INVALID);
                }
                candidates.push(cwd.clone());
            }
            // A glob can itself address a different directory. Inspect the
            // literal prefix without recursively walking the owner's tree.
            let pattern = match request.tool.as_str() {
                "Glob" => request.input["pattern"].as_str(),
                "Grep" => request.input["glob"].as_str(),
                _ => None,
            };
            if let Some(pattern) = pattern {
                if hidden_path(Path::new(pattern)) {
                    return Err(HIDDEN);
                }
                let root = candidates.last().expect("file root or cwd");
                let prefix = pattern
                    .split(['*', '?', '[', '{'])
                    .next()
                    .unwrap_or_default();
                if !prefix.is_empty() {
                    candidates.push(file_path(prefix, root, paths)?);
                }
            }
        }
        let mut hard = None;
        let mut read_only = category == Category::ReadLocal;
        self.routine = read_only;
        let mut dev_command = false;
        let mut operands_complete = true;
        let mut shell_redlines = None;
        // Cwd (index 0), blocked_path and file targets always resolve strictly.
        let strict_targets = candidates.len();
        let mut masked = None;
        if category == Category::Shell {
            let command = request.input["command"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("无法核实命令")?;
            let line = CommandLine::parse(command);
            let redlines = line.check_redlines(paths, cwd);
            shell_redlines = Some(redlines);
            hard = redlines.err();
            if policy.shell_rules.asks(command, &line) {
                hard.get_or_insert("命中 shell.ask 规则");
            }
            // The shared shell policy also permits routine directory creation.
            // Claude's local shortcut is limited to reads.
            read_only = line.routine(paths, cwd, false)
                && line.segments.iter().all(|s| {
                    s.executable_words()
                        .first()
                        .is_some_and(|w| shell::basename(w) != "mkdir")
                });
            self.routine = read_only
                && redlines == Ok(true)
                && !command.contains(['$', '{', '}'])
                && command.len() <= 16 * 1024;
            operands_complete = operands(&line, cwd, paths, &mut candidates);
            self.routine &= operands_complete;
            dev_command = policy.shell_mode == crate::policy::ApprovalMode::Allow
                && static_dev_command(&line, command);
            // Inspect original operands locally. Only retain paths that are
            // still present after masking (e.g. curl -u splits off a secret).
            let clean = input::redact(command);
            if clean != command {
                let mut safe = Vec::new();
                operands(&CommandLine::parse(&clean), cwd, paths, &mut safe);
                masked = Some(safe);
            }
        }
        // The cwd is screened but only explicit operands participate in matching.
        for (i, raw) in std::iter::once(cwd).chain(&candidates).enumerate() {
            let shell_operand = i > strict_targets;
            let target = Target::new(raw, &base, resolved, shell_operand)?;
            for path in target.paths() {
                let reason = match paths.classify(path, path) {
                    PathClass::SensitiveCredential => Some("访问敏感凭据或私密库"),
                    PathClass::OwnConfig | PathClass::OwnCredentials => {
                        Some("访问 Cortana 的配置或凭据文件")
                    }
                    PathClass::OwnData => Some("访问 Cortana 自身数据目录"),
                    PathClass::SystemOrPersistence => {
                        self.routine &= read_only;
                        self.system_write |= !read_only
                            && matches!(category, Category::WriteLocal | Category::Shell);
                        None
                    }
                    PathClass::Normal => None,
                };
                hard = hard.or(reason);
            }
            if policy
                .local
                .file_rules
                .ask
                .iter()
                .any(|rule| rule.asks(&target.path, &target.resolved_path))
            {
                hard.get_or_insert("命中 files.ask 规则");
            }
            if i != 0 {
                self.routine &= !target.outside_cwd && !target.unresolved;
                if masked
                    .as_ref()
                    .is_none_or(|safe| !shell_operand || safe.contains(raw))
                {
                    self.items.push(target);
                }
            }
        }
        let all_local = self
            .items
            .iter()
            .all(|target| !target.outside_cwd && !target.unresolved);
        self.routine_dev = category == Category::Shell
            && dev_command
            && operands_complete
            && shell_redlines == Some(Ok(true))
            && hard.is_none()
            && !self.system_write
            && all_local
            && request.input["command"]
                .as_str()
                .is_some_and(|command| command.len() <= 16 * 1024);
        if category == Category::Shell && !request.input["network"].is_null() {
            self.routine = false;
            self.routine_dev = false;
        }
        self.routine_write = category == Category::WriteLocal
            && hard.is_none()
            && !self.system_write
            && !self.items.is_empty()
            && all_local
            && (policy.local.file_mode == crate::policy::ApprovalMode::Allow
                || self.items.iter().all(|target| {
                    policy
                        .local
                        .file_rules
                        .allow
                        .iter()
                        .any(|rule| rule.allows(&target.resolved_path))
                }));
        hard.map_or(Ok(()), Err)
    }
}

fn static_dev_command(line: &CommandLine<'_>, command: &str) -> bool {
    if line.is_advanced()
        || !line.single_simple()
        || command.contains(['$', '{', '}', '`'])
        || command.contains("<(")
        || command.contains(">(")
        || line
            .segments
            .iter()
            .any(|segment| !segment.redirects.is_empty())
    {
        return false;
    }
    let Some(segment) = line.segments.first() else {
        return false;
    };
    let words = segment.executable_words();
    let Some(program) = words.first().map(|word| shell::basename(word)) else {
        return false;
    };
    let args = &words[1..];
    let lower = args
        .iter()
        .map(|arg| arg.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "-c")
        || lower.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "install"
                    | "publish"
                    | "deploy"
                    | "push"
                    | "reset"
                    | "clean"
                    | "rebase"
                    | "restore"
                    | "checkout"
                    | "drop"
                    | "clear"
                    | "-f"
                    | "--force"
                    | "-g"
                    | "--global"
                    | "--eval"
                    | "-e"
                    | "--script"
                    | "--unsafe"
            )
        })
    {
        return false;
    }
    match program {
        "cargo" => {
            let subcommand = lower
                .iter()
                .find(|arg| !arg.starts_with('+') && !arg.starts_with('-'));
            subcommand.is_some_and(|arg| {
                matches!(
                    arg.as_str(),
                    "test"
                        | "check"
                        | "build"
                        | "clippy"
                        | "fmt"
                        | "doc"
                        | "bench"
                        | "metadata"
                        | "tree"
                        | "nextest"
                )
            })
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            let safe = ["test", "build", "lint", "typecheck", "check", "format"];
            if lower.iter().any(|arg| arg == "exec" || arg == "dlx") {
                return false;
            }
            match lower.first().map(String::as_str) {
                Some(first) if safe.contains(&first) => true,
                Some("run") => lower
                    .get(1)
                    .map(String::as_str)
                    .is_some_and(|script| safe.contains(&script)),
                _ => false,
            }
        }
        "pytest" | "mypy" | "ruff" | "flake8" | "black" | "tsc" | "eslint" | "vitest" | "jest" => {
            true
        }
        "go" => lower
            .first()
            .is_some_and(|arg| matches!(arg.as_str(), "test" | "build" | "vet")),
        "ctest" => true,
        "make" | "just" => {
            let targets: Vec<&str> = lower
                .iter()
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-') && !arg.contains('='))
                .collect();
            targets.is_empty()
                || targets.iter().all(|target| {
                    matches!(
                        *target,
                        "test" | "build" | "check" | "lint" | "fmt" | "format" | "all"
                    )
                })
        }
        "mvn" => {
            let goals: Vec<&str> = lower
                .iter()
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-'))
                .collect();
            !goals.is_empty()
                && goals
                    .iter()
                    .all(|goal| matches!(*goal, "test" | "compile" | "test-compile" | "verify"))
        }
        "gradle" | "gradlew" => {
            let tasks: Vec<&str> = lower
                .iter()
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-'))
                .collect();
            !tasks.is_empty()
                && tasks
                    .iter()
                    .all(|task| matches!(*task, "test" | "build" | "check" | "classes"))
        }
        "git" => static_git(args),
        _ => false,
    }
}

fn static_git(args: &[String]) -> bool {
    let mut subcommand = None;
    let mut rest: &[String] = &[];
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-C" {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        if matches!(arg.as_str(), "--no-pager" | "-P" | "--literal-pathspecs") {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return false;
        }
        subcommand = Some(arg.to_ascii_lowercase());
        rest = &args[index + 1..];
        break;
    }
    let Some(subcommand) = subcommand else {
        return false;
    };
    let rest_lower = rest
        .iter()
        .map(|arg| arg.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if rest_lower.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--force" | "--amend" | "--no-verify" | "--delete"
        )
    }) {
        return false;
    }
    match subcommand.as_str() {
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "blame" => true,
        "branch" => {
            !rest.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-d" | "-D"
                        | "-f"
                        | "-m"
                        | "-M"
                        | "-c"
                        | "-C"
                        | "--move"
                        | "--copy"
                        | "--set-upstream-to"
                        | "--unset-upstream"
                        | "--edit-description"
                ) || arg.starts_with("--set-upstream-to=")
            }) && rest.iter().all(|arg| arg.starts_with('-'))
        }
        "stash" => rest_lower
            .iter()
            .find(|arg| !arg.starts_with('-'))
            .is_some_and(|arg| matches!(arg.as_str(), "list" | "show")),
        _ => false,
    }
}

fn file_path(text: &str, cwd: &Path, paths: &LocalPaths) -> Result<PathBuf, &'static str> {
    if text.is_empty() || text.contains('\0') {
        return Err(INVALID);
    }
    if text.starts_with('~') {
        expand(text, paths.home.as_deref()).map_err(|_| INVALID)
    } else {
        Ok(cwd.join(text))
    }
}

// Use the shell parser's unquoted words, redirects, attached options, HOME
// expansion and bounded glob scan. Never evaluate a child-supplied expression.
fn operands(
    line: &CommandLine<'_>,
    cwd: &Path,
    paths: &LocalPaths,
    out: &mut Vec<PathBuf>,
) -> bool {
    let mut complete = true;
    let mut budget = shell::GLOB_SCAN_BUDGET;
    let mut base = cwd.to_owned();
    for segment in &line.segments {
        let executable = segment.executable_words();
        let program = executable.first().map(|s| shell::basename(s));
        let interpreter = program.is_some_and(|p| shell::INTERPRETERS.contains(&p));
        // Redirections, wrappers and assignments belong to the shell's cwd,
        // even when Git subsequently changes its own working directory.
        let prefix = &segment.words[..segment.words.len() - executable.len()];
        for word in prefix
            .iter()
            .chain(&segment.redirects)
            .chain(executable.first().filter(|word| word.contains('/')))
        {
            complete &= inspect_word(word, &base, paths, out, &mut budget, false);
        }

        let args = executable.get(1..).unwrap_or_default();
        let search = match program {
            Some("grep" | "egrep" | "fgrep" | "rg") => Some(args),
            Some("git") => {
                let (subcommand, rest) = shell::git_subcommand(args, |_| {});
                (subcommand == Some("grep")).then_some(rest)
            }
            _ => None,
        };
        // Keep the options before "git grep" so repeated -C directories
        // are checked relative to one another. Grep's own -C means context.
        let leading = match search {
            Some(rest) if program == Some("git") => &args[..args.len() - rest.len() - 1],
            Some(_) => &[][..],
            None => args,
        };
        let mut dir = base.clone();
        let mut git_cd = false;
        for word in leading {
            if program == Some("git") && word == "-C" {
                git_cd = true;
                continue;
            }
            // A multi-word echo argument is prose. Leave it intact for review.
            if program == Some("echo") && word.contains(char::is_whitespace) {
                complete = false;
            }
            complete &= inspect_word(word, &dir, paths, out, &mut budget, interpreter);
            if git_cd || matches!(program, Some("cd" | "pushd")) && !word.starts_with('-') {
                if let Some(path) = shell::operand_path(word, &dir, paths) {
                    dir = path;
                } else {
                    complete = false;
                }
                if !git_cd {
                    base = dir.clone();
                }
                git_cd = false;
            }
        }
        if let Some(search) = search {
            for word in shell::search_operands(search) {
                complete &= inspect_word(word, &dir, paths, out, &mut budget, false);
            }
        }
    }
    complete
}

fn inspect_word(
    word: &str,
    dir: &Path,
    paths: &LocalPaths,
    out: &mut Vec<PathBuf>,
    budget: &mut usize,
    interpreter: bool,
) -> bool {
    let mut complete = true;
    // Inspect literal paths embedded in interpreter arguments without
    // treating the whole script or an expansion as a file name.
    let embedded = interpreter
        .then_some(word)
        .into_iter()
        .flat_map(|text| text.split(|c: char| c.is_whitespace() || "'\"(),;".contains(c)))
        .filter(|part| *part != word && (part.contains('/') || part.starts_with('.')));
    for candidate in shell::candidates(word).chain(embedded) {
        if candidate.starts_with("file://") {
            if let Some(path) = url::Url::parse(candidate)
                .ok()
                .and_then(|url| url.to_file_path().ok())
            {
                out.push(path);
            }
            complete = false;
            continue;
        }
        if candidate.contains("://") || candidate.is_empty() || candidate.starts_with('-') {
            continue;
        }
        let home = ["~", "$HOME", "${HOME}"].into_iter().find_map(|prefix| {
            candidate
                .strip_prefix(prefix)
                .filter(|tail| tail.is_empty() || tail.starts_with('/'))
        });
        let literal = home.unwrap_or(candidate);
        if literal.contains(['$', '{', '}', '\n', '\r'])
            || literal.starts_with('~')
            || literal.split('/').any(|part| part.len() > 255)
        {
            complete = false;
            continue;
        }
        let Some(path) = shell::operand_path(candidate, dir, paths) else {
            complete = false;
            continue;
        };
        if let (Some(suffix), Some(real)) = (home, paths.home.as_deref())
            && paths.shell_home() != Some(real)
        {
            complete &= push_operand(real.join(suffix.trim_start_matches('/')), out, budget);
        }
        complete &= push_operand(path, out, budget);
    }
    complete
}

fn push_operand(path: PathBuf, out: &mut Vec<PathBuf>, budget: &mut usize) -> bool {
    let mut complete = true;
    if shell::has_glob(&path.to_string_lossy()) {
        let (matches, exhausted) = shell::glob_paths(&path, budget);
        complete = !exhausted;
        out.extend(matches);
    }
    out.push(path);
    complete
}
