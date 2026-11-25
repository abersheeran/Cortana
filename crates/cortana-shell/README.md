# cortana-shell

Create `Shell` with a `ShellConfig` and an application-provided `Approver`, then register `Shell::tool()` on the agent. The settings provide the executable, its arguments, the complete child environment, a default directory, and the approval policy. The crate takes all settings from its caller.

The `shell` tool appends the command string to the executable arguments and runs it with empty stdin in an existing absolute directory. `ApprovalMode::Ask` is the default. Commands in `allow` bypass the approver when they match exactly after trimming surrounding whitespace. `ApprovalMode::Allow` approves all commands. For other commands, the approver receives the full command, working directory, timeout, and run context.

Each invocation gets its own process group. It ends background processes in that group after exit, timeout, or cancellation. The timeout defaults to 60 seconds and accepts up to 600 seconds. The result reports the exit code or signal and bounded stdout and stderr. The tool records one audit event for each validated call with its approval basis and available execution metadata.
