# cortana-shell

Create `Shell` with a `ShellConfig` and an application-provided `Approver`, then register `Shell::tool()` on the agent. The settings provide the executable, its arguments, the complete child environment, a default directory, and the approval policy. The crate takes settings and models from its caller and depends only on `cortana-core` within the workspace.

Use `shell` in code mode to search, filter, aggregate, calculate, or transform data locally with an existing script, CLI, or short inline script. Print only the result the model needs.

The `shell` tool appends the command string to the executable arguments and runs it with empty stdin in an existing absolute directory. `ApprovalMode::Ask` is the default. `ApprovalMode::Allow` approves all commands. In the other modes, commands in `allow` bypass approval when they match exactly after trimming surrounding whitespace.

`ApprovalMode::Auto` takes an `AutoJudge`. After the exact `allow` list, commands or directories with hidden characters and directories with invalid UTF-8 go directly to the approver. Routine commands use a fixed program list, restricted syntax and options, and sensitive-path checks on lexical paths, resolved symlink ancestors, and dangling symlinks. The syntax accepts newline-separated commands and whitelisted safe `VAR=value` prefixes. `find -files0-from` requires classification.

The classifier gets `JUDGE_PROMPT` and one JSON message with the exact command and directory, recent owner input, pinned owner intent, compact prior tool arguments, and a background-task flag when applicable. Assistant prose and reasoning, tool output, and approval update bodies stay out of classification. An owner's text reply declining an approval can supply owner intent. The policy distinguishes hard red lines from actions that require specific owner intent, with stricter judgment in background tasks. It allows ordinary local reads, read-only queries of Cortana data, and safe local scripts with clear provenance. Choice providers can use `AutoJudge::single` with `JUDGE_CHOICES`.

Classification and optional review share a 60-second deadline. A fast `allow` runs the command immediately. With `AutoJudge::two_stage`, a fast `ask` sends the same request prefix to the reviewer, which may allow the command or supply a short reason for the approval card. Review failure preserves the fast `ask`. Fast classification errors, timeouts, and invalid answers go to the approver.

Each invocation gets its own process group. It ends background processes in that group after exit, timeout, or cancellation. The timeout defaults to 60 seconds and accepts up to 600 seconds. The result reports the exit code or signal and bounded stdout and stderr. The audit records the approval basis, any automatic outcome, and available execution metadata. It omits raw judge output and command text.
