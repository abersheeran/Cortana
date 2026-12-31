# cortana-codex

Create `Codex` with `Codex::new`, an executable, optional global arguments, a session ledger path and an application-provided `Approver`. Register its tools and optionally attach an `Observer` before starting work. Each `codex` call runs one turn through a fresh local `codex app-server --listen stdio://` process.

Start with an absolute `cwd`, a short `title` and a self-contained `prompt`. Inspect `codex_sessions` by directory or session ID. Continue with `session` and `prompt`, optionally passing a new title. Codex retains the full thread. The local ledger keeps bounded prompt and reply excerpts, status, duration and context usage.

Each start and resume checks the server configuration, disables configured MCP servers and host integrations, and installs a read-only permission profile without network access that also denies common credential locations, Cortana's state directory and workspace secret files inside the OS sandbox. The approver reviews commands, patches and permission requests. An allow applies once. Explicit permission grants are limited to the current turn with strict review. Cortana never saves an allow rule.

Call `OwnerWait::enter` only when forwarding a request to the owner. Return exact option labels joined by `, ` for multiple selections, a custom answer, or `None` to skip the remaining group. Secret answers must come from the owner. Dropping a turn terminates its app-server process and releases the session.

## DeepSeek Harness

`SessionAgent::deepseek_harness` uses the same registry and process lifecycle with a separate `dsh-sessions.json` ledger. The `dsh` and `dsh_sessions` tools drive the local ACP v1 runtime in read-only mode. The client sends an empty MCP server list. It matches permission requests to pending tools in the active session and returns only one-shot decisions. Harness retains the complete conversation and resolves its own provider credentials.
