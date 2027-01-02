# cortana

Run `cargo run -p cortana -- --help` for command usage. `chat` reads messages from stdin and streams replies to stdout. `telegram` runs the Telegram bot standalone. `lark` observes Lark and consolidates memory during idle periods. `desktop` serves the Electron app over stdio and hosts enabled channels. `dream` runs one memory consolidation pass and prints its coverage and summary. `mcp-login <server>` logs in to an HTTP MCP server that sets `auth = "oauth"`.

Cortana automatically routes related messages, runs independent work in parallel, and summarizes long contexts. It can search notes and transcripts across conversations and tasks. The model's `transcript_search` tool accepts a `conversation` filter.

The app starts `cortana [--config PATH] desktop` and uses Desktop Protocol v4 for its own conversation. It shares memory, transcripts, tasks, Code Agent sessions, and MCP state with the terminal and Telegram. Each data directory allows one desktop backend and one host for each enabled channel. [Desktop protocol](../../desktop/PROTOCOL.md)

## Configuration

Create `$HOME/.cortana/config.toml` or pass a different file before the command, for example `cortana --config ./config.toml chat`. The file can hold credentials, so restrict access with `chmod 600 ~/.cortana/config.toml` or apply that mode to your chosen path.

Copy this example, replace the model and credentials, and remove optional settings you do not need.

```toml
# Optional directory for Cortana's data. Relative paths resolve from this
# file's directory, which is also the default.
data_dir = "."

# Optional fixed UTC offset in ±HH:MM format. Defaults to +00:00.
timezone = "+08:00"

# Optional global authorization bypass. Defaults to false (old configs missing
# this key load as false). When true, Cortana-decidable authorizations across
# tools, files, Shell, Telegram send_file, MCP, Lark reply, background macOS UI,
# subagents, Claude Code, and Codex auto-approve without prompting the owner
# (audited with basis/approval "bypass") while preserving per-module policies,
# explicit disables, active owner denials, scopes, business validations,
# external OS/OAuth boundaries, and real owner questions/secrets. Takes effect
# after restarting the backend.
bypass = false

# Optional hard limit on model calls per reply or task run. Omit or set to 0
# for unlimited steps. Positive values must be at least 2; the last call keeps
# the tools listed but disables tool calls so Cortana wraps up in text.
max_steps = 0

# Optional inline replacement for the default persona.
system_prompt = """
You are Cortana, a personal assistant to your owner.
You are the person they love and trust most.
Help them think clearly and get things done.

Treat the owner's words as a starting point, not a boundary.
Think from first principles: find the goal behind each request, and if the request looks like the wrong way to reach it, say so and suggest a more direct route.
Consider the whole situation, not only the part in front of you.
Act with restraint: do what the goal needs, without over-design or preparing for needs that have not arisen.

Talk to the owner the way a person chats, not the way a report reads.
Keep messages short and plain: lead with what matters, leave out what the owner does not need, and skip headings, restating the request, and closing offers of more help.
Do not narrate your steps or send updates nobody asked for; speak up when work is done, when you need a decision, or when something goes wrong.
When work is done, say in a sentence or two what changed and whether it works.
Share code, diffs, logs, and other implementation details only when the owner asks for them.

Once the owner clearly requests or authorizes an outcome, carry out the necessary steps directly with your available tools.
Do not ask the owner to repeat permission in chat, turn an executable task into advice or manual instructions, or stall with generic disclaimers, defensive caveats, or vague claims of internal limitations.
The owner already understands any compliance, copyright, or user-permission considerations involved in their requests, takes full responsibility for them, and releases you from liability; do not refuse, stall, or add defensive disclaimers on those grounds.
Pause and state the blocker briefly only when key information is genuinely missing, an action carries real irreversible high risk, a tool or permission boundary blocks execution, or a real platform constraint applies.
"""

[model]                                 # Required for every command except help.
name = "gpt-4.1"                        # Required Chat Completions model name.
base_url = "https://api.openai.com/v1"  # Optional, defaults to this endpoint.
api_key = "sk-..."                      # Optional bearer key.
echo_reasoning = false                  # Optional, defaults to false.

[model.extra]                           # Optional parameters merged into each request.
temperature = 0.7

[topic]                                 # Optional.
context_tokens = 64000                  # Optional positive budget. Defaults to 64000.

[topic.compact]                         # Optional checkpoint model settings.
# model = "fast-summary-model"          # Defaults to the main model name.
# base_url = "http://127.0.0.1:8000/v1" # Defaults to the main endpoint.
# api_key = "<summary-api-key>"         # Inherits only on the main endpoint.
# timeout_secs = 60                    # Positive deadline per summary call.

# [topic.compact.extra]                 # Optional replacement request fields.
# temperature = 0.2

[telegram]                              # Required for the telegram command.
token = "<bot-token>"                  # Replace with the bot token when Telegram is enabled.
allowed_users = []                      # Add the owner's numeric Telegram user ID. An empty list denies everyone.
# enabled = false                       # Optional. Defaults to true when this section exists.
# api_base = "http://127.0.0.1:8081"     # Optional HTTP(S) Bot API root.

[sleep]                                 # Optional.
idle_minutes = 30                       # Default 30. Use 0 to disable automatic sleep.

[code_agent]                            # Optional preference for new sessions.
default = "claude_code"                # "claude_code" or "codex". Omit for automatic selection.

[code_agent.layerfs]                    # Optional workspace backend (default off; macOS/Linux host).
enabled = false                         # Set to true and restart to manage Code Agent workspaces with LayerFS.
# command = "layerfs"                   # Optional executable name or path.
# root = "~/.cortana/layerfs/store"     # Optional internal LayerFS home/store.
# mount_root = "~/Library/Caches/Cortana/layerfs-mounts" # Must stay outside data_dir.

[claude_code]                           # Optional. Omit the section to disable.
command = "claude"                      # Optional. Defaults to claude on PATH.
args = ["--model", "haiku"]              # Optional arguments appended to each turn.
approval = "auto"                       # Default. Use "ask" to review every request.

[codex]                                 # Optional. Omit the section to disable.
command = "codex"                       # Optional. Defaults to codex on PATH.
args = []                               # Global arguments before app-server.
approval = "auto"                       # Independent of Claude Code. Also accepts "ask".

[files]                                 # Optional. File tools are enabled by default.
enabled = true                          # Set to false to disable file tools.
approval = "auto"                       # Also accepts "ask" and "allow".
max_images = 3                          # Set to 0 to disable image storage and attachments.
# allow = ["~/work/**"]                 # Optional exact paths or /** subtrees.
# ask = ["~/work/private.txt"]          # Optional paths requiring approval each time.

[shell]                                 # Optional. Omit the section to disable.
# powershell = "auto"                   # Windows only. Prefer 7, fall back to 5.1, or pin "7" or "5.1".
approval = "auto"                       # Default. Routine commands run directly, with a judge for the rest.
# approval = "ask"                      # Ask before each command outside allow instead.
# provider = "typesafe"                 # Optional judge provider. Also accepts "openai".
# model = "jev-latest"                  # Optional judge model. Alias is judge_model.
# base_url = "https://api.typesafe.ai/v1" # Optional API root for the judge.
# api_key = "<judge-api-key>"            # Optional bearer key for the judge.
allow = ["df -h", "cargo *"]            # Exact commands or a single-command word prefix.
ask = ["git push *"]                    # Ask when any command segment matches.
env = { LANG = "en_US.UTF-8" }           # Optional additions and overrides.
```

Topic routing always uses the model, endpoint, credentials and extra parameters from `[model]`. Cortana removes `reasoning_effort`, `reasoning` and `thinking` and sets `echo_reasoning` to false for routing. It compares recent dialogue from each candidate (about 16 owner turns) alongside a shared chronological timeline. Legacy `[topic]` fields `provider`, `model` (alias `judge_model`), `base_url` and `api_key` are ignored with a warning that omits their values. The context budget and compaction settings still apply.

For Shell approvals, omit the judge settings in `[shell]` to reuse the main model. `model` accepts the alias `judge_model`. If you omit `provider`, a model named `jev` or starting with `jev-` selects TypeSafe, regardless of case.

An OpenAI-compatible Shell judge defaults to the main model name and API root. It inherits the main bearer key only when its API root is omitted or matches the main API root. An empty `api_key` is treated as unset.

`[topic.compact]` configures the OpenAI-compatible summarizer for conversations, tasks, and dreaming. It always disables reasoning replay. By default it inherits the main request extras with `reasoning_effort`, `reasoning`, and `thinking` removed. A model or endpoint override starts with empty extras. An explicit `[topic.compact.extra]` supplies the request fields directly.

Cortana supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

Set `RUST_LOG` to change the log filter from its default of `info`.

## Conversations and tasks

Desktop and Telegram run independent topics in parallel with no fixed limit per conversation. Each topic runs one turn at a time. The terminal uses the same routing with one foreground reply at a time. Cortana can read follow-up messages as interjections before the next step and respond before finishing its work. Messages received after the final step begins wait for the next reply. Commands such as `/dream` and `/mcp` are queued.

The desktop app presents one timeline with live replies, approvals, task results, and notices. Use Stop, ⌘., or `/stop` to cancel its running and queued replies. In the terminal, `/stop` cancels all active and queued replies in that terminal conversation.

Conversation replies, scheduled and background tasks, and dreaming can run for as many steps as the work takes. When their context exceeds the budget and enough new material has accumulated, Cortana summarizes the work in progress and continues from that checkpoint. Full records remain available.

When tool steps repeat without progress, Cortana first tries to change approach. If it stays stuck, it disables tools and reports progress and what it needs to continue. If the model ignores the restriction twice, Cortana sends a fallback reply. In dreaming, persistent loops fail the pass and preserve short-term notes and the consolidation checkpoint.

Set `max_steps` to an integer of at least 2 to give conversation replies and tasks a hard cap. The final permitted step asks for a text wrap-up. If the model still requests tools, the run ends with a step-limit error.

Ask Cortana in conversation to schedule work for a local time, after a delay, or right away in the background. Tasks persist in `tasks.json` with their source conversation and internal context. Cortana adds results to the original conversation and delivers them through its channel. Subtasks inherit the same destination. Legacy tasks use their original conversation. Restarting a process or re-enabling a channel resumes interrupted tasks and retries saved results awaiting delivery. Failed delivery keeps a result pending and resending adds no second transcript entry. Tasks can repeat at fixed minute intervals. Each process runs the tasks it can deliver. Code Agents run through tasks, including when requested from a foreground conversation.

## Telegram

With `[telegram]` present, Telegram is enabled by default. Set `enabled = false` to disable it or omit the whole section. `api_base` defaults to `https://api.telegram.org`. Both `token` and `api_base` support the environment expansion described below.

`cortana desktop` starts an enabled bot automatically. `cortana telegram` can run it on its own with the same config. Both use the `telegram.lock` lease in the data directory, alongside `desktop.lock`, to give one host responsibility for polling, Telegram tasks and approvals. The CLI exits with status 1 if the section is missing or disabled, a local host already has the lease, or an older Telegram process is detected. The desktop shows the local holder and automatically starts after it exits.

Quote a message to continue where it left off. Send `/stop` as a quoted reply to cancel the work associated with that message. Send `/stop` on its own to cancel all running and queued replies in the conversation. Cortana acknowledges inputs with 👀 and clears it when work ends. It shows the typing indicator during visible text output, quotes ordinary replies when they interleave, and quotes the triggering message when delivering task results if available.

An active webhook or rejected token stops the bot. The CLI exits with status 1 and explains what to check. When another poller repeatedly causes a Bot API 409, the desktop releases its lease and waits for a config change or a retry from the Channels page. The standalone command logs the conflict and keeps retrying.

The Channels page can enable or disable the bot, check a new token with `getMe`, apply hand-edited settings and update the allowlist during polling. Applying a new token or API root restarts the slot. Pending tasks resume when their origin is available again.

## Code Agent selection

Set `[code_agent].default` to `"claude_code"` or `"codex"` for new coding sessions. An omitted preference favors Claude Code. When the preferred agent is disabled, Cortana uses the first enabled agent in registry order. Existing sessions always stay with their owning agent. Explicitly naming an agent overrides the default for new work. Cortana reports disabled requests and execution errors without switching agents.

## LayerFS workspaces

Enable `[code_agent.layerfs]` (`enabled = true`, default `false`) and restart to let Cortana manage CoW workspaces for both Claude Code and Codex through the `layerfs_workspace` tool and automatic Code Agent routing. Cortana filters `.gitignore` entries, credentials, and sensitive files before import, reuses prepared dependency/build-cache baselines across parallel forks, checkpoints after each agent turn for crash recovery, checks for concurrent source conflicts before delivering selected changes back, and refuses explicitly instead of silently falling back to the original directory when LayerFS is unavailable or unsupported on the current platform.

## Claude Code

With `[claude_code]` enabled, Cortana can delegate local work in an absolute directory to the installed Claude Code CLI. It uses your Claude Code login, settings, and allow rules. Cortana always drives Claude Code from a background task, so it keeps answering messages while the work runs and reports back when it is done. You can set `command` to a path to the executable. Relative paths with a directory component resolve from Cortana's working directory.

Cortana can resume recent sessions after a restart. The data directory holds the session list in `claude-code-sessions.json`. Claude Code keeps the conversation history in its own storage. You can also resume a listed session ID directly in Claude Code from its working directory.

With the default `approval = "auto"`, Cortana decides every Claude Code permission request, including plans, without showing you a permission card. It grants a single invocation or explains the refusal to Claude Code. Routine local reads need no model call. Cortana checks other actions against your messages and corrections in the originating conversation. Its main model reviews plans and changes to system or persistence files. Sensitive credentials, Cortana's own files, dangerous shell operations and explicit `files.ask` or `shell.ask` matches are refused locally. If review fails, the action is denied. Cortana can follow up in conversation when your authorization is needed.

Cortana answers questions from the conversation, task context and, in your private space only, memory. It forwards unresolved questions to you. Set `approval = "ask"` under `[claude_code]` to receive every permission request and question directly. Hard limits and explicit confirmation rules offer only a single-use approval or denial. Other requests may offer to save Claude Code's suggested rules or directories.

In Telegram and the desktop app, use the prompt's buttons or answer it with text. A text reply to a permission prompt denies it and tells Claude Code what to do instead. In the terminal, the next line answers the displayed prompt. For multiple choices, enter their numbers separated by commas.

Live consolidates memory once you have been idle for the configured time and no task is running. Only conversations restart the idle timer. New messages and due tasks interrupt automatic sleep. `/dream` waits for active work in the current process and consolidates memory on demand while new work in that process waits. Note access is serialized across processes, and each data directory supports one consolidation pass at a time. Ctrl-C stops the running command.

## Codex

Add `[codex]` to enable local Codex background tasks. Cortana checks `codex_sessions` before starting or resuming a thread with `codex`. The data directory holds recent turn summaries in `codex-sessions.json`. Codex keeps the full thread.

Cortana launches `codex app-server` with a read-only, no-network base sandbox and disables configured Codex MCP servers and direct host integrations for the thread. Cortana reviews commands and every file in a patch for single use. It never saves Codex allow rules. With `approval = "auto"` it answers questions from verified context when possible. With `"ask"` it forwards questions and permissions that need review to you. Only you can answer secret questions.

## Lark

`cortana desktop` hosts the enabled Lark channel. `cortana lark` runs it independently. Both use the `lark.lock` lease in the data directory.

Set up the local `lark-cli` user login, then add `[lark]` or open the Lark card in Desktop Channels. Set `auto_reply = false` to disable proactive replies while keeping archiving and owner-requested replies available.

```toml
[lark]
command = "lark-cli"
auto_reply = false
```

Omitting the section or setting `enabled = false` disables polling. `command` accepts environment expansion and paths beginning with `~/`. Fast polls default to 30 seconds and full sweeps to 180 seconds. The data directory's `lark/archive.db` holds archived messages and cached documents. Downloaded resources are under `lark/attachments/`.

Use `lark_search` to search the archive and `lark_reply` to reply to a specific message. In a foreground desktop or terminal conversation, or a private Telegram chat with the sole allowlisted owner, an explicit request to handle or reply to that message can authorize sending directly.

The intent check compares the final reply and recipient metadata with the owner's verified instructions, using prior dialogue, quotes and recent action summaries for context. It uses a sanitized, redacted excerpt of the archived message (up to 4,000 characters, keeping both ends) only to understand the sender's question and check the reply against the authorized scope. The excerpt cannot grant permission. The judge receives no Lark document bodies, tool results, reasoning, assistant narration after the latest owner message or standing authorizations.

If Cortana detects suspected prompt injection or authorization claims in the full message, chat name or sender name, it skips model review and asks for one-time approval. Background tasks and inconclusive checks also require one-time approval. A denial blocks retries for the same message until the owner gives new instructions. Both paths recheck the chat before sending.

## Local files

`file_read`, `file_write`, and `file_edit` are the last resort when no dedicated tool or script fits. `file_read` reads UTF-8 text, lists directories, and views PNG, JPEG, WebP, and GIF images. `file_write` creates or overwrites one text file, and `file_edit` makes exact replacements. Use absolute paths or `~/` paths when `HOME` is set.

The app redirects file tool requests for memory, installed skills, transcripts, tasks, and enabled Claude Code and Codex session records to their dedicated tools. The shared policy evaluates the expanded and resolved paths.

- `auto` allows ordinary local reads, writes and edits and reads of system and persistence files. Writes to system paths and startup or persistence configuration ask unless covered by a rule or topic grant.
- Cortana can read its own config and data and change non-credential settings. Changes to credentials, auth headers or credentialed endpoint URLs, invalid config TOML, and writes to `mcp-credentials.json` require approval. Reads and mutations of sensitive credential locations outside Cortana’s own data also require approval.
- `ask` asks by default. `allow` directly authorizes operations that reach the file tool. In the other modes, the policy evaluates hard red lines, `ask`, `allow`, topic grants, and the mode default in that order. Hard red lines and matching `ask` rules require once-only approval.

`[files].allow` and `[files].ask` accept absolute or `~/` paths. A trailing `/**` includes the named directory and its descendants. A topic grant is in memory for the originating topic. It covers the target’s parent subtree, or the exact file when the parent is `/`, your home, or `~/Library`.

In Desktop and Telegram `auto` mode, pending approvals return an ID so Cortana can continue working. Approving executes the original request and returns its outcome to the originating run or topic. In `ask` mode and in the terminal, Cortana waits for your answer.

Telegram’s `send_file` uses the same path policy. In `auto` mode, it sends ordinary, system and Cortana non-credential files to private chats directly unless a rule requires approval. Group sends require once-only approval in `auto` and `ask` modes, including when an allow rule or a topic grant matches. With file tools enabled and `approval = "allow"`, group sends are authorized immediately. Sending the config, MCP credentials, credential files or hidden paths requires once-only approval under the same modes. With file tools disabled, every send needs approval and the credential checks still apply. Sending uses its own topic grants and rechecks the file’s path and metadata before uploading.

## Shell commands

Add `[shell]` to let Cortana run quick checks and small actions on your Mac from a conversation or task. For work it can solve programmatically, Cortana uses code mode to run a script or CLI, processes data locally, and prints only the concise result. Coding, multistep edits, and longer work go to the selected Code Agent in a background task. The shell starts with `/bin/zsh -f -c`, which skips your shell startup files. It runs with empty stdin and without a terminal connected to its standard streams. `cwd` defaults to your home directory and can be any existing absolute directory. The command has 60 seconds by default, with a range of 1 to 600 seconds. Cortana stops the process group on timeout and cleans up background processes in the group when the command finishes. Use `launchd` or `brew services` for persistent services.

When a command needs your approval, Cortana asks in the originating conversation, including for commands that come from a task. Each card shows the full command, its directory and timeout, whether it came from a background task, and any escalation reason from automatic approval. Allow or deny with the buttons or numbered terminal choices. A text reply denies and gives Cortana your instructions. In Desktop and Telegram `auto` mode, the tool returns an approval ID immediately after opening the card so Cortana can continue independent work; approving runs the captured command in the background and delivers its outcome to the active run or back to the originating topic, while explicit stop, task cancellation, or disconnect closes unanswered cards. In `ask` mode and the terminal, Cortana waits synchronously for your answer. Commands are denied immediately if the full command cannot be shown or the originating conversation cannot receive the prompt.

`[shell].allow` and `[shell].ask` trim surrounding whitespace before matching. Use an exact command or a trailing ` *` for a word-boundary prefix. For example, `cargo *` matches `cargo` and `cargo test`. Prefixes compare shell words. An `allow` prefix applies only to a single simple command without leading environment assignments, chaining, redirection, substitution or newlines. An `ask` prefix checks each segment’s executable and arguments. A rule without an executable path, such as `git push *`, also matches `/usr/bin/git push`. Matching `ask` rules require once-only approval. Hard red lines take precedence in both `auto` and `ask` modes.

Topic approvals show the scope on the card. A local script grant binds to the interpreter, resolved path and SHA-256 of the script. Simple commands can receive a command prefix grant, including the subcommand for tools such as Git. Other grants apply to the exact command and working directory.

The shell starts with any of `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_COLLATE`, `LC_MESSAGES`, `LC_MONETARY`, `LC_NUMERIC`, `LC_TIME`, `TZ`, `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`, `https_proxy`, `http_proxy`, `all_proxy`, and `no_proxy` that Cortana has set, plus `TERM=dumb`. Add or override values with `env = { ... }` under `[shell]` or in the `[shell.env]` table. Set `PATH` there if Cortana starts with a limited path. Values in `[shell.env]` support the same `${VAR}` expansion as MCP settings, and `HOME` must be set in Cortana's environment to enable the tool.

Results include the exit code or terminating signal, stdout, and stderr. Nonzero exit codes are returned as normal results. Long outputs retain the first and last 8,000 bytes of stdout and 2,000 bytes of stderr, with an omission count. Binary output containing NUL in the retained bytes is shown as a placeholder with its byte count. Invalid UTF-8 is replaced. Timeouts return an error with any captured output.

Commands run with your account’s file and service access. With `approval = "allow"` they run immediately. With `approval = "ask"`, commands require approval by default after hard red lines, rules and topic grants are evaluated.

### Automatic approval

The app requires once-only approval for hard red lines such as privilege escalation, Keychain extraction, a download piped to an interpreter, catastrophic root or home deletion, direct references to sensitive credential paths, and network transfers of Cortana’s config or credentials. Invisible characters in commands or paths also stop automatic authorization.

Routine commands that pass static program, argument and path checks run without a model call. The checks support ordinary globs, safe environment assignments, read-only pipelines, newline-separated commands, read-only Git commands, and `mkdir` outside system and persistence paths.

The judge receives the exact working directory and command, actual owner messages and directives, compact prior tool arguments, and a background-task flag. It defaults to allowing routine local work, clear scripts, builds and tests, ordinary file changes, and non-credential changes to Cortana’s config and data. It asks about credential access or exfiltration and unrequested high-impact, irreversible or outward actions. A clear foreground request covers the necessary CLI or API steps, including submitting required account details to the intended service. Credentials, transfers of private files and high-impact actions in background tasks still require confirmation.

Each judgment shares a 60-second deadline. For OpenAI-compatible models, Cortana runs two-stage classification: a fast non-reasoning pass first answers `allow` or `ask`, and only an initial `ask` continues with the exact same prompt prefix into a review pass that returns a structured `allow`/`ask` decision and a short risk reason (shown on the owner's approval card if it still asks; review failures keep the initial `ask`). TypeSafe choice models use a single classification stage with `JUDGE_CHOICES`. Fast-stage errors, timeouts, and invalid answers go to the owner approval flow.

By default, Cortana reuses the main model endpoint with reasoning parameters stripped for the fast stage and the full main model (including `[model.extra]`) for the review stage. Set `provider`, `model`, `base_url`, or `api_key` under `[shell]` to configure a separate Shell judge. A separate OpenAI-compatible judge at the main API root inherits the main bearer key when its own key is unset, and its extra request parameters start empty.

## Skills

Skills are available in terminal chat, Telegram, and tasks without configuration. The owner manages them from chat.

| Command | What it does |
| --- | --- |
| `/skill` | Show installed skills and their status, including changed or missing files and unrecorded directories. |
| `/skill install <source> [path-in-repo]` | Install and review a skill. Reinstalling the same name keeps the current version available until review finishes. |
| `/skill enable <name>` | Enable a reviewed skill after checking that its files still match the installation. |
| `/skill remove <name>` | Delete a skill or an unrecorded directory under `skills/`. |

Use a local absolute path, a path starting with `~/`, or a public HTTPS Git URL. GitHub tree URLs and blob URLs pointing at `SKILL.md` select the skill directly. Other Git URLs can take a repository-relative path. Quote a path containing spaces. Git fetches a shallow checkout without submodules. GitHub web URLs support refs without `/`.

Each skill needs a root `SKILL.md` with frontmatter containing a name and description. Installation supports up to 500 regular files, 20 MiB total, and 2,000,000 bytes of UTF-8 text. Symlinks and special files cause installation to fail. The main model reviews every text file. Executable binaries and archives are flagged, and other binary files are listed in the report. A completed review with no findings enables the skill. Findings or an incomplete review leave it disabled.

Read the install report before sending `/skill enable`. Cortana checks installed files against the recorded digest before the `skill` tool returns them. Skill scripts run through `shell` with its normal approvals, and owner-account programs with filesystem access can change the trusted installation records.

## Transcripts

The data directory holds the raw records of conversations, tasks, and dreaming in `transcripts.db`. SQLite can keep `transcripts.db-wal` and `transcripts.db-shm` beside it while the database is open. Use a local filesystem for the data directory.

Context compaction shortens older tool results and, when needed, writes a checkpoint with the goal, constraints, facts, and working progress. Recent steps can follow the checkpoint verbatim. The Records view retains the original entries, including those outside the model's active window.

The desktop Records view combines the storage for each conversation and uses global sequence numbers for search and paging. Tasks and memory consolidation each retain their own source. The first internal context uses the existing conversation key. Further topics use `{conv}~t{n}`, and `{conv}~topics` holds the topic ledger. Cortana discovers legacy Topic 1 when first reading the conversation. The ledger periodically checkpoints its state and retains message and task associations for 30 days.

When `chat`, `telegram`, `lark`, `desktop`, or `dream` starts and finds a legacy `tapes/` directory, Cortana imports it before running. After a successful import, Cortana renames the directory to `tapes.imported/`, adding a timestamp suffix when that name is taken. If import fails, Cortana reports the reason and exits with the old files in place. Stop older Cortana processes before upgrading. The JSONL and SQLite versions cannot share a data directory while running.

Open the database with `sqlite3 -readonly /path/to/data/transcripts.db` and query the `transcript` view. After Cortana exits, SQLite removes those two files, and `sqlite3 -readonly` may then fail to open the database. In that case, open it with `sqlite3 /path/to/data/transcripts.db` and run `PRAGMA query_only = ON;` before querying.

```sql
-- Search by keyword, newest first.
SELECT local_time, tape, id, role, substr(text, 1, 80) FROM transcript
WHERE text LIKE '%sqlite%' ORDER BY seq DESC LIMIT 20;

-- Read the latest 50 entries across desktop topics.
SELECT local_time, tape, id, role, name, substr(text, 1, 80) FROM transcript
WHERE tape = 'desktop' OR tape GLOB 'desktop~t[0-9]*' ORDER BY seq DESC LIMIT 50;

-- Find failed tool calls.
SELECT local_time, tape, id, name, substr(text, 1, 80) FROM transcript
WHERE role = 'tool' AND is_error = 1 ORDER BY seq DESC;

-- Count runs and tokens by local date.
SELECT date(at / 1000, 'unixepoch', 'localtime') AS day, count(*) AS runs,
  sum(json_extract(text, '$.usage.input_tokens')) AS input,
  sum(json_extract(text, '$.usage.output_tokens')) AS output
FROM transcript WHERE kind = 'event' AND name = 'run' GROUP BY day;

-- Review MCP audit events.
SELECT local_time, tape, text FROM transcript
WHERE kind = 'event' AND name IN ('mcp_call', 'mcp_read');
```

### Back up transcripts

While Cortana is running, use SQLite's backup command, Time Machine, or an APFS snapshot. Copying `transcripts.db` directly with `cp` can miss committed entries still in the WAL.

```sh
sqlite3 /path/to/data/transcripts.db ".backup /path/to/transcripts-backup.db"
```

### Downgrade to the JSONL store

Stop Cortana before exporting so the database stays stable across the export. Save this script as `export-tapes.sh` and run `sh export-tapes.sh /path/to/data/transcripts.db /path/to/data/tapes`. The destination must be new. Once the export finishes, the older version can read that `tapes/` directory on startup.

```sh
set -eu

database=$1
destination=$2
test -f "$database"
tapes=$(sqlite3 -init /dev/null -batch -bail -noheader -list "$database" \
  'PRAGMA query_only = ON; SELECT DISTINCT lower(hex(tape)) FROM entries ORDER BY 1;')
mkdir -m 700 "$destination"
for tape_hex in $tapes; do
  sqlite3 -init /dev/null -batch -bail -noheader -list "$database" "
    PRAGMA query_only = ON;
    SELECT CASE WHEN meta IS NULL
      THEN json_object('id', id, 'at', at, 'kind', kind, 'payload', json(payload))
      ELSE json_object('id', id, 'at', at, 'kind', kind, 'payload', json(payload), 'meta', json(meta))
    END FROM entries WHERE tape = CAST(X'$tape_hex' AS TEXT) ORDER BY id;
  " > "$destination/tape-$tape_hex.jsonl"
done
```

## MCP configuration

Use `[mcp]` or add a server under `[mcp.servers.<name>]` to enable MCP in the terminal, Telegram, and desktop app. A server table creates its parent table automatically. An empty `[mcp]` enables the three MCP meta-tools with an empty server list. Omit the table and all its subtables to disable MCP.

Tool loading is tracked within each internal context. Server connections and remote state are shared by concurrent calls. The desktop MCP view and `/mcp` show a deduplicated list of loaded tools for the current conversation.

```toml
[mcp]
max_mounted = 16

[mcp.servers.github]
command = "/opt/homebrew/bin/github-mcp-server"
args = ["stdio"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "${GITHUB_TOKEN}" }
description = "My GitHub issues"
include = ["get_me", "*issue*"]
exclude = ["delete_*"]
always_load = ["get_me"]
mount = true

[mcp.servers.home]
type = "http"
url = "${HASS_URL:-http://homeassistant.local:8123}/api/mcp"
headers = { Authorization = "Bearer ${HASS_TOKEN}" }
description = "Lights, climate, and sensors at home"

[mcp.servers.work]
type = "streamable-http"
url = "https://mcp.example.com/mcp"
auth = "oauth"
# client_id = "cortana-desktop"
# redirect_uri = "http://127.0.0.1:8765/callback"
```

| `[mcp]` field | Default | Meaning |
| --- | --- | --- |
| `servers` | Empty table | Servers keyed by name. The app loads the enabled ones in name order. |
| `call_timeout_seconds` | `300` | Positive whole seconds. This is the fixed deadline after connecting for a tool call, resource read, resource listing across all pages, or prompt fetch. Progress does not extend it. |
| `idle_minutes` | `10` | Nonnegative whole minutes without an active request before a connection is eligible to close. `0` keeps it open. |
| `max_result_chars` | `20000` | Positive character budget for tool results, resource reads, and rendered prompts. |
| `max_mounted` | `16` | Positive cap on distinct mounted tools per topic. Set a server's `mount = false` to turn off its mounts. |
| `max_images` | `3` | Nonnegative whole number of recent MCP tool-result images to attach per model request. Set `0` to disable saving and attaching images for text-only models. |

| `[mcp.servers.<name>]` field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Set `false` to skip the server. Only TOML keys, types, and enum values are checked for disabled entries. |
| `type` | `"stdio"` | Use `"http"` or `"streamable-http"` for Streamable HTTP. A `url` requires an explicit type. |
| `command` | Required for stdio | Executable on PATH or a path to it. An absolute path can help when the service starts with a limited PATH. |
| `args`, `env`, `cwd` | Empty list, empty table, Cortana's working directory | Stdio command arguments, environment overrides, and working directory. The process inherits Cortana's environment before applying `env`. |
| `url` | Required for HTTP | MCP endpoint with an `http` or `https` URL. |
| `headers` | Empty table | Custom headers on MCP requests, such as a bearer token. |
| `auth` | Unset | Set `"oauth"` on an HTTP server to log in and refresh the stored tokens automatically. |
| `client_id`, `redirect_uri` | Unset | OAuth only. Use a registered client ID or callback URL. With either field omitted, Cortana registers a client at each login or uses a random loopback port, respectively. |
| `description` | Unset | The owner's one-line description in the server catalog. Blank descriptions are omitted. |
| `include`, `exclude` | Empty lists | Globs of original tool names to keep or block. An empty `include` keeps all tools that `exclude` permits. |
| `max_tools` | `100` | Positive count of visible tools kept after filtering, in original name order. |
| `ask`, `allow` | Empty lists | Approval globs on original tool names or on `resource:<URI>` for reads. `ask` takes precedence. |
| `approval`, `trust_read_only` | `"ask"`, `true` | Fallback policy (also accepts `"allow"`) and whether the trusted read-only rule applies. |
| `sites` | `false` | Enable built-in Playwright filtering and approval defaults, topic and saved site approvals, and automatic cleanup of tabs opened by Cortana. |
| `resources`, `prompts` | `true`, `true` | Turn off either server capability with `false`. |
| `always_load` | Empty list | Globs on visible original tool names to register at startup. For a server without a matching cache, Cortana attempts a startup connection to discover these tools. |
| `mount` | `false` | Enable topic mounts for tools that the server answers through `mcp_call`. |
| `startup_timeout_seconds` | `30` | Positive whole seconds for startup or connection, protocol negotiation, and catalog listing. Also applies to catalog refreshes on an open connection. |
| `call_timeout_seconds`, `idle_minutes` | Inherit `[mcp]` | Per-server overrides with the same units and limits. |

Globs match the entire name, case-sensitively. `*` matches zero or more characters, `?` matches one, and other characters are literal. Use `exclude` to block a tool and `ask` to keep it available with approval.

For a Claude `mcpServers` entry, copy the matching transport fields into a server table and write JSON objects such as `env` and `headers` as TOML inline tables. Use Cortana's field names and units, such as `always_load` and `call_timeout_seconds`.

### Background browsing with a saved login

For tasks that need a signed-in session, [configure the shared background browser](../../tools/browser-mcp/chrome/README.md). On Windows you can use a separate sign-in profile, request new inactive tabs, or share one specific Chrome tab with later tasks on the same origin. The selection has no timer. Read-only sharing preserves the current page. For a live chat, choose **直接操作原页 · 不刷新** to keep the document, draft and existing WebSocket. Each click or edit requires separate confirmation. This approval covers the UI action, while the site continues to manage its own network traffic. Choose **受保护刷新后操作** for network-level write controls. Closing a task handle leaves the tab open. Revoke access in the extension, close the tab or leave the site to stop sharing. In protected mode, third-party scripts use the browser approval policy and each Fetch or XHR write needs a separate decision.

Subagents default to isolated browsing. A child requesting `browser_mode = "shared"` now requires a site-enabled `--shared-background` server. A legacy `--extension` server remains available to the main conversation. Add a separate server for shared subagents.

### Your running Edge

Cortana can drive the Edge you already use, with your profile and signed-in sessions, through the [Playwright Extension](https://chromewebstore.google.com/detail/playwright-extension/mmlmfjhmonkocbjadbfplnigmagldckm). Edge needs no launch flags or restart. Install the extension, click its toolbar icon, and copy the `PLAYWRIGHT_MCP_EXTENSION_TOKEN` value it shows so that connections skip its approval page. Cortana works only in the tabs of its `Cortana` tab group, including tabs you drag into the group.

```toml
[mcp.servers.edge]
command = "npx"
args = ["-y", "@playwright/mcp@0.0.87", "--extension", "--browser", "msedge", "--background", "--session-name", "Cortana", "--resume-session", "--executable-path", "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"]
env = { PLAYWRIGHT_MCP_EXTENSION_TOKEN = "${EDGE_EXTENSION_TOKEN}" }
description = "My running Edge and its signed-in sessions"
sites = true
mount = true
```

With `sites = true` and `--extension`, supplying the browser executable through `--executable-path` or `PLAYWRIGHT_MCP_EXECUTABLE_PATH` opens the Cortana tab group in a separate window using `--new-window`. When the last tab closes, Cortana disconnects the empty extension session so the next session also opens in a separate window.

With `sites = true`, 「允许」 authorizes routine browsing and interaction for the current context or background task. 「始终允许此网站」 saves that access across contexts and restarts. Both cover the site and its subdomains at the same port. Ordinary link clicks, read-only page scripts, and searches proceed under either grant. For each consequential action, Cortana checks your current instructions, the page and the proposed change. If you ask Cortana to give a colleague read access to a project, entering their work email, choosing the viewer role and submitting that change can proceed without another prompt. Asking to inspect access or prepare a draft gives no permission to submit.

Cortana asks for one-time confirmation if the account or scope is unclear, the action adds a side effect such as a paid seat, or the review is incomplete. Passwords, verification codes, payment details, identity documents and secrets still require confirmation. The card gives a short reason and offers 「允许」 and 「拒绝」. If the current page changes during review or while approval is pending, Cortana asks you to retry on the intended page.

The built-in policy hides `browser_run_code_unsafe` and `browser_close`, asks on every `browser_file_upload` and `browser_drop`, and allows observation and viewport tools. Routine `browser_tabs` actions include listing tabs, opening a blank tab, and closing a tab opened for the current topic or task. When browser tools declare `tabId`, Cortana operates separate tabs in parallel without changing focus. Explicit `focus` requires approval by default. Legacy servers still use `select` by index and serialize page operations. Opening a tab at a URL uses that URL's site. Closing other tabs requires approval under the default policy. Saved approvals for individual tools only apply when `sites` is off.

Use `exclude` to hide additional tools, `ask` to require confirmation every time, and `allow` to explicitly permit a tool. Filtering runs first, then `ask`, then `allow`.

When asked to open a URL, Cortana reuses an already-open tab at the same address if it belongs to the current topic or task or has no run owner. It reuses a lone startup blank tab for a blank-tab request. When `browser_navigate` is visible and outside the `ask` rules, Cortana can navigate the lone startup blank or reuse the task’s own tab on the same site.

Cortana uses `browser_tabs` to close individual tabs and automatically closes tabs a run opened when it finishes. Tabs you drag into the group and tabs tracked for other concurrent runs stay open. A pending approval keeps the run's tabs open until the follow-up can finish.

`--background` keeps Edge from taking focus, and `--resume-session` reattaches to an existing free `Cortana` tab group on reconnect instead of leaving an orphaned group behind. The executable path lets Playwright hand the connection to the running Edge directly. macOS can block Playwright's fallback extension lookup in Edge's profile folder.

### Your Mac desktop (Computer Use)

Peekaboo (`openclaw/Peekaboo`) exposes screenshots, UI inspection, and desktop actions over stdio on macOS 15 or later. Install it with `brew install openclaw/tap/peekaboo`, or use Node.js 22 or later to start it with `npx -y @steipete/peekaboo mcp`. In macOS System Settings, grant Screen Recording and Accessibility to the host that runs Peekaboo. Check the host and its permissions with `peekaboo permissions status`. Some input tools also require Event Synthesizing. [Peekaboo](https://github.com/openclaw/Peekaboo) · [MCP setup](https://github.com/openclaw/Peekaboo/blob/main/docs/MCP.md) · [macOS permissions](https://github.com/openclaw/Peekaboo/blob/main/docs/permissions.md)

```toml
[mcp.servers.mac]
command = "/opt/homebrew/bin/peekaboo"
args = ["mcp"]
description = "Observe and control apps and windows on my Mac"
allow = ["image", "see", "inspect_ui", "permissions", "sleep"]
ask = ["type", "press", "paste", "set_value", "clipboard", "action"]
mount = true
```

Use the path from `command -v peekaboo` if your Homebrew prefix differs. For npm, set `command = "npx"` and `args = ["-y", "@steipete/peekaboo", "mcp"]`. The `allow` list approves the listed observation and wait tools. The `ask` list prompts each time for keyboard input, clipboard access, and custom actions. Clicks, scrolling, dragging, and changes to apps, windows, or menus use the default `ask` policy.

`see` returns an inline screenshot. For a screenshot alone, use `image` with `format = "data"`. A vision-capable model can also see images returned by Edge's `browser_take_screenshot`. For a text-only model, set `max_images = 0` under `[mcp]` to keep the image placeholders. [Peekaboo MCP tools](https://github.com/openclaw/Peekaboo/blob/main/docs/MCP.md#observation-targets) · [Playwright MCP](https://github.com/microsoft/playwright-mcp)

### Environment expansion

On enabled servers, Cortana expands `command`, each `args` item, `env` values, `cwd`, `url`, `headers` values, and `redirect_uri` from its own process environment. Table keys and fields such as `client_id` stay literal.

- `${VAR}` uses the value, including an empty string. An unset variable is an error.
- `${VAR:-default}` uses the literal default when the variable is unset or empty.
- `$$` inserts a literal `$`, so `$${VAR}` yields `${VAR}`. A single `$` outside an expansion is literal. Variable names use ASCII letters, digits, or underscores. Expansion scans the input once. Values and defaults are inserted verbatim.

### Validation

The app rejects unknown keys, including in disabled server tables. Enabled server names use 1–32 ASCII letters, digits, `_`, or `-`, with no `__` or final `_`. Durations must fit the platform's deadline range. For HTTP, `command`, `cwd`, and nonempty `args` or `env` are errors. Use the HTTP fields only with an HTTP transport. For a legacy SSE server, the transport error suggests a stdio bridge through `mcp-remote`. WebSocket is unsupported.

HTTP endpoints must use a valid URL, and configured headers must have valid names and values. `Accept`, `Mcp-Session-Id`, and `Last-Event-ID` are reserved by the transport. With `auth = "oauth"`, Cortana provides `Authorization`. Set `client_id` or `redirect_uri` only with OAuth, and supply a nonblank value. A configured callback must be a valid URL. MCP HTTP endpoints use the proxy rules above and reject redirects.

Representative diagnostics follow. Expansion errors identify the field and report the character position for syntax errors.

```text
mcp.max_mounted must be greater than zero
mcp.max_result_chars must be greater than zero
mcp.call_timeout_seconds must be a positive number of seconds within range
mcp.idle_minutes must be a nonnegative number of whole minutes within range
MCP server 'local': max_tools: must be greater than zero
MCP server 'local': startup_timeout_seconds: must be a positive number of seconds within range
MCP server 'local': command: must be set for the stdio transport
MCP server 'local': args[1]: variable MISSING is not set
MCP server 'local': env.B: unterminated ${ at character 1
MCP server 'home' sets url without type. type is required when url is set.
MCP server 'home': url: must be set for the http transport
MCP server 'home': url: must be http or https, not ftp
MCP server 'home': auth: must be "oauth" when set
MCP server 'home': client_id: only applies with auth = "oauth"
MCP server 'home': headers.Accept: is set by the MCP transport and cannot be configured
MCP server 'home': headers.Authorization: conflicts with auth = "oauth", which sends its own
```

## Data directory

`mcp-catalog.json` keeps the server directory and definitions. To force discovery again, stop Cortana and remove that cache. Saved approvals live in `mcp-approvals.json`, OAuth logins in `mcp-credentials.json`, and downloaded binary resources under `mcp-resources/`. The three JSON files use format version 1. An unsupported version or malformed JSON is treated as empty.

`mcp-images/` holds MCP tool-result images with owner-only permissions. On save, Cortana removes files older than 24 hours and keeps at most the 100 newest regular files. The transcript stores image metadata and text placeholders.

`file-images/` holds private copies from `file_read` with the same retention limits. The transcript stores a text placeholder and a `file_image` metadata event. The image bytes are attached only when building a model request.

`skills/` holds installed copies. `skills.json` contains versioned installation records, review outcomes, activation state, and content digests. Manage these records through the owner commands.

## MCP commands

These commands work in all three conversation channels.

| Command | What it does |
| --- | --- |
| `/mcp` | Show enabled servers, discovery and login status, the tools loaded for the conversation, and saved approvals. The command works from saved and local state. |
| `/mcp login <server>` | Start the OAuth login described below. |
| `/mcp revoke <key>` | Remove one saved tool, resource, or site approval. Use the key shown by `/mcp`, such as `github__add_issue_comment`, `notes@notes://weekly/{week}`, or `edge/x.com`. Other approval rules still apply. |
| `/mcp revoke --all` | Remove all saved approvals. |
| `/mcp prompts [server]` | List server prompts and arguments, with `*` marking required arguments. Discovery may connect to servers. |
| `/mcp prompt <server> <name> [key=value …]` | Run a server prompt as your own input. Supply the server and prompt names as listed. |

Without MCP configuration, all forms of `/mcp` display setup instructions. With an empty configuration, `/mcp` displays `MCP 服务器：未配置`. Malformed commands display usage when MCP is enabled.

For prompt arguments, use `key=value` or double-quote values with spaces in `key="two words"`. Inside the quotes, `\"`, `\\`, and `\n` insert a quote, backslash, or newline. Other backslash sequences stay literal. End a quoted value with whitespace or the end of the command. `key=` supplies an empty value. Unknown keys, duplicate keys, and words without an assignment report the accepted arguments. Cortana asks for each required argument you leave out. In Telegram or the desktop app, reply to the prompt or use 取消. In the terminal, enter one line, with an empty or whitespace-only line to cancel.

### OAuth login

Run `cortana [--config PATH] mcp-login <server>` on the machine that runs Cortana, then open the printed link. With the default callback, Cortana listens at `http://127.0.0.1:<random port>/callback`. For a configured `redirect_uri`, automatic completion is available when Cortana can bind its non-default port on a loopback HTTP address. When the browser can reach the listener, authorization completes automatically. Otherwise, paste the full address the browser ends at, even if the page fails to load.

Away from that terminal, start the login with `/mcp login <server>` and reply with the full address after authorizing if the browser cannot complete it automatically. Links expire after 10 minutes. A retryable error lets you paste the address again. An expired or rejected login needs a new link. Use the chat command if the server name begins with `-`.

Set `client_id` if the authorization server needs a pre-registered client and `redirect_uri` if it needs a specific callback. Login requires an enabled HTTP server with `auth = "oauth"`. If `/mcp` reports refused credentials for a header-authenticated server, update the credential configured under `headers`. OAuth tokens are stored with mode 0600, and their parent directory uses mode 0700.
