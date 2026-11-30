use std::{
    borrow::Cow,
    fs, io,
    path::{Component, Path, PathBuf},
};

use cortana_core::ToolError;

use crate::{ApprovalMode, ApprovalReason, FilesConfig};

pub(super) fn expand(path: &str, home: Option<&Path>) -> Result<PathBuf, ToolError> {
    if path.is_empty() || path.contains('\0') {
        return Err("path must be nonempty and cannot contain NUL bytes.".into());
    }
    let path = if let Some(suffix) = path.strip_prefix('~') {
        if !suffix.is_empty() && !suffix.starts_with('/') {
            return Err("Only ~ and ~/ can be expanded in a file path.".into());
        }
        let home = home
            .filter(|home| home.is_absolute())
            .ok_or("Cannot expand ~ because HOME is unavailable.")?;
        home.join(suffix.trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    };
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err("Expected an absolute path or a path starting with ~/.".into());
    }
    Ok(path)
}

fn push_component(path: &mut PathBuf, component: Component<'_>) {
    match component {
        Component::ParentDir => {
            path.pop();
        }
        Component::CurDir => (),
        component => path.push(component.as_os_str()),
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        push_component(&mut result, component);
    }
    result
}

pub(super) fn resolve(path: &Path) -> io::Result<PathBuf> {
    let mut base = path;
    let mut missing = Vec::new();
    loop {
        match base.canonicalize() {
            Ok(mut resolved) => {
                for &component in missing.iter().rev() {
                    push_component(&mut resolved, component);
                }
                // A .. in the missing suffix can expose an existing link after normalization.
                if missing.contains(&Component::ParentDir) {
                    return resolve(&resolved);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(base) {
                    // A dangling link is an existing entry. Never treat it as a new file.
                    Ok(_) => return Err(error),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
                let parent = base.parent().ok_or(error)?;
                missing.push(base.components().next_back().expect("path has a parent"));
                base = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn hides_text(path: &Path) -> bool {
    path.to_str().is_none_or(|text| {
        text.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}' | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'
                )
        })
    })
}

pub(super) fn shown(path: &Path) -> Cow<'_, str> {
    if hides_text(path) {
        format!("{path:?}").into()
    } else {
        path.to_string_lossy()
    }
}

pub(super) fn approval(
    config: &FilesConfig,
    display: &Path,
    resolved: Option<&Path>,
    read: bool,
) -> Option<ApprovalReason> {
    match config.approval {
        ApprovalMode::Ask => return Some(ApprovalReason::Policy),
        ApprovalMode::Allow => return None,
        ApprovalMode::Auto => (),
    }
    restriction(config, display, resolved, read).or((!read).then_some(ApprovalReason::Write))
}

pub(super) fn restriction(
    config: &FilesConfig,
    display: &Path,
    resolved: Option<&Path>,
    read: bool,
) -> Option<ApprovalReason> {
    if hides_text(display) || resolved.is_some_and(hides_text) {
        return Some(ApprovalReason::HiddenChars);
    }

    let protected: Vec<_> = config
        .protected_paths
        .iter()
        .flat_map(|path| [Some(lexical(path)), resolve(path).ok()])
        .flatten()
        .collect();
    let allowed = resolved
        .filter(|_| read)
        .and_then(|path| allowed_read_dirs(config, path));
    let lexical = lexical(display);
    for path in std::iter::once(lexical.as_path()).chain(resolved) {
        // The default data directory is itself .cortana. Ignore that component only
        // on the allowed resource route within application-protected storage.
        let exempt_prefix = allowed
            .iter()
            .flatten()
            .filter(|dir| path.starts_with(dir) && protected.iter().any(|p| dir.starts_with(p)))
            .map(|dir| dir.iter().count())
            .max()
            .unwrap_or(0);
        if sensitive_name(path)
            || sensitive_location(path, exempt_prefix)
            || protected
                .iter()
                .any(|prefix| path == prefix || (allowed.is_none() && path.starts_with(prefix)))
        {
            return Some(ApprovalReason::SensitivePath);
        }
    }
    None
}

fn allowed_read_dirs(config: &FilesConfig, resolved: &Path) -> Option<[PathBuf; 2]> {
    let dirs = config.allowed_read_dirs.iter().find_map(|dir| {
        // The directory itself must exist as a directory. A replaced cache root
        // must not start granting exemptions elsewhere.
        if !fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
            return None;
        }
        let real = dir.canonicalize().ok()?;
        let rest = resolved.strip_prefix(&real).ok()?;
        (!rest.as_os_str().is_empty()).then(|| [lexical(dir), real])
    })?;
    fs::symlink_metadata(resolved)
        .is_ok_and(|metadata| metadata.is_file())
        .then_some(dirs)
}

fn sensitive_location(path: &Path, exempt_prefix: usize) -> bool {
    let parts: Vec<_> = path.iter().map(|part| part.to_ascii_lowercase()).collect();
    let names: Vec<_> = parts
        .iter()
        .map(|part| part.to_str().unwrap_or(""))
        .collect();
    names.iter().enumerate().any(|(index, name)| match *name {
        ".cortana" => index >= exempt_prefix,
        ".ssh" | ".gnupg" | ".aws" | ".azure" | ".kube" | ".docker" | ".config" | ".claude"
        | ".codex" | ".password-store" | ".1password" | "1password" | "bitwarden" | "keychains" => {
            true
        }
        _ => false,
    }) || names.windows(2).any(|pair| {
        matches!(
            pair,
            [
                "library",
                "messages"
                    | "mail"
                    | "safari"
                    | "cookies"
                    | "accounts"
                    | "group containers"
                    | "launchagents"
                    | "launchdaemons"
            ]
        )
    }) || names.windows(3).any(|triple| {
        matches!(
            triple,
            [
                "library",
                "application support",
                "microsoft edge" | "firefox" | "arc" | "brave"
            ]
        )
    }) || names
        .windows(4)
        .any(|parts| parts == ["library", "application support", "google", "chrome"])
        || matches!(
            names.as_slice(),
            [
                "/",
                "etc",
                "shadow" | "master.passwd" | "sudoers" | "sudoers.d",
                ..
            ] | [
                "/",
                "private",
                "etc",
                "shadow" | "master.passwd" | "sudoers" | "sudoers.d",
                ..
            ]
        )
}

fn sensitive_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let name = lower.as_str();
    if name.starts_with(".env.")
        || matches!(
            name,
            ".env"
                | ".envrc"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | ".pgpass"
                | ".my.cnf"
                | ".htpasswd"
                | ".dockercfg"
                | "credentials.toml"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "id_xmss"
                | ".zsh_history"
                | ".bash_history"
                | ".sh_history"
                | ".python_history"
                | ".node_repl_history"
                | ".psql_history"
                | ".mysql_history"
                | ".sqlite_history"
                | "fish_history"
                | "cookies"
                | "cookies.sqlite"
                | "login data"
                | "web data"
                | "local state"
                | "key4.db"
                | "logins.json"
                | ".zshrc"
                | ".zshenv"
                | ".zprofile"
                | ".zlogin"
                | ".zlogout"
                | ".bashrc"
                | ".bash_profile"
                | ".bash_login"
                | ".profile"
                | ".inputrc"
                | ".gitconfig"
                | "config.fish"
        )
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "pem" | "p12" | "pfx" | "key" | "jks" | "keystore" | "kdbx" | "ovpn"
            )
        })
    {
        return true;
    }
    let mut tokens = name.split(['-', '_', '.']).peekable();
    while let Some(token) = tokens.next() {
        if matches!(
            token,
            "credential"
                | "credentials"
                | "secret"
                | "secrets"
                | "password"
                | "passwords"
                | "passwd"
                | "apikey"
                | "apikeys"
                | "keychain"
                | "wallet"
        ) || (token == "api" && matches!(tokens.peek(), Some(&"key" | &"keys")))
        {
            return true;
        }
    }
    false
}
