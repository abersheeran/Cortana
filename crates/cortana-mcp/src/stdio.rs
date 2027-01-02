//! One stdio MCP server: a child process leading its own process group.

use std::{
    collections::HashMap,
    io,
    path::{self, Path},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    Peer,
    model::{ClientCapabilities, ClientConfig, Implementation, ProtocolVersion},
    service::{
        ClientCacheConfig, ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService,
    },
    transport::TokioChildProcess,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{ChildStderr, Command},
    time,
};

use crate::{
    config::{ServerConfig, Transport},
    connect::{ConnectError, Watcher},
    files,
    names::ServerName,
};

const EXECUTABLE_PATH: &str = "PLAYWRIGHT_MCP_EXECUTABLE_PATH";

/// Whether the site-enabled stdio server requests Playwright's extension mode.
pub(crate) fn is_playwright_extension(config: &ServerConfig) -> bool {
    let Transport::Stdio { args, env, .. } = &config.transport else {
        return false;
    };
    config.sites
        && (args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--extension")
            || env.get("PLAYWRIGHT_MCP_EXTENSION").is_some_and(|value| {
                ["1", "true", "yes"]
                    .iter()
                    .any(|truthy| value.eq_ignore_ascii_case(truthy))
            }))
}

/// Copies an extension transport for spawning with wrappers around its browser executables.
/// Returns `None` when there are no paths to wrap.
pub(crate) fn extension_window_transport(
    server: &ServerConfig,
    launchers_dir: &Path,
) -> io::Result<Option<Transport>> {
    if cfg!(windows) || !is_playwright_extension(server) {
        return Ok(None);
    }
    let mut transport = server.transport.clone();
    let Transport::Stdio { args, env, .. } = &mut transport else {
        return Ok(None);
    };
    let mut launchers = HashMap::<String, String>::new();
    let mut wrap = |target: &str, from_env: bool| -> io::Result<Option<String>> {
        if target.is_empty() || target.contains('\0') {
            return Ok(None);
        }
        if let Some(path) = launchers.get(target) {
            return Ok(Some(path.clone()));
        }
        let suffix = match (from_env, launchers.len()) {
            (_, 0) => String::new(),
            (true, _) => "-env".into(),
            (false, count) => format!("-{}", count + 1),
        };
        // Resolve the launcher in Cortana's working directory before the child changes cwd.
        let path = path::absolute(launchers_dir)?
            .join(format!("{}-browser-window{suffix}.sh", server.name));
        let path_string = path
            .to_str()
            .ok_or_else(|| io::Error::other("browser launcher path is not UTF-8"))?;
        write_window_launcher(&path, target)?;
        launchers.insert(target.to_owned(), path_string.to_owned());
        Ok(Some(path_string.to_owned()))
    };
    let mut args = args.iter_mut().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = args.next() {
        if arg == "--executable-path" {
            if let Some(target) = args.next()
                && let Some(path) = wrap(target, false)?
            {
                *target = path;
            }
        } else if let Some(target) = arg.strip_prefix("--executable-path=")
            && let Some(path) = wrap(target, false)?
        {
            *arg = format!("--executable-path={path}");
        }
    }
    if let Some(target) = env.get_mut(EXECUTABLE_PATH)
        && let Some(path) = wrap(target, true)?
    {
        *target = path;
    }
    Ok((!launchers.is_empty()).then_some(transport))
}

fn write_window_launcher(path: &Path, target: &str) -> io::Result<()> {
    let target = target.replace('\'', "'\\''");
    let script = format!(
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--new-window" ]; then
    exec '{target}' "$@"
  fi
done
exec '{target}' --new-window "$@"
"#
    );
    files::create_private_parent(path)?;
    files::replace_private_executable(path, script.as_bytes())
}

/// Bytes of stderr kept for error messages.
const STDERR_TAIL: usize = 4_096;
/// How long a failed start waits for the rest of the server's stderr.
const STDERR_DRAIN: Duration = Duration::from_secs(1);
/// How long a process group has between SIGTERM and SIGKILL.
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How often to check whether a process group has exited.
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(100);

/// A running stdio server: the MCP client session plus the process group it leads.
pub(crate) struct StdioProcess {
    // Declared first so it drops, and kills the group, while the leader is still unreaped.
    #[cfg(unix)]
    group: Group,
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, Watcher>>>,
    stderr: Arc<Mutex<String>>,
}

/// Environment variables stripped from isolated browser companion processes so parent
/// shell/launchd extension tokens or profile overrides can never bleed in.
pub(crate) const SCRUBBED_EXTENSION_ENV: &[&str] = &[
    "CORTANA_SHARED_CDP_WS",
    "CORTANA_SHARED_PROFILE_DIR",
    "PLAYWRIGHT_MCP_EXTENSION",
    "PLAYWRIGHT_MCP_EXTENSION_TOKEN",
    "PLAYWRIGHT_MCP_PROFILE",
    "PLAYWRIGHT_MCP_EXECUTABLE_PATH",
    "DEBUG",
    "PWDEBUG",
];

impl StdioProcess {
    /// Spawns the server in a new process group and completes the MCP handshake, with
    /// `watcher` handling what the server sends.
    ///
    /// A failed or cancelled start kills the whole group.
    #[cfg(test)]
    pub(crate) async fn start(
        server: &ServerName,
        transport: &Transport,
        watcher: Watcher,
    ) -> Result<Self, ConnectError> {
        Self::start_with(server, transport, watcher, false).await
    }

    /// Spawns the server, optionally scrubbing Playwright extension environment variables
    /// inherited from the parent process before applying `transport`'s own env map.
    pub(crate) async fn start_with(
        server: &ServerName,
        transport: &Transport,
        watcher: Watcher,
        scrub_extension_env: bool,
    ) -> Result<Self, ConnectError> {
        let Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } = transport
        else {
            return Err(ConnectError::new("not a stdio transport"));
        };
        let mut child = Command::new(command);
        // Supply the browser capability only through this server's explicit env.
        child.env_remove("CORTANA_SHARED_CDP_WS");
        child.env_remove("CORTANA_SHARED_PROFILE_DIR");
        if scrub_extension_env {
            for key in SCRUBBED_EXTENSION_ENV {
                child.env_remove(key);
            }
        }
        child
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            child.current_dir(cwd);
        }
        #[cfg(unix)]
        child.process_group(0);
        #[cfg(windows)]
        let child = cortana_platform::job(child);
        let (child, stderr) = TokioChildProcess::builder(child)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                ConnectError::new(format!("cannot start {}: {error}", command.display()))
            })?;
        // `process_group(0)` makes the leader's pid the group id.
        #[cfg(unix)]
        let group = Group(Mutex::new(child.id()));
        let tail = Arc::<Mutex<String>>::default();
        let reader = stderr
            .map(|stderr| tokio::spawn(read_stderr(server.to_string(), stderr, tail.clone())));
        match watcher.serve_with_lifecycle(child, lifecycle()).await {
            Ok(service) => {
                // Otherwise rmcp answers a failed list or read with a stale cached response.
                service
                    .set_response_cache_config(ClientCacheConfig::disabled())
                    .await;
                Ok(Self {
                    #[cfg(unix)]
                    group,
                    peer: service.peer().clone(),
                    service: Mutex::new(Some(service)),
                    stderr: tail,
                })
            }
            Err(error) => {
                #[cfg(unix)]
                drop(group);
                if let Some(reader) = reader {
                    let _ = time::timeout(STDERR_DRAIN, reader).await;
                }
                let stderr = tail.lock().unwrap().clone();
                Err(ConnectError {
                    message: format!("MCP handshake failed: {error}"),
                    stderr,
                    denied: false,
                })
            }
        }
    }

    /// The client side of the session.
    pub(crate) fn peer(&self) -> &Peer<RoleClient> {
        &self.peer
    }

    /// The last 4 KB the server wrote to stderr.
    pub(crate) fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Closes the session, giving the server `grace` to exit after its stdin closes, then
    /// sends SIGTERM to the whole group and SIGKILL to whatever is left 2 s later.
    pub(crate) async fn terminate(&self, grace: Duration) {
        let service = self.service.lock().unwrap().take();
        if let Some(mut service) = service {
            let _ = service.close_with_timeout(grace).await;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.group.take() {
            // Keep the kill-on-drop fallback while graceful termination is in progress.
            #[cfg(unix)]
            let group = Group(Mutex::new(Some(pgid)));
            terminate_group(pgid).await;
            group.take();
        }
    }
}

/// What Cortana tells servers about itself. It declares no roots, sampling, or elicitation.
pub(crate) fn client_config() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("cortana", env!("CARGO_PKG_VERSION")),
    )
}

/// Tries the stateless 2026-07-28 lifecycle and falls back to the `initialize` handshake.
pub(crate) fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28, ProtocolVersion::V_2025_11_25],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

/// Logs each stderr line at debug level and keeps the last [`STDERR_TAIL`] bytes. Reading
/// until EOF keeps a chatty server from blocking on a full pipe.
async fn read_stderr(server: String, stderr: ChildStderr, tail: Arc<Mutex<String>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        // `take` bounds a line that never ends, so it cannot grow without limit.
        let mut limit = (&mut reader).take(STDERR_TAIL as u64);
        match limit.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        tracing::debug!(server = %server, line = %text.trim_end(), "MCP server stderr");
        push_tail(&mut tail.lock().unwrap(), &text);
    }
}

/// Appends `text` and drops whole characters from the front beyond [`STDERR_TAIL`] bytes.
fn push_tail(tail: &mut String, text: &str) {
    tail.push_str(text);
    if tail.len() > STDERR_TAIL {
        let mut cut = tail.len() - STDERR_TAIL;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail.drain(..cut);
    }
}

/// The process group a server leads. Dropping it before [`Group::take`] kills the group, so a
/// cancelled start or a dropped connection leaves no orphaned grandchildren.
#[cfg(unix)]
struct Group(Mutex<Option<u32>>);

#[cfg(unix)]
impl Group {
    fn take(&self) -> Option<u32> {
        self.0.lock().unwrap().take()
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        let Some(pgid) = self.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            // Tokio reaps the `kill` process once it exits.
            let _ = Command::from(kill(pgid, "KILL")).spawn();
        } else {
            let _ = kill(pgid, "KILL").status();
        }
    }
}

/// Sends SIGTERM to the group, waits up to [`TERM_GRACE`] for it to empty, then SIGKILL.
#[cfg(unix)]
async fn terminate_group(pgid: u32) {
    if !signal(pgid, "TERM").await {
        return;
    }
    let deadline = time::Instant::now() + TERM_GRACE;
    while time::Instant::now() < deadline {
        time::sleep(POLL).await;
        if !signal(pgid, "0").await {
            return;
        }
    }
    signal(pgid, "KILL").await;
}

/// Sends `signal` to every process in the group. False when the group is gone or `kill`
/// failed; signal `0` only checks that the group exists.
#[cfg(unix)]
async fn signal(pgid: u32, signal: &str) -> bool {
    Command::from(kill(pgid, signal))
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// `kill -s <signal> -- -<pgid>`. Shelling out avoids a libc dependency for one call.
#[cfg(unix)]
fn kill(pgid: u32, signal: &str) -> std::process::Command {
    let mut kill = std::process::Command::new("kill");
    kill.args(["-s", signal, "--", &format!("-{pgid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    kill
}

#[cfg(test)]
#[path = "stdio_tests.rs"]
mod tests;
