use std::{
    fmt::Write,
    io,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use cortana_core::ToolError;
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    runtime::Handle,
    time::{self, Instant},
};

use crate::{
    ApprovalRequest, ShellConfig,
    capture::{PIPE_OPEN, Reader},
};

const STDOUT_EDGE: usize = 8000;
const STDERR_EDGE: usize = 2000;
const DRAIN: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);

pub(crate) struct Running {
    // Drop the group guard before the child can be killed and reaped by Tokio.
    group: Group,
    child: Child,
    stdout: Reader,
    stderr: Reader,
    started: Instant,
    status: Option<ExitStatus>,
    timed_out: bool,
}

impl Running {
    pub(crate) fn start(config: &ShellConfig, request: &ApprovalRequest<'_>) -> io::Result<Self> {
        let started = Instant::now();
        let mut child = Command::new(&config.program)
            .args(&config.args)
            .arg(request.command)
            .env_clear()
            .envs(&config.env)
            .current_dir(request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        // `process_group(0)` makes the leader's PID the group ID.
        let group = Group(child.id());
        let stdout = Reader::new(child.stdout.take().expect("piped stdout"), STDOUT_EDGE);
        let stderr = Reader::new(child.stderr.take().expect("piped stderr"), STDERR_EDGE);
        Ok(Self {
            group,
            child,
            stdout,
            stderr,
            started,
            status: None,
            timed_out: false,
        })
    }

    pub(crate) async fn finish(&mut self, timeout: Duration) -> Result<String, ToolError> {
        let waited = time::timeout_at(self.started + timeout, self.child.wait()).await;
        self.timed_out = waited.is_err();
        self.status = waited
            .as_ref()
            .ok()
            .and_then(|status| status.as_ref().ok())
            .copied();
        // On timeout, keep the leader unreaped until the group has been signalled. After a
        // normal wait, any surviving members still hold the group ID. If the group is empty,
        // kill fails unless the ID was already reused in the brief interval after reaping.
        self.group.terminate().await;
        let status = match waited {
            Ok(status) => status,
            Err(_) => self.child.wait().await,
        };
        self.status = status.as_ref().ok().copied();

        let deadline = Instant::now() + DRAIN;
        let ((stdout, stdout_warning), (stderr, stderr_warning)) =
            tokio::join!(self.stdout.finish(deadline), self.stderr.finish(deadline));
        let mut result = match &status {
            _ if self.timed_out => format!(
                "timed out after {} s; the command and the processes it started were killed",
                timeout.as_secs(),
            ),
            Ok(status) => match status.code() {
                Some(code) => format!("exit code: {code}"),
                None => format!(
                    "killed by signal {}",
                    status.signal().expect("Unix exit signal")
                ),
            },
            Err(error) => format!("Could not wait for the shell ({error})."),
        };
        if stdout.is_empty() && stderr.is_empty() {
            result.push_str("\n(no output)");
        }
        if !stdout.is_empty() {
            let _ = write!(result, "\nstdout:\n{stdout}");
        }
        if !stderr.is_empty() {
            let _ = write!(result, "\nstderr:\n{stderr}");
        }
        let warning = if stderr_warning == Some(PIPE_OPEN) {
            stderr_warning
        } else {
            stdout_warning.or(stderr_warning)
        };
        if let Some(warning) = warning {
            let _ = write!(result, "\n[output may be incomplete: {warning}]");
        }
        if self.timed_out || status.is_err() {
            Err(result.into())
        } else {
            Ok(result)
        }
    }

    pub(crate) fn audit(&self, data: &mut Value) {
        data["exit_code"] = json!(self.status.and_then(|status| status.code()));
        data["signal"] = json!(self.status.and_then(|status| status.signal()));
        data["timed_out"] = json!(self.timed_out);
        data["duration_ms"] =
            json!(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
        data["stdout_bytes"] = json!(self.stdout.bytes());
        data["stderr_bytes"] = json!(self.stderr.bytes());
    }
}

/// A separate process group whose guard stays armed until cleanup finishes.
struct Group(Option<u32>);

impl Group {
    async fn terminate(&mut self) {
        if let Some(pgid) = self.0 {
            terminate_group(pgid).await;
            self.0 = None;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let Some(pgid) = self.0.take() else {
            return;
        };
        if Handle::try_current().is_ok() {
            // Tokio reaps the kill process once it exits.
            let _ = Command::from(kill(pgid, "KILL")).spawn();
        } else {
            let _ = kill(pgid, "KILL").status();
        }
    }
}

async fn terminate_group(pgid: u32) {
    if !signal(pgid, "TERM").await {
        return;
    }
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        time::sleep(POLL).await;
        if !signal(pgid, "0").await {
            return;
        }
    }
    signal(pgid, "KILL").await;
}

async fn signal(pgid: u32, signal: &str) -> bool {
    Command::from(kill(pgid, signal))
        .status()
        .await
        .is_ok_and(|status| status.success())
}

fn kill(pgid: u32, signal: &str) -> std::process::Command {
    let mut command = std::process::Command::new("/bin/kill");
    command
        .args(["-s", signal, "--", &format!("-{pgid}")])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}
