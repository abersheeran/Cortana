# cortana-shell

Create `Shell` with a `ShellConfig` and an application-provided `Approver`, then register `Shell::tool()` on the agent. The settings provide the executable, its arguments, the complete child environment, a default directory, and the approval policy. The crate takes settings and models from its caller and depends only on `cortana-core` within the workspace.

Use `shell` in code mode to search, filter, aggregate, calculate, or transform data locally with an existing script, CLI, or short inline script. Print only the result the model needs.

The `shell` tool appends the command string to the executable arguments and runs it with empty stdin in an existing absolute directory. `ApprovalMode::Ask` is the default. `ApprovalMode::Allow` approves all commands. In the other modes, commands in `allow` bypass approval when they match exactly after trimming surrounding whitespace.

`ApprovalMode::Auto` takes a `cortana_core::Model`. After the exact `allow` list, commands or directories with hidden characters and directories with invalid UTF-8 go directly to the approver. Routine read-only commands and small directory creations that pass the program, syntax, option, and path checks run directly, including newline-separated commands and commands with whitelisted safe `VAR=value` prefixes. The app-supplied model reviews the remaining commands with `JUDGE_PROMPT` and a single JSON message containing the exact command and directory. The judge can allow local reads of Cortana's own configuration and data and asks for approval before reading non-Cortana credentials, sending private data or Cortana's files elsewhere, or running downloaded or unknown-source scripts. Choice-based adapters can use `JUDGE_CHOICES`.

The judge has 60 seconds. A single `allow` approves after trimming surrounding whitespace and formatting and ignoring ASCII case. An `ask` answer, an invalid response, an error, or a timeout sends the command to the approver. The app receives the full command, working directory, timeout, run context, and the escalation reason for auto approval.

Each invocation gets its own process group. It ends background processes in that group after exit, timeout, or cancellation. The timeout defaults to 60 seconds and accepts up to 600 seconds. The result reports the exit code or signal and bounded stdout and stderr. The tool records one audit event for each validated call with its approval basis, any automatic approval outcome, and available execution metadata.
