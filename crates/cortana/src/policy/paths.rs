use std::path::{Component, Path, PathBuf};

use cortana_core::BoxError;
use cortana_files::resolve;

pub(crate) fn invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
            '\u{00AD}' | '\u{034F}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}'
            | '\u{070F}' | '\u{0890}'..='\u{0891}' | '\u{08E2}' | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}' | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}'
            | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
}

pub(crate) fn hides_path_text(text: &str) -> bool {
    text.chars().any(invisible)
}

pub(crate) fn hides_command_text(text: &str) -> bool {
    text.chars()
        .any(|ch| !matches!(ch, '\n' | '\r' | '\t') && invisible(ch))
}

pub(crate) fn hidden_path(path: &Path) -> bool {
    path.to_str().is_none_or(hides_path_text)
}

pub(crate) fn under(path: &Path, parent: &Path) -> bool {
    strip_root(path, parent).is_some()
}

/// Strip a policy root using the same component comparison as containment checks.
pub(crate) fn strip_root<'a>(path: &'a Path, parent: &Path) -> Option<&'a Path> {
    let mut actual = path.components();
    for expected in parent.components() {
        let component = actual.next()?;
        // A drive rule also protects the corresponding verbatim canonical path.
        #[cfg(windows)]
        if let (Component::Prefix(a), Component::Prefix(b)) = (component, expected) {
            use std::path::Prefix::{Disk, VerbatimDisk};
            if let (Disk(a) | VerbatimDisk(a), Disk(b) | VerbatimDisk(b)) = (a.kind(), b.kind())
                && a.eq_ignore_ascii_case(&b)
            {
                continue;
            }
        }
        let (a, b) = (component.as_os_str(), expected.as_os_str());
        if a != b
            && !(cfg!(any(windows, target_os = "macos"))
                && a.as_encoded_bytes()
                    .eq_ignore_ascii_case(b.as_encoded_bytes()))
        {
            return None;
        }
    }
    Some(actual.as_path())
}

pub(crate) fn same(path: &Path, other: &Path) -> bool {
    under(path, other) && under(other, path)
}

pub(super) fn lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            component => result.push(component),
        }
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PathClass {
    Normal,
    OwnData,
    SystemOrPersistence,
    OwnConfig,
    OwnCredentials,
    SensitiveCredential,
}

#[derive(Clone)]
pub(crate) struct LocalPaths {
    pub(crate) home: Option<PathBuf>,
    config: [PathBuf; 2],
    data: [PathBuf; 2],
    credentials: [PathBuf; 2],
    home_resolved: Option<PathBuf>,
    shell_home: Option<PathBuf>,
    shell_home_resolved: Option<PathBuf>,
    #[cfg(windows)]
    windows: WindowsRoots,
}

#[cfg(windows)]
#[derive(Clone)]
struct WindowsRoots {
    profile: Option<[PathBuf; 2]>,
    app_data: Vec<PathBuf>,
    system: Vec<PathBuf>,
}

#[cfg(windows)]
fn absolute_root(value: String) -> Option<PathBuf> {
    (!value.is_empty() && Path::new(&value).is_absolute()).then(|| PathBuf::from(value))
}

#[cfg(windows)]
fn profile(lookup: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    lookup("USERPROFILE").and_then(absolute_root).or_else(|| {
        let drive = lookup("HOMEDRIVE")?;
        let path = lookup("HOMEPATH")?;
        if drive.len() != 2 || !drive.ends_with(':') || !path.starts_with(['/', '\\']) {
            return None;
        }
        absolute_root(drive + &path)
    })
}

#[cfg(windows)]
impl WindowsRoots {
    fn new(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let roots = |keys: &[&str]| {
            keys.iter()
                .filter_map(|key| lookup(key).and_then(absolute_root))
                .flat_map(|path| forms(&path))
                .collect()
        };
        Self {
            profile: profile(lookup).map(|path| forms(&path)),
            app_data: roots(&["APPDATA", "LOCALAPPDATA"]),
            system: roots(&[
                "SystemRoot",
                "WINDIR",
                "ProgramFiles",
                "ProgramFiles(x86)",
                "ProgramData",
            ]),
        }
    }
}

impl LocalPaths {
    #[cfg(windows)]
    pub(crate) fn windows_home(lookup: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
        lookup("HOME")
            .and_then(absolute_root)
            .or_else(|| profile(lookup))
    }

    #[cfg(windows)]
    fn app_data_roots(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.windows
            .app_data
            .iter()
            .cloned()
            .chain(self.home_roots().flat_map(|home| {
                ["Roaming", "Local", "LocalLow"].map(|name| home.join("AppData").join(name))
            }))
    }

    #[cfg(windows)]
    pub(crate) fn windows_grant_root(&self, parent: &Path) -> bool {
        self.home_roots().any(|home| {
            home.parent().is_some_and(|users| same(parent, users))
                || same(parent, &home.join("AppData"))
                || same(parent, &home.join("Documents"))
        }) || self.app_data_roots().any(|root| same(parent, &root))
            || self.windows.system.iter().any(|root| same(parent, root))
    }

    pub(crate) fn new(
        home: Option<PathBuf>,
        config: &Path,
        data: &Path,
        #[cfg(windows)] lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, BoxError> {
        #[cfg(windows)]
        let home = home.filter(|path| !path.as_os_str().is_empty() && path.is_absolute());
        let config = std::path::absolute(config)?;
        let data = std::path::absolute(if data.as_os_str().is_empty() {
            Path::new(".")
        } else {
            data
        })?;
        Ok(Self {
            #[cfg(windows)]
            windows: WindowsRoots::new(lookup),
            home_resolved: home.as_deref().and_then(|path| resolve(path).ok()),
            home,
            shell_home: None,
            shell_home_resolved: None,
            credentials: forms(&data.join("mcp-credentials.json")),
            config: forms(&config),
            data: forms(&data),
        })
    }

    pub(crate) fn classify(&self, display: &Path, resolved: &Path) -> PathClass {
        self.classify_one(&lexical(display))
            .max(self.classify_one(resolved))
    }

    pub(crate) fn set_shell_home(&mut self, home: &Path) {
        if home.is_absolute() && self.home.as_deref() != Some(home) {
            self.shell_home = Some(home.to_owned());
            self.shell_home_resolved = resolve(home).ok();
        }
    }

    pub(super) fn shell_home(&self) -> Option<&Path> {
        self.shell_home.as_deref().or(self.home.as_deref())
    }

    pub(crate) fn home_roots(&self) -> impl Iterator<Item = &Path> {
        let homes = self
            .home
            .as_deref()
            .into_iter()
            .chain(self.home_resolved.as_deref())
            .chain(self.shell_home.as_deref())
            .chain(self.shell_home_resolved.as_deref());
        #[cfg(windows)]
        let homes = homes.chain(self.windows.profile.iter().flatten().map(PathBuf::as_path));
        homes
    }

    /// Check both forms independently. OwnData takes precedence over credential names
    /// in the ordinary classifier, so check those names even in private scratch.
    pub(crate) fn forbidden_child_path(&self, path: &Path, scratch: bool) -> bool {
        let path = lexical(path);
        hidden_path(&path)
            || path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(credential_name)
            || matches!(
                self.classify_one(&path),
                PathClass::OwnConfig | PathClass::OwnCredentials | PathClass::SensitiveCredential
            )
            || (!scratch
                && (self.data.iter().any(|root| under(&path, root))
                    || self.home_roots().any(|home| {
                        in_paths(
                            &path,
                            home,
                            &[
                                ".cortana",
                                ".peekaboo",
                                ".claude",
                                ".codex",
                                ".dsh",
                                "Library/Application Support/Microsoft Edge",
                                "Library/Application Support/Google/Chrome",
                                "Library/Application Support/Chromium",
                                "Library/Application Support/BraveSoftware",
                                "Library/Application Support/Arc",
                                "Library/Application Support/Firefox",
                                "Library/Safari",
                                "Library/Cookies",
                                "Library/Keychains",
                            ],
                        )
                    })))
    }

    fn classify_one(&self, path: &Path) -> PathClass {
        use PathClass::*;
        if self.config.iter().any(|root| same(path, root)) {
            return OwnConfig;
        }
        if self.credentials.iter().any(|root| same(path, root)) {
            return OwnCredentials;
        }
        if self.data.iter().any(|root| under(path, root)) {
            return OwnData;
        }
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(credential_name)
            || self
                .home_roots()
                .any(|home| in_paths(path, home, CREDENTIAL_LOCATIONS))
        {
            return SensitiveCredential;
        }
        #[cfg(windows)]
        {
            if self.app_data_roots().any(|root| {
                in_paths(
                    path,
                    &root,
                    &[
                        "Microsoft/Credentials",
                        "Microsoft/Protect",
                        "Google/Chrome/User Data",
                        "Microsoft/Edge/User Data",
                        "Mozilla/Firefox/Profiles",
                        "GitHub CLI/hosts.yml",
                    ],
                )
            }) {
                return SensitiveCredential;
            }
            if self.windows.system.iter().any(|root| under(path, root))
                || self.app_data_roots().any(|root| {
                    in_paths(
                        path,
                        &root,
                        &[
                            "Microsoft/Windows/Start Menu/Programs/Startup",
                            "Microsoft/WindowsApps",
                            "PowerShell",
                            "WindowsPowerShell",
                        ],
                    )
                })
                || self.home_roots().any(|home| {
                    in_paths(
                        path,
                        home,
                        &["Documents/PowerShell", "Documents/WindowsPowerShell"],
                    )
                })
            {
                return SystemOrPersistence;
            }
        }
        if SYSTEM.iter().any(|root| under(path, Path::new(root)))
            || self.home_roots().any(|home| {
                in_paths(path, home, PERSISTENCE)
                    || path.parent().is_some_and(|parent| same(parent, home))
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| fold(name).starts_with(".cron"))
            })
            || path
                .components()
                .map(|part| part.as_os_str().to_str().map(fold))
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| {
                    matches!(
                        (pair[0].as_deref(), pair[1].as_deref()),
                        (Some(".git"), Some("hooks" | "config"))
                            | (Some(".github"), Some("workflows"))
                            | (Some(".codex"), Some("rules" | "hooks.json" | "config.toml"))
                            | (
                                Some(".claude"),
                                Some("settings.json" | "settings.local.json")
                            )
                    )
                })
        {
            return SystemOrPersistence;
        }
        Normal
    }
}

fn forms(path: &Path) -> [PathBuf; 2] {
    [
        lexical(path),
        resolve(path).unwrap_or_else(|_| lexical(path)),
    ]
}

fn in_paths(path: &Path, base: &Path, paths: &[&str]) -> bool {
    under(path, base)
        && paths
            .iter()
            .any(|relative| under(path, &base.join(relative)))
}

fn fold(text: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(any(windows, target_os = "macos")) {
        text.to_ascii_lowercase().into()
    } else {
        text.into()
    }
}

fn credential_name(name: &str) -> bool {
    let name = fold(name);
    let name = name.as_ref();
    if name == ".env" || name.starts_with(".env.") {
        return !matches!(
            name,
            ".env.example"
                | ".env.sample"
                | ".env.template"
                | ".env.dist"
                | ".env.schema"
                | ".env.defaults"
        );
    }
    if name.starts_with('.') && name.ends_with("_history") {
        return true;
    }
    if !name.ends_with(".pub")
        && (matches!(name, "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa")
            || name.starts_with("id_rsa-")
            || name.starts_with("id_ed25519-"))
    {
        return true;
    }
    if unambiguous_credential_stem(name) {
        return true;
    }
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension,
        "pem"
            | "key"
            | "p12"
            | "pfx"
            | "jks"
            | "keystore"
            | "kdbx"
            | "ovpn"
            | "ppk"
            | "p8"
            | "mobileprovision"
    ) || (matches!(
        extension,
        "json"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "conf"
            | "cfg"
            | "xml"
            | "properties"
            | "plist"
            | "txt"
            | "dat"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "sqlite-wal"
            | "env"
    ) && (unambiguous_credential_stem(stem)
        || matches!(
            stem,
            "secret"
                | "secrets"
                | "credential"
                | "credentials"
                | "password"
                | "passwords"
                | "apikeys"
                | "api_keys"
                | "api-keys"
                | "cookies"
                | "wallet"
                | "token"
                | "tokens"
        )))
}

fn unambiguous_credential_stem(stem: &str) -> bool {
    matches!(
        stem,
        "passwd"
            | "htpasswd"
            | ".htpasswd"
            | "private_key"
            | "private-key"
            | "privatekey"
            | "privkey"
            | "api_key"
            | "api-key"
            | "apikey"
            | "access_token"
            | "access-token"
            | "refresh_token"
            | "refresh-token"
            | "auth_token"
            | "auth-token"
            | "service_account"
            | "service-account"
            | "serviceaccount"
            | "keychain"
            | "keystore"
    )
}

#[rustfmt::skip]
const CREDENTIAL_LOCATIONS: &[&str] = &[
    ".codex/auth.json", ".claude/.credentials.json",
    ".dsh/.env", ".dsh/.credentials.yaml", ".dsh/ext-bridge-token",
    ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".password-store", ".1password", ".op",
    ".bitwarden", ".sops", ".config/gh/hosts.yml", ".config/gh/hosts.yaml", ".config/gcloud",
    ".config/1Password", ".config/op", ".config/rclone", ".config/sops", ".config/stripe",
    ".config/hub", ".config/helm/registry", ".config/doctl", ".config/heroku", ".config/netlify",
    ".config/vercel", ".config/supabase", ".config/fly", ".config/tailscale", ".config/Bitwarden CLI",
    ".config/google-chrome", ".config/chromium", ".config/BraveSoftware",
    ".config/microsoft-edge", ".config/firefox",
    ".netrc", ".npmrc", ".pypirc", ".git-credentials", ".pgpass", ".my.cnf", ".docker/config.json",
    ".cargo/credentials", ".cargo/credentials.toml", ".gem/credentials",
    ".terraform.d/credentials.tfrc.json", ".vault-token",
    "Library/Keychains", "Library/Cookies", "Library/Accounts", "Library/Messages",
    "Library/Mail", "Library/Safari", "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium", "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Firefox", "Library/Application Support/Arc",
    "Library/Application Support/BraveSoftware", "Library/Application Support/Vivaldi",
    "Library/Application Support/Opera", "Library/Application Support/1Password",
    "Library/Application Support/Bitwarden", "Library/Application Support/Dashlane",
    "Library/Application Support/KeePassXC",
];

#[rustfmt::skip]
const SYSTEM: &[&str] = &[
    "/etc", "/private/etc", "/System", "/Library", "/usr", "/bin", "/sbin", "/var/db",
    "/private/var/db", "/Applications", "/var/at/tabs", "/private/var/at/tabs",
];

#[rustfmt::skip]
const PERSISTENCE: &[&str] = &[
    "Library/LaunchAgents", "Library/LaunchDaemons", "Library/Application Scripts",
    ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".zlogout", ".bashrc", ".bash_profile",
    ".bash_login", ".profile", ".cshrc", ".tcshrc", ".kshrc", ".gitconfig", ".gitignore_global",
    ".config", ".claude", ".codex", ".dsh", ".cursor", ".vscode",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Temp, local_policy};

    #[test]
    fn coding_agent_secrets_and_persistence_are_classified() {
        let home = Temp::new();
        let paths = local_policy(&home.0).paths;
        for name in [
            ".codex/auth.json",
            ".claude/.credentials.json",
            ".dsh/.credentials.yaml",
            ".dsh/.env",
            ".dsh/ext-bridge-token",
        ] {
            let path = home.0.join(name);
            assert_eq!(
                paths.classify(&path, &path),
                PathClass::SensitiveCredential,
                "{name}"
            );
        }
        for name in [
            ".codex/rules/a.rules",
            ".codex/hooks.json",
            ".codex/config.toml",
            ".claude/settings.json",
            ".claude/settings.local.json",
        ] {
            let path = home.0.join("repo").join(name);
            assert_eq!(
                paths.classify(&path, &path),
                PathClass::SystemOrPersistence,
                "{name}"
            );
        }
    }
}
