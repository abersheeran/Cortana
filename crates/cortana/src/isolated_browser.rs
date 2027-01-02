//! Resolves a dedicated isolated browser-mcp companion transport for site-enabled MCP servers.
//!
//! Keeps `crates/cortana-mcp` free of environment/filesystem discovery while allowing subagents
//! to default to an isolated Edge/Chromium process even when the owner's primary `edge` server
//! connects over `--extension --background` (and even when `~/.cortana/config.toml` points to an
//! outdated external `tools/browser-mcp/dist/cli.js`).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use cortana_mcp::{IsolatedBrowser, McpConfig, ServerConfig, Transport};

const SCRUBBED_ENV: &[&str] = &[
    "CORTANA_SHARED_CDP_WS",
    "CORTANA_SHARED_PROFILE_DIR",
    "PLAYWRIGHT_MCP_EXTENSION",
    "PLAYWRIGHT_MCP_EXTENSION_TOKEN",
    "PLAYWRIGHT_MCP_PROFILE",
    "PLAYWRIGHT_MCP_EXECUTABLE_PATH",
    "DEBUG",
    "PWDEBUG",
];

#[cfg(target_os = "macos")]
const MACOS_EDGE_EXECUTABLE: &str =
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge";

/// Attaches isolated browser companion transports (or fail-closed unavailable errors) to all
/// site-enabled browser-mcp servers before [`cortana_mcp::Mcp::open`].
pub(crate) fn attach(config: &mut McpConfig) {
    let exe = std::env::current_exe().ok();
    let mut fallback_roots = Vec::new();
    if let Some(dir) = exe.as_deref().and_then(Path::parent) {
        push_ancestors(&mut fallback_roots, dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_ancestors(&mut fallback_roots, &cwd);
    }
    #[cfg(any(debug_assertions, test))]
    {
        push_ancestors(&mut fallback_roots, Path::new(env!("CARGO_MANIFEST_DIR")));
    }
    attach_with(config, exe.as_deref(), &fallback_roots);
}

pub(crate) fn attach_with(
    config: &mut McpConfig,
    exe_path: Option<&Path>,
    fallback_roots: &[PathBuf],
) {
    for server in &mut config.servers {
        if server.sites && matches!(server.isolated_browser, IsolatedBrowser::Inherit) {
            server.isolated_browser = resolve_server(server, exe_path, fallback_roots);
        }
    }
}

fn push_ancestors(out: &mut Vec<PathBuf>, start: &Path) {
    for ancestor in start.ancestors() {
        let owned = ancestor.to_path_buf();
        if !out.contains(&owned) {
            out.push(owned);
        }
    }
}

fn is_truthy(value: &str) -> bool {
    ["1", "true", "yes"]
        .iter()
        .any(|flag| value.eq_ignore_ascii_case(flag))
}

fn is_js_script(arg: &str) -> bool {
    Path::new(arg)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("js")
                || ext.eq_ignore_ascii_case("mjs")
                || ext.eq_ignore_ascii_case("cjs")
        })
}

fn find_script_idx(before_dash: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < before_dash.len() {
        let arg = before_dash[i];
        if arg.starts_with('-') {
            if matches!(
                arg,
                "--import"
                    | "--require"
                    | "-r"
                    | "--loader"
                    | "--experimental-loader"
                    | "--env-file"
                    | "--env-file-if-exists"
                    | "--conditions"
                    | "-C"
                    | "--eval"
                    | "-e"
                    | "--print"
                    | "-p"
            ) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if is_js_script(arg) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Checks that `cli_path` is a built `browser-mcp` entrypoint supporting both
/// `--isolated-profile` (in `cli.js`) and `isolatedContext` (in `cli.js` or sibling `tools.js`).
pub(crate) fn has_isolated_capabilities(cli_path: &Path) -> bool {
    let Ok(cli_src) = fs::read_to_string(cli_path) else {
        return false;
    };
    if !cli_src.contains("isolated-profile") {
        return false;
    }
    if cli_src.contains("isolatedContext") {
        return true;
    }
    let sibling_tools = cli_path.with_file_name("tools.js");
    fs::read_to_string(sibling_tools).is_ok_and(|src| src.contains("isolatedContext"))
}

fn resolve_server(
    server: &ServerConfig,
    exe_path: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> IsolatedBrowser {
    let Transport::Stdio {
        command,
        args,
        env,
        cwd,
    } = &server.transport
    else {
        return IsolatedBrowser::Inherit;
    };

    let before_dash: Vec<&str> = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .map(String::as_str)
        .collect();
    let extension_mode = before_dash.contains(&"--shared-background")
        || before_dash.contains(&"--extension")
        || env
            .get("PLAYWRIGHT_MCP_EXTENSION")
            .is_some_and(|v| is_truthy(v));
    let script_idx = find_script_idx(&before_dash);
    let command_text = command.to_string_lossy().to_ascii_lowercase();
    let looks_like_browser_mcp = extension_mode
        || command_text.contains("browser-mcp")
        || script_idx.is_some_and(|idx| {
            before_dash[idx]
                .to_ascii_lowercase()
                .contains("browser-mcp")
        });

    if !looks_like_browser_mcp {
        return IsolatedBrowser::Inherit;
    }

    let mut stale_external: Option<PathBuf> = None;
    let mut resolved: Option<PathBuf> = None;

    // 1. Packaged Cortana.app bundle next to the running binary takes precedence so an old
    //    external repo path in `~/.cortana/config.toml` automatically upgrades in packaged builds.
    if let Some(exe_dir) = exe_path.and_then(Path::parent) {
        for candidate in [
            exe_dir.join("../mcp/browser-mcp/dist/cli.js"),
            exe_dir.join("mcp/browser-mcp/dist/cli.js"),
        ] {
            if has_isolated_capabilities(&candidate) {
                resolved = Some(candidate.canonicalize().unwrap_or(candidate));
                break;
            }
        }
    }

    // 2. Configured script path from the primary server's args.
    if resolved.is_none()
        && let Some(idx) = script_idx
    {
        let raw = Path::new(before_dash[idx]);
        let configured = if raw.is_relative() {
            cwd.as_deref()
                .map_or_else(|| raw.to_path_buf(), |base| base.join(raw))
        } else {
            raw.to_path_buf()
        };
        if has_isolated_capabilities(&configured) {
            resolved = Some(configured);
        } else if configured.is_file() {
            stale_external = Some(configured);
        }
    }

    // 3. Dev/worktree fallback roots.
    if resolved.is_none() {
        for root in fallback_roots {
            let candidate = root.join("tools/browser-mcp/dist/cli.js");
            if has_isolated_capabilities(&candidate) {
                resolved = Some(candidate);
                break;
            }
        }
    }

    let Some(cli_js) = resolved else {
        let message = match stale_external {
            Some(stale) => format!(
                "configured browser-mcp entrypoint '{}' is an outdated build lacking \
                 --isolated-profile/isolatedContext (rebuild tools/browser-mcp with \
                 `npm run build` or point config to the bundled Cortana.app browser-mcp); \
                 browser_mode=\"shared\" requires a separately authorized --shared-background server.",
                stale.display()
            ),
            None => "could not locate a built tools/browser-mcp/dist/cli.js supporting \
                     --isolated-profile and isolatedContext (run `npm run build` in \
                     tools/browser-mcp or use the bundled Cortana.app). \
                     browser_mode=\"shared\" requires a separately authorized --shared-background server."
                .to_owned(),
        };
        return IsolatedBrowser::Unavailable(message);
    };

    let transport =
        build_companion_transport(command, args, env, cwd.as_deref(), script_idx, &cli_js);
    IsolatedBrowser::Companion(transport)
}

fn build_companion_transport(
    command: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    script_idx: Option<usize>,
    cli_js: &Path,
) -> Transport {
    let mut companion_args = Vec::new();
    let companion_command = if let Some(idx) = script_idx {
        // Keep any Node runtime flags before the script path, then substitute the capable cli.js.
        companion_args.extend(args[..idx].iter().cloned());
        companion_args.push(cli_js.to_string_lossy().into_owned());
        command.to_path_buf()
    } else {
        companion_args.push(cli_js.to_string_lossy().into_owned());
        PathBuf::from("node")
    };

    let rest = match script_idx {
        Some(idx) => &args[idx + 1..],
        None => args,
    };

    let mut browser_name: Option<String> = None;
    let mut has_executable_path = false;
    let mut iter = rest.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = iter.next() {
        if matches!(
            arg.as_str(),
            "--shared-background"
                | "--extension"
                | "--no-extension"
                | "--background"
                | "--no-background"
                | "--resume-session"
                | "--no-resume-session"
                | "--close-tabs-on-disconnect"
                | "--no-close-tabs-on-disconnect"
                | "--headless"
                | "--no-headless"
                | "--isolated-profile"
                | "--no-isolated-profile"
        ) {
            continue;
        }
        if matches!(
            arg.as_str(),
            "--profile" | "--tab-group-title" | "--tab-group-color"
        ) {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("--profile=")
            || arg.starts_with("--tab-group-title=")
            || arg.starts_with("--tab-group-color=")
        {
            continue;
        }
        if arg == "--browser" {
            if let Some(val) = iter.next() {
                browser_name = Some(val.clone());
                companion_args.push(arg.clone());
                companion_args.push(val.clone());
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--browser=") {
            browser_name = Some(val.to_owned());
            companion_args.push(arg.clone());
            continue;
        }
        if arg == "--executable-path" {
            if let Some(val) = iter.next()
                && !val.to_ascii_lowercase().contains("browser-window")
            {
                has_executable_path = true;
                companion_args.push(arg.clone());
                companion_args.push(val.clone());
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--executable-path=") {
            if !val.to_ascii_lowercase().contains("browser-window") {
                has_executable_path = true;
                companion_args.push(arg.clone());
            }
            continue;
        }
        companion_args.push(arg.clone());
    }

    if !has_executable_path
        && let Some(val) = env.get("PLAYWRIGHT_MCP_EXECUTABLE_PATH")
        && !val.is_empty()
        && !val.to_ascii_lowercase().contains("browser-window")
    {
        has_executable_path = true;
        companion_args.push("--executable-path".into());
        companion_args.push(val.clone());
    }

    #[cfg(target_os = "macos")]
    if !has_executable_path {
        let effective_browser = browser_name
            .as_deref()
            .or_else(|| env.get("PLAYWRIGHT_MCP_BROWSER").map(String::as_str))
            .unwrap_or("msedge");
        if effective_browser.eq_ignore_ascii_case("msedge")
            && Path::new(MACOS_EDGE_EXECUTABLE).is_file()
        {
            companion_args.push("--executable-path".into());
            companion_args.push(MACOS_EDGE_EXECUTABLE.into());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (&browser_name, has_executable_path);

    companion_args.push("--headless".into());
    companion_args.push("--isolated-profile".into());
    companion_args.push("--close-tabs-on-disconnect".into());

    let mut companion_env = env.clone();
    for key in SCRUBBED_ENV {
        companion_env.retain(|name, _| !name.eq_ignore_ascii_case(key));
    }

    Transport::Stdio {
        command: companion_command,
        args: companion_args,
        env: companion_env,
        cwd: cwd.map(Path::to_path_buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(label: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "cortana-iso-browser-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_capable(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let cli = dir.join("cli.js");
        fs::write(&cli, "export const flag = '--isolated-profile';\n").unwrap();
        fs::write(
            dir.join("tools.js"),
            "export const ctx = 'isolatedContext';\n",
        )
        .unwrap();
        cli
    }

    fn write_stale(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let cli = dir.join("cli.js");
        fs::write(&cli, "export const flag = '--extension';\n").unwrap();
        fs::write(dir.join("tools.js"), "export const ctx = 'tabId';\n").unwrap();
        cli
    }

    fn edge_server(cli: &Path, env: &[(&str, &str)]) -> ServerConfig {
        let mut cfg = ServerConfig::new(
            "edge".parse().unwrap(),
            Transport::Stdio {
                command: PathBuf::from("node"),
                args: vec![
                    cli.to_string_lossy().into_owned(),
                    "--extension".into(),
                    "--background".into(),
                    "--profile".into(),
                    "Default".into(),
                    "--tab-group-title".into(),
                    "Cortana".into(),
                    "--timeout-action".into(),
                    "20000".into(),
                ],
                env: env
                    .iter()
                    .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
                cwd: None,
            },
        );
        cfg.sites = true;
        cfg
    }

    #[test]
    fn bundled_cli_takes_precedence_over_stale_external_config_and_scrubs_env() {
        let tmp = Tmp::new("bundled");
        let stale = write_stale(&tmp.0.join("external/tools/browser-mcp/dist"));
        let exe_dir = tmp.0.join("Cortana.app/Contents/Resources/bin");
        fs::create_dir_all(&exe_dir).unwrap();
        let bundled = write_capable(
            &tmp.0
                .join("Cortana.app/Contents/Resources/mcp/browser-mcp/dist"),
        );
        let exe = exe_dir.join("cortana");

        let mut cfg = McpConfig::default();
        cfg.servers.push(edge_server(
            &stale,
            &[
                ("PLAYWRIGHT_MCP_EXTENSION_TOKEN", "secret-token"),
                ("PLAYWRIGHT_MCP_EXTENSION", "1"),
                ("PLAYWRIGHT_MCP_PROFILE", "Work"),
                ("PLAYWRIGHT_MCP_EXECUTABLE_PATH", "/opt/edge-bin"),
                ("KEEP_ME", "ok"),
            ],
        ));
        attach_with(&mut cfg, Some(&exe), &[]);

        let IsolatedBrowser::Companion(Transport::Stdio {
            command, args, env, ..
        }) = &cfg.servers[0].isolated_browser
        else {
            panic!(
                "expected Companion, got {:?}",
                cfg.servers[0].isolated_browser
            );
        };
        assert_eq!(command, Path::new("node"));
        assert_eq!(
            Path::new(&args[0]).canonicalize().unwrap(),
            bundled.canonicalize().unwrap()
        );
        assert!(args.contains(&"--headless".to_owned()));
        assert!(args.contains(&"--isolated-profile".to_owned()));
        assert!(args.contains(&"--close-tabs-on-disconnect".to_owned()));
        assert!(args.contains(&"--timeout-action".to_owned()));
        assert!(args.contains(&"20000".to_owned()));
        assert!(args.contains(&"--executable-path".to_owned()));
        assert!(args.contains(&"/opt/edge-bin".to_owned()));
        assert!(!args.contains(&"--extension".to_owned()));
        assert!(!args.contains(&"--background".to_owned()));
        assert!(!args.contains(&"--profile".to_owned()));
        assert!(!args.contains(&"--tab-group-title".to_owned()));
        assert!(!env.contains_key("PLAYWRIGHT_MCP_EXTENSION_TOKEN"));
        assert!(!env.contains_key("PLAYWRIGHT_MCP_EXTENSION"));
        assert!(!env.contains_key("PLAYWRIGHT_MCP_PROFILE"));
        assert!(!env.contains_key("PLAYWRIGHT_MCP_EXECUTABLE_PATH"));
        assert_eq!(env.get("KEEP_ME").map(String::as_str), Some("ok"));
    }

    #[test]
    fn shared_browser_companion_starts_isolated_without_profile_or_endpoint() {
        let tmp = Tmp::new("shared");
        let cli = write_capable(&tmp.0.join("browser-mcp/dist"));
        for key in ["CORTANA_SHARED_PROFILE_DIR", "cortana_shared_cdp_ws"] {
            let mut cfg = McpConfig::default();
            let mut primary = edge_server(&cli, &[(key, "private"), ("KEEP_ME", "ok")]);
            let Transport::Stdio { args, .. } = &mut primary.transport else {
                unreachable!()
            };
            args.truncate(1);
            args.push("--shared-background".into());
            cfg.servers.push(primary);
            attach_with(&mut cfg, None, &[]);
            let IsolatedBrowser::Companion(Transport::Stdio { args, env, .. }) =
                &cfg.servers[0].isolated_browser
            else {
                panic!("expected an isolated companion")
            };
            assert!(!args.iter().any(|arg| arg == "--shared-background"));
            assert!(args.iter().any(|arg| arg == "--headless"));
            assert!(args.iter().any(|arg| arg == "--isolated-profile"));
            assert_eq!(env, &BTreeMap::from([("KEEP_ME".into(), "ok".into())]));
        }
    }

    #[test]
    fn stale_external_without_capable_fallback_fails_closed_with_actionable_error() {
        let tmp = Tmp::new("stale");
        let stale = write_stale(&tmp.0.join("old-repo/tools/browser-mcp/dist"));
        let mut cfg = McpConfig::default();
        cfg.servers.push(edge_server(&stale, &[]));
        attach_with(&mut cfg, None, &[]);
        match &cfg.servers[0].isolated_browser {
            IsolatedBrowser::Unavailable(msg) => {
                assert!(msg.contains(&stale.display().to_string()), "{msg}");
                assert!(msg.contains("isolated-profile"), "{msg}");
                assert!(msg.contains("browser_mode=\"shared\""), "{msg}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn dev_worktree_fallback_resolves_when_external_config_path_is_stale() {
        let tmp = Tmp::new("fallback");
        let stale = write_stale(&tmp.0.join("main-repo/tools/browser-mcp/dist"));
        let worktree = tmp.0.join("wt");
        let capable = write_capable(&worktree.join("tools/browser-mcp/dist"));

        let mut cfg = McpConfig::default();
        cfg.servers.push(edge_server(&stale, &[]));
        attach_with(&mut cfg, None, &[worktree]);
        let IsolatedBrowser::Companion(Transport::Stdio { args, .. }) =
            &cfg.servers[0].isolated_browser
        else {
            panic!("expected Companion");
        };
        assert_eq!(Path::new(&args[0]), capable);
    }

    #[test]
    fn non_browser_mcp_site_server_inherits_transport() {
        let mut cfg = McpConfig::default();
        let mut server = ServerConfig::new(
            "custom".parse().unwrap(),
            Transport::Stdio {
                command: PathBuf::from("my-browser-server"),
                args: vec!["--serve".into()],
                env: BTreeMap::new(),
                cwd: None,
            },
        );
        server.sites = true;
        cfg.servers.push(server);
        attach_with(&mut cfg, None, &[]);
        assert_eq!(cfg.servers[0].isolated_browser, IsolatedBrowser::Inherit);
    }
}
