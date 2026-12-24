use std::{
    fmt::Write,
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use cortana_core::ToolError;
use serde_json::{Value, json};
use tokio::{
    process::Command,
    time::{self, Instant},
};

use crate::{
    Inner, Validated,
    capture::{PIPE_OPEN, Reader},
};

#[cfg(windows)]
use cortana_platform::JobChild as Child;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
#[cfg(unix)]
use tokio::{process::Child, runtime::Handle};

const STDOUT_EDGE: usize = 8000;
const STDERR_EDGE: usize = 2000;
const DRAIN: Duration = Duration::from_secs(1);
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(50);

pub(crate) struct Running {
    // Drop the group guard before the child can be killed and reaped by Tokio.
    #[cfg(unix)]
    group: Group,
    child: Child,
    stdout: Reader,
    stderr: Reader,
    started: Instant,
    status: Option<ExitStatus>,
    timed_out: bool,
}

#[cfg(windows)]
fn powershell_command(command: &str) -> String {
    format!(
        "[Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n{}",
        command.trim()
    )
}

#[cfg(windows)]
#[test]
fn powershell_executes_exactly_the_trimmed_approval() {
    let raw = "\r\n\t Get-Date\nWrite-Output '  '  \n";
    let script = powershell_command(raw);
    assert_eq!(script.split_once('\n').unwrap().1, raw.trim());
}

impl Running {
    pub(super) fn start(shell: &Inner, request: &Validated<'_>) -> io::Result<Self> {
        let config = &shell.config;
        let started = Instant::now();
        #[cfg(unix)]
        let mut command = {
            let mut cmd = Command::new("/bin/zsh");
            cmd.args(["-f", "-c"]).arg(request.command).process_group(0);
            cmd
        };
        #[cfg(windows)]
        let mut command = {
            let mut cmd = Command::new(shell.powershell.executable()?);
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(powershell_command(request.command));
            cmd
        };
        command.env_clear();
        #[cfg(windows)]
        // Let the selected engine build its own PSModulePath.
        for key in ["SystemRoot", "PSModuleAnalysisCachePath"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .envs(&config.env)
            .current_dir(&request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        let mut child = command.spawn()?;
        #[cfg(windows)]
        let mut child = cortana_platform::job(command).spawn()?;
        #[cfg(unix)]
        // `process_group(0)` makes the leader's PID the group ID.
        let group = Group(child.id());
        #[cfg(unix)]
        let (out, err) = (child.stdout.take(), child.stderr.take());
        #[cfg(windows)]
        let (out, err) = (child.stdout().take(), child.stderr().take());
        let stdout = Reader::new(out.expect("piped stdout"), STDOUT_EDGE);
        let stderr = Reader::new(err.expect("piped stderr"), STDERR_EDGE);
        Ok(Self {
            #[cfg(unix)]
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
        #[cfg(unix)]
        let wait = self.child.wait();
        // Wait just for PowerShell. A detached grandchild must not hold up the result.
        #[cfg(windows)]
        let wait = self.child.inner_mut().wait();
        let waited = time::timeout_at(self.started + timeout, wait).await;
        self.timed_out = waited.is_err();
        self.status = waited
            .as_ref()
            .ok()
            .and_then(|status| status.as_ref().ok())
            .copied();
        // On timeout, keep the leader unreaped until the group has been signalled. After a
        // normal wait, any surviving members still hold the group ID. If the group is empty,
        // kill fails unless the ID was already reused in the brief interval after reaping.
        #[cfg(unix)]
        self.group.terminate().await;
        #[cfg(windows)]
        if let Err(error) = self.child.start_kill()
            && self.timed_out
        {
            return Err(error.into());
        }
        let status = match waited {
            Ok(status) => status,
            Err(_) => self.child.wait().await,
        };
        self.status = status.as_ref().ok().copied();

        let deadline = Instant::now() + DRAIN;
        let ((stdout, stdout_warning), (stderr, stderr_warning)) =
            tokio::join!(self.stdout.finish(deadline), self.stderr.finish(deadline));
        // A CR from the Windows console must not become part of the last field.
        #[cfg(windows)]
        let (stdout, stderr) = (stdout.replace("\r\n", "\n"), stderr.replace("\r\n", "\n"));
        let mut result = match &status {
            _ if self.timed_out => format!(
                "timed out after {} s; the command and the processes it started were killed",
                timeout.as_secs(),
            ),
            Ok(status) => match status.code() {
                Some(code) => format!("exit code: {code}"),
                #[cfg(windows)]
                None => "process terminated".to_owned(),
                #[cfg(unix)]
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
        #[cfg(unix)]
        {
            data["signal"] = json!(self.status.and_then(|status| status.signal()));
        }
        #[cfg(windows)]
        {
            data["signal"] = Value::Null;
        }
        data["timed_out"] = json!(self.timed_out);
        data["duration_ms"] =
            json!(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
        data["stdout_bytes"] = json!(self.stdout.bytes());
        data["stderr_bytes"] = json!(self.stderr.bytes());
    }
}

/// A separate process group whose guard stays armed until cleanup finishes.
#[cfg(unix)]
struct Group(Option<u32>);

#[cfg(unix)]
impl Group {
    async fn terminate(&mut self) {
        if let Some(pgid) = self.0 {
            terminate_group(pgid).await;
            self.0 = None;
        }
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
async fn signal(pgid: u32, signal: &str) -> bool {
    Command::from(kill(pgid, signal))
        .status()
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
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
