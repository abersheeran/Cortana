//! One stdio MCP server: a child process leading its own process group.

use std::{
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
    config::Transport,
    connect::{ConnectError, Watcher},
    names::ServerName,
};

/// Bytes of stderr kept for error messages.
const STDERR_TAIL: usize = 4_096;
/// How long a failed start waits for the rest of the server's stderr.
const STDERR_DRAIN: Duration = Duration::from_secs(1);
/// How long a process group has between SIGTERM and SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How often to check whether a process group has exited.
const POLL: Duration = Duration::from_millis(100);

/// A running stdio server: the MCP client session plus the process group it leads.
pub(crate) struct StdioProcess {
    // Declared first so it drops, and kills the group, while the leader is still unreaped.
    group: Group,
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, Watcher>>>,
    stderr: Arc<Mutex<String>>,
}

impl StdioProcess {
    /// Spawns the server in a new process group and completes the MCP handshake, with
    /// `watcher` handling what the server sends.
    ///
    /// A failed or cancelled start kills the whole group.
    pub(crate) async fn start(
        server: &ServerName,
        transport: &Transport,
        watcher: Watcher,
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
        child
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            child.current_dir(cwd);
        }
        let (child, stderr) = TokioChildProcess::builder(child)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                ConnectError::new(format!("cannot start {}: {error}", command.display()))
            })?;
        // `process_group(0)` makes the leader's pid the group id.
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
                    group,
                    peer: service.peer().clone(),
                    service: Mutex::new(Some(service)),
                    stderr: tail,
                })
            }
            Err(error) => {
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
        if let Some(pgid) = self.group.take() {
            // Keep the kill-on-drop fallback while graceful termination is in progress.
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
struct Group(Mutex<Option<u32>>);

impl Group {
    fn take(&self) -> Option<u32> {
        self.0.lock().unwrap().take()
    }
}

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
async fn signal(pgid: u32, signal: &str) -> bool {
    Command::from(kill(pgid, signal))
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// `kill -s <signal> -- -<pgid>`. Shelling out avoids a libc dependency for one call.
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
