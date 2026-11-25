# cortana-shell

Create `Shell` with a `ShellConfig` and an application-provided `Approver`, then register `Shell::tool()` on the agent. The settings provide the executable, its arguments, the complete child environment, a default directory, and the approval policy. The crate takes settings and models from its caller and depends only on `cortana-core` within the workspace.

The `shell` tool appends the command string to the executable arguments and runs it with empty stdin in an existing absolute directory. `ApprovalMode::Ask` is the default. `ApprovalMode::Allow` approves all commands. In the other modes, commands in `allow` bypass approval when they match exactly after trimming surrounding whitespace.

`ApprovalMode::Auto` takes a `cortana_core::Model`. Commands must use only [allowlisted programs](src/auto.rs) with permitted syntax and options and pass the sensitive path check to reach the judge. The judge reviews those commands with `JUDGE_PROMPT` and a single JSON message containing the command and directory. Choice-based adapters can use `JUDGE_CHOICES`. Only an `allow` answer from the judge approves automatically. An `ask` answer, a failure, an invalid response, or a 15-second timeout also sends the command to the approver. The app receives the full command, working directory, timeout, run context, and the escalation reason for auto approval.

Each invocation gets its own process group. It ends background processes in that group after exit, timeout, or cancellation. The timeout defaults to 60 seconds and accepts up to 600 seconds. The result reports the exit code or signal and bounded stdout and stderr. The tool records one audit event for each validated call with its approval basis, any automatic approval outcome, and available execution metadata.
