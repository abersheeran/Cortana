# cortana-shell

Create `Shell` with a `ShellConfig` and an application-provided `Approver`, then register `Shell::tool()`. The settings supply the complete child environment, the default working directory and the default timeout. On Windows, `Shell::new` prefers PowerShell 7 (standard installation or Microsoft Store) and falls back to Windows PowerShell 5.1 if 7 is absent. Use `Shell::with_powershell` to pin a version. The tool runs without loading profiles or accepting interactive input. A Windows Job Object owns the process tree. The application asks before each command unless the owner explicitly allows it.

On macOS, the tool runs `/bin/zsh -f -c` with empty stdin in an existing absolute directory. The approver receives the validated command, working directory and timeout. It can allow execution with an audit basis, deny it with optional directions, or defer execution until the owner responds. An existing approval ID lets the caller reuse a pending request.

Each invocation has its own process group. Background processes in that group are cleaned up on exit, timeout or cancellation. The app defaults to 60 seconds and calls can request 1–600 seconds. Results include the exit code or signal, bounded stdout and stderr, and placeholders for binary streams. The `shell` audit event records the authorization basis, any automatic outcome and execution metadata. Command text stays out of the audit event.

On Windows the app also passes through `SystemRoot`, `WINDIR`, `PATHEXT`, `ComSpec`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `ProgramFiles`, `ProgramData`, `TEMP`, `TMP` when present. The runner preserves `SystemRoot` and `PSModuleAnalysisCachePath` before applying the supplied environment.

The Cortana app supplies the environment allowlist and `[shell.env]` overlay. It also supplies the policy, including exact and single-command prefix matches in `[shell].allow`, per-segment matching in `[shell].ask` and automatic risk review. See [Shell commands](../cortana/README.md#shell-commands).
