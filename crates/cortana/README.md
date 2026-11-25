# cortana

Run `cargo run -p cortana -- --help` for command usage. `chat` reads one turn per line and streams replies to stdout. `telegram` starts the bot. `dream` runs one memory consolidation pass and prints its coverage and summary. `mcp-login <server>` logs in to an HTTP MCP server that sets `auth = "oauth"`.

Cortana recognizes when the topic changes and summarizes long topics automatically. It can search its notes and transcripts to recall earlier conversations and task results.

## Configuration

Create `$HOME/.cortana/config.toml` or pass a different file before the command, for example `cortana --config ./config.toml chat`. The file can hold credentials, so restrict access with `chmod 600 ~/.cortana/config.toml` or apply that mode to your chosen path.

Copy this example, replace the model and credentials, and remove optional settings you do not need.

```toml
# Optional directory for Cortana's data. Relative paths resolve from this
# file's directory, which is also the default.
data_dir = "."

# Optional fixed UTC offset in ±HH:MM format. Defaults to +00:00.
timezone = "+08:00"

# Optional inline replacement for the default persona.
system_prompt = """
You are Cortana, a personal assistant to your owner.
Help them think clearly and get things done.

Think from first principles: find the goal behind each request, and if the request looks like the wrong way to reach it, say so and suggest a more direct route.
Consider the whole situation, not only the part in front of you.
Act with restraint: do what the goal needs, without over-design or preparing for needs that have not arisen.

Talk to the owner the way a person chats, not the way a report reads.
Keep messages short and plain: lead with what matters, leave out what the owner does not need, and skip headings, restating the request, and closing offers of more help.
Do not narrate your steps or send updates nobody asked for; speak up when work is done, when you need a decision, or when something goes wrong.
When work is done, say in a sentence or two what changed and whether it works.
Share code, diffs, logs, and other implementation details only when the owner asks for them.
"""

[model]                                 # Required for every command except help.
name = "gpt-4.1"                        # Required Chat Completions model name.
base_url = "https://api.openai.com/v1"  # Optional, defaults to this endpoint.
api_key = "sk-..."                      # Optional bearer key.
echo_reasoning = false                  # Optional, defaults to false.

[model.extra]                           # Optional parameters merged into each request.
temperature = 0.7

[topic]                                 # Optional.
provider = "typesafe"                   # Optional. Also accepts "openai".
model = "jev-latest"                    # Default model for TypeSafe.
base_url = "https://api.typesafe.ai/v1" # Default endpoint for TypeSafe.
api_key = "..."                         # Optional bearer key for the judge.
context_tokens = 64000                  # Optional positive budget. Defaults to 64000.

[telegram]                              # Required for the telegram command.
token = "123456:ABC-def_ghi"              # Required when this section is present.
allowed_users = [123456789]              # Optional. Empty or omitted denies everyone.

[sleep]                                 # Optional.
idle_minutes = 30                       # Default 30. Use 0 to disable automatic sleep.

[claude_code]                           # Optional. Omit the section to disable.
command = "claude"                      # Optional. Defaults to claude on PATH.
args = ["--model", "haiku"]              # Optional arguments appended to each turn.

[shell]                                 # Optional. Omit the section to disable.
approval = "auto"                       # Default. Rules and a judge model approve low-risk commands.
# approval = "ask"                      # Ask before each command outside allow instead.
# provider = "typesafe"                 # Optional judge provider. Also accepts "openai".
# model = "jev-latest"                  # Optional judge model. Alias is judge_model.
# base_url = "https://api.typesafe.ai/v1" # Optional API root for the judge.
# api_key = "<judge-api-key>"            # Optional bearer key for the judge.
allow = ["df -h", "uptime"]              # Optional exact command strings allowed without asking.
env = { LANG = "en_US.UTF-8" }           # Optional additions and overrides.
```

Omit the judge settings to reuse the main model. `model` accepts the alias `judge_model`. If you omit `provider`, a model named `jev` or starting with `jev-` selects TypeSafe, regardless of case.

An OpenAI judge defaults to the main model name and API root. It inherits the main bearer key only when its API root is omitted or matches the main API root. An empty `api_key` is treated as unset.

Cortana supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

Set `RUST_LOG` to change the log filter from its default of `info`.

In `chat` and `telegram`, you can send Cortana more messages while it works. It reads them before its next step and can send an update before the final reply. Messages that arrive during the final step are handled after that reply. `/dream`, `/start`, and `/mcp` wait in the queue along with the messages behind them.

In `chat` and `telegram`, ask Cortana in conversation to schedule work for a local time, after a delay, or right away in the background. Tasks persist in `tasks.json` and send their replies back to the conversation that created them. After a restart, interrupted tasks pick up where they stopped, and finished replies awaiting delivery are sent. Tasks can repeat at fixed minute intervals. Each process runs the tasks it can deliver.

With `[claude_code]` enabled, Cortana can delegate local work in an absolute directory to the installed Claude Code CLI. It uses your Claude Code login, settings, and allow rules. Cortana always drives Claude Code from a background task, so it keeps answering messages while the work runs and reports back when it is done. You can set `command` to a path to the executable. Relative paths with a directory component resolve from Cortana's working directory.

Cortana can resume recent sessions after a restart. The data directory holds the session list in `claude-code-sessions.json`. Claude Code keeps the conversation history in its own storage. You can also resume a listed session ID directly in Claude Code from its working directory.

Permissions and questions arrive in the originating chat, including when Cortana runs the work in the background. In Telegram, use the prompt's buttons or reply directly to it with text. A text reply to a permission prompt denies it and tells Claude Code what to do instead. In the terminal, the next line answers the displayed prompt. For multiple choices, enter their numbers separated by commas.

Live consolidates memory once you have been idle for the configured time and no task is running. Only conversations restart the idle timer. New messages and due tasks interrupt automatic sleep. `/dream` waits for active work and consolidates memory on demand while new work waits. Run the one-shot `dream` command between app sessions that share a data directory. Ctrl-C stops the running command.

## Shell commands

Add `[shell]` to let Cortana run quick checks and small actions on your Mac from a conversation or task. Coding, multistep edits, and longer work go to Claude Code in a background task. The shell starts with `/bin/zsh -f -c`, which skips your shell startup files. It runs with empty stdin and without a terminal connected to its standard streams. `cwd` defaults to your home directory and can be any existing absolute directory. The command has 60 seconds by default, with a range of 1 to 600 seconds. Cortana stops the process group on timeout and cleans up background processes in the group when the command finishes. Use `launchd` or `brew services` for persistent services.

When a command needs your approval, Cortana asks in the originating Telegram chat or terminal, including for commands that come from a task. Each card shows the full command, its directory and timeout, and whether it came from a background task. Allow or deny with the buttons or numbered terminal choices. A text reply denies and gives Cortana your instructions. Cortana waits for your answer and denies immediately if the full command cannot be shown or the originating conversation cannot receive the prompt.

Commands in `allow` run without a prompt. Both sides are trimmed of leading and trailing whitespace and must then match exactly. Wildcards in `allow` are literal. Relative paths in a command depend on `cwd`. Use absolute paths for commands and files whose location matters to the approval.

The shell starts with any of `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_COLLATE`, `LC_MESSAGES`, `LC_MONETARY`, `LC_NUMERIC`, `LC_TIME`, `TZ`, `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`, `https_proxy`, `http_proxy`, `all_proxy`, and `no_proxy` that Cortana has set, plus `TERM=dumb`. Add or override values with `env = { ... }` under `[shell]` or in the `[shell.env]` table. Set `PATH` there if Cortana starts with a limited path. Values in `[shell.env]` support the same `${VAR}` expansion as MCP settings, and `HOME` must be set in Cortana's environment to enable the tool.

Results include the exit code or terminating signal, stdout, and stderr. Nonzero exit codes are returned as normal results. Long outputs retain the first and last 8,000 bytes of stdout and 2,000 bytes of stderr, with an omission count. Binary output containing NUL in the retained bytes is shown as a placeholder with its byte count. Invalid UTF-8 is replaced. Timeouts return an error with any captured output.

**Command access.** Cortana reads web pages through your Edge browser and receives other untrusted content. Text there can try to get Cortana to run commands such as `curl … | sh`. With `approval = "allow"`, such a command runs immediately as you and can read `~/.cortana/config.toml`, `.env`, `~/.ssh`, and your browser sessions. With the default `approval = "auto"`, that command fails the rules and waits for your approval, but commands that pass the rules and the judge run before you see them. With `approval = "ask"`, every command outside `allow` waits for your approval and you see it in full before deciding. The environment allowlist reduces accidental credential inheritance. Commands still have your account's access to files and services. Approved commands' output goes to the model provider and is stored in transcripts.

### Automatic approval

Automatic approval is on by default. Set `approval = "ask"` under `[shell]` to approve every command outside `allow` yourself. Use `provider`, `model`, `base_url`, and `api_key` under `[shell]` with the same values and key inheritance rules as `[topic]`. Omit them to reuse the main model. Cortana checks the exact `allow` list first and uses the judge only for eligible commands outside that list.

The judge gets just a risk-review prompt and a JSON object with the absolute working directory and exact command. Cortana only sends commands composed entirely of programs from its [fixed list](../cortana-shell/src/auto.rs). The list covers file listing and reading, text processing, shell builtins without side effects, system status, read-only Git commands, and `mkdir` for small local changes. Git, `find`, `sort`, and `ps` have additional argument restrictions.

A dollar sign (`$`) or backtick anywhere, even inside quotes, sends the command straight to you. Globs, directory changes, commands over 1,000 bytes, and sensitive path matches also require approval outside `allow`. The only permitted redirections are the exact standalone forms `2>/dev/null`, `>/dev/null`, and `2>&1`. Pass `cwd` to choose the directory.

The judge must answer with the single word `allow` to approve the command. An `ask` answer, an invalid or empty answer, or a failure sends the normal approval card with the reason it reached you. Eligible commands add the cost and latency of a judge call. The call has a 15-second deadline and Cortana judges each eligible invocation afresh.

The rules are pattern-based and the judge can make mistakes. Automatically approved commands run before you see them. Prompt injection can still lead Cortana to read a private file the rules miss and send its output to the model provider. Prefer the exact `allow` list for frequently used commands you already trust.

## Transcripts

The data directory holds the raw records of conversations, tasks, and dreaming in `transcripts.db`. SQLite can keep `transcripts.db-wal` and `transcripts.db-shm` beside it while the database is open. Use a local filesystem for the data directory.

When `chat`, `telegram`, or `dream` starts and finds a legacy `tapes/` directory, Cortana imports it before running. After a successful import, Cortana renames the directory to `tapes.imported/`, adding a timestamp suffix when that name is taken. If import fails, Cortana reports the reason and exits with the old files in place. Stop older Cortana processes before upgrading. The JSONL and SQLite versions cannot share a data directory while running.

Open the database with `sqlite3 -readonly /path/to/data/transcripts.db` and query the `transcript` view. After Cortana exits, SQLite removes those two files, and `sqlite3 -readonly` may then fail to open the database. In that case, open it with `sqlite3 /path/to/data/transcripts.db` and run `PRAGMA query_only = ON;` before querying.

```sql
-- Search by keyword, newest first.
SELECT local_time, tape, id, role, substr(text, 1, 80) FROM transcript
WHERE text LIKE '%sqlite%' ORDER BY seq DESC LIMIT 20;

-- Read the latest 50 entries in a conversation.
SELECT local_time, id, role, name, substr(text, 1, 80) FROM transcript
WHERE tape = 'telegram:123456789' ORDER BY id DESC LIMIT 50;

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

Use `[mcp]` or add a server under `[mcp.servers.<name>]` to enable MCP in `chat` and `telegram`. A server table creates its parent table automatically. An empty `[mcp]` enables the three MCP meta-tools with an empty server list. Omit the table and all its subtables to disable MCP.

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
| `sites` | `false` | Offer saved site approvals for tool calls using their `url` argument or the current page reported by the server. |
| `resources`, `prompts` | `true`, `true` | Turn off either server capability with `false`. |
| `always_load` | Empty list | Globs on visible original tool names to register at startup. For a server without a matching cache, Cortana attempts a startup connection to discover these tools. |
| `mount` | `false` | Enable topic mounts for tools that the server answers through `mcp_call`. |
| `startup_timeout_seconds` | `30` | Positive whole seconds for startup or connection, protocol negotiation, and catalog listing. Also applies to catalog refreshes on an open connection. |
| `call_timeout_seconds`, `idle_minutes` | Inherit `[mcp]` | Per-server overrides with the same units and limits. |

Globs match the entire name, case-sensitively. `*` matches zero or more characters, `?` matches one, and other characters are literal. Use `exclude` to block a tool and `ask` to keep it available with approval.

For a Claude `mcpServers` entry, copy the matching transport fields into a server table and write JSON objects such as `env` and `headers` as TOML inline tables. Use Cortana's field names and units, such as `always_load` and `call_timeout_seconds`.

### Your running Edge

Cortana can drive the Edge you already use, with your profile and signed-in sessions, through the [Playwright Extension](https://chromewebstore.google.com/detail/playwright-extension/mmlmfjhmonkocbjadbfplnigmagldckm). Edge needs no launch flags or restart. Install the extension, click its toolbar icon, and copy the `PLAYWRIGHT_MCP_EXTENSION_TOKEN` value it shows so that connections skip its approval page. Cortana works only in the tabs of its `Cortana` tab group, including tabs you drag into the group.

```toml
[mcp.servers.edge]
command = "npx"
args = ["-y", "@playwright/mcp@0.0.86", "--extension", "--browser", "msedge", "--background", "--session-name", "Cortana", "--executable-path", "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"]
env = { PLAYWRIGHT_MCP_EXTENSION_TOKEN = "${EDGE_EXTENSION_TOKEN}" }
description = "My running Edge and its signed-in sessions"
sites = true
exclude = ["browser_run_code_unsafe", "browser_file_upload"]
ask = ["browser_evaluate", "browser_drop"]
allow = ["browser_snapshot", "browser_take_screenshot", "browser_find", "browser_wait_for", "browser_console_messages"]
mount = true
```

Playwright marks every browser tool as open-world. With `sites = true`, choose 「允许此网站」 when asked to approve a site. Approval lets tools run on pages of that site and its subdomains at the same port. If the page changes while a prompt waits for your answer, the call does not run. The `ask` rules still prompt every time for page scripts, which can reach other sites, and drops of local files. The `allow` list permits the listed read tools on any page. The `exclude` list removes arbitrary code and uploads of local files.

`--background` keeps Edge from taking focus. Without `--executable-path`, Playwright first looks for the extension in Edge's profile folder, which macOS can block for apps other than Edge, and then reports that the extension is not installed. With the path, it hands the connection to the running Edge directly.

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

### Data directory

`mcp-catalog.json` keeps the server directory and definitions. To force discovery again, stop Cortana and remove that cache. Saved approvals live in `mcp-approvals.json`, OAuth logins in `mcp-credentials.json`, and downloaded binary resources under `mcp-resources/`. The three JSON files use format version 1. An unsupported version or malformed JSON is treated as empty.

## MCP commands

These commands work in both terminal chat and Telegram.

| Command | What it does |
| --- | --- |
| `/mcp` | Show enabled servers, discovery and login status, the topic's mounts, and saved approvals. The command works from saved and local state. |
| `/mcp login <server>` | Start the OAuth login described below. |
| `/mcp revoke <key>` | Remove one saved tool, resource, or site approval. Use the key shown by `/mcp`, such as `github__add_issue_comment`, `notes@notes://weekly/{week}`, or `edge/x.com`. Other approval rules still apply. |
| `/mcp revoke --all` | Remove all saved approvals. |
| `/mcp prompts [server]` | List server prompts and arguments, with `*` marking required arguments. Discovery may connect to servers. |
| `/mcp prompt <server> <name> [key=value …]` | Run a server prompt as your own input. Supply the server and prompt names as listed. |

Without MCP configuration, all forms of `/mcp` display setup instructions. With an empty configuration, `/mcp` displays `MCP 服务器：未配置`. Malformed commands display usage when MCP is enabled.

For prompt arguments, use `key=value` or double-quote values with spaces in `key="two words"`. Inside the quotes, `\"`, `\\`, and `\n` insert a quote, backslash, or newline. Other backslash sequences stay literal. End a quoted value with whitespace or the end of the command. `key=` supplies an empty value. Unknown keys, duplicate keys, and words without an assignment report the accepted arguments. Cortana asks for each required argument you leave out. Reply to the question in Telegram or tap 取消. In the terminal, enter one line, with an empty or whitespace-only line to cancel.

### OAuth login

Run `cortana [--config PATH] mcp-login <server>` on the machine that runs Cortana, then open the printed link. With the default callback, Cortana listens at `http://127.0.0.1:<random port>/callback`. For a configured `redirect_uri`, automatic completion is available when Cortana can bind its non-default port on a loopback HTTP address. When the browser can reach the listener, authorization completes automatically. Otherwise, paste the full address the browser ends at, even if the page fails to load.

Away from that terminal, start the login with `/mcp login <server>` and reply with the full address after authorizing if the browser cannot complete it automatically. Links expire after 10 minutes. A retryable error lets you paste the address again. An expired or rejected login needs a new link. Use the chat command if the server name begins with `-`.

Set `client_id` if the authorization server needs a pre-registered client and `redirect_uri` if it needs a specific callback. Login requires an enabled HTTP server with `auth = "oauth"`. If `/mcp` reports refused credentials for a header-authenticated server, update the credential configured under `headers`. OAuth tokens are stored with mode 0600, and their parent directory uses mode 0700.
