use std::{io, path::Path, process::Command};

/// A process list source. Tests supply fixtures directly.
pub(super) type Processes = fn() -> io::Result<String>;

/// Read the local process list without interacting with the listed processes.
pub(super) fn ps() -> io::Result<String> {
    let output = Command::new("/bin/ps")
        .arg("-axo")
        .arg("pid=,args=")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps did not succeed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Find a standalone Telegram command, other than this host, that may use `config`.
///
/// `default` is the file a command without `--config` reads. A relative `--config`
/// path or an unknown default cannot be resolved here, so it counts as the same file.
pub(super) fn legacy_pid(
    processes: &str,
    own_pid: u32,
    config: &Path,
    default: Option<&Path>,
) -> Option<u32> {
    processes
        .lines()
        .filter_map(|row| {
            let (pid, argv) = row.trim_start().split_once(char::is_whitespace)?;
            let pid = pid.parse::<u32>().ok()?;
            let other = telegram_config(argv.trim())?;
            let other = match other.map(Path::new) {
                Some(path) if path.is_absolute() => Some(path),
                Some(_) => None,
                None => default,
            };
            let shared = other.is_none_or(|other| same_file(other, config));
            (pid != own_pid && pid != 0 && shared).then_some(pid)
        })
        .min()
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The `--config` argument of a `cortana telegram` command line, or `Some(None)` without one.
pub(super) fn telegram_config(argv: &str) -> Option<Option<&str>> {
    let (first, rest) = argv.split_once(char::is_whitespace)?;
    if Path::new(first)
        .file_name()
        .is_some_and(|name| name == "cortana")
    {
        return telegram_args(rest);
    }
    if !first.contains('/') {
        return None;
    }
    // ps flattens argv. Permit spaces within a binary path, with no preceding
    // command and separate absolute path.
    argv.match_indices("/cortana")
        .find_map(|(index, basename)| {
            let args = &argv[index + basename.len()..];
            (!argv[..index].contains(" /") && args.starts_with(char::is_whitespace))
                .then(|| telegram_args(args))
                .flatten()
        })
}

fn telegram_args(args: &str) -> Option<Option<&str>> {
    let args = args.trim();
    if args == "telegram" {
        return Some(None);
    }
    let rest = args
        .strip_prefix("--config")
        .filter(|rest| rest.starts_with(char::is_whitespace))?;
    let Some((path, "telegram")) = rest.trim().rsplit_once(char::is_whitespace) else {
        return None;
    };
    let path = path.trim();
    (!path.is_empty() && !path.starts_with('-')).then_some(Some(path))
}
