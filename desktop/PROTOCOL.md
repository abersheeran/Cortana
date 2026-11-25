# Desktop protocol

`cortana [--config PATH] desktop` runs one desktop conversation for the Electron app in this directory. The app starts it as a child process and talks to it over stdio.

- Every line on stdin and stdout is one JSON object in UTF-8. Lines never contain raw newlines. Nothing else is written to stdout.
- Logs go to stderr. They never contain API keys, tokens, or other credentials.
- The process exits when stdin closes, on SIGTERM, or on Ctrl-C. It stops the task scheduler and MCP servers before exiting.
- The conversation uses the tape `desktop`. It shares the config file and data directory with the `chat` and `telegram` commands. It never polls Telegram, so it can run beside a running bot.
- Only one `desktop` process can use a data directory at a time. A second one emits `fatal` and exits with a nonzero code.

Times are milliseconds since the Unix epoch. The app shows them in the owner's fixed offset from `ready.timezone`.

## Messages

The app sends requests. Each `id` is a positive integer that the app does not reuse.

```json
{"id": 7, "method": "send", "params": {"message_id": "m-1700000000000-1", "text": "hello"}}
```

The backend answers each request exactly once, possibly out of order. A request that takes minutes, such as `sleep`, does not block others.

```json
{"id": 7, "result": {}}
{"id": 8, "error": "Unknown method: foo"}
```

The backend also emits events. Events have no `id`.

```json
{"event": "text", "turn": "m-1700000000000-1", "delta": "Hi"}
```

The app ignores unknown event names and unknown fields, so the backend can add them later. Invalid JSON, unknown methods, and invalid params get an `error` response. A request line with no usable `id` is logged to stderr and dropped.

## Startup

After the backend loads the config and builds the app, it emits `ready` once.

```json
{"event": "ready", "protocol": 1, "version": "0.1.0",
 "config_path": "/Users/owner/.cortana/config.toml",
 "data_dir": "/Users/owner/.cortana",
 "timezone": "+08:00",
 "model": "gpt-4.1",
 "tape": "desktop",
 "features": {"claude_code": true, "shell": "auto", "mcp": true, "telegram": true, "sleep_idle_minutes": 30}}
```

- `model` is the main model name only. No base URL, key, or header appears in any message.
- `features.shell` is `"auto"`, `"ask"`, `"allow"`, or `null` when `[shell]` is absent.
- `features.telegram` says whether `[telegram]` is configured. The desktop process does not run the bot.
- `features.sleep_idle_minutes` is `0` when automatic sleep is off.

When startup fails, the backend emits `{"event": "fatal", "error": "..."}`, writes the same error to stderr, and exits with a nonzero code. The error follows the CLI's wording for config errors, which never quotes credentials.

## Conversation

### `send`

Params: `message_id` (a string the app chooses, unique for the process) and `text`. Result: `{}`. Blank text is an error.

Messages queue in arrival order. When no turn is running, the backend starts a turn for the first queued message. While a turn runs, at the start of each step the backend takes queued messages as interjections, exactly as Telegram and the terminal do. Commands (`/dream`, `/mcp …`, and any other app command) and OAuth callback addresses are never taken as interjections. They wait for their own turn, along with the messages behind them.

Slash commands go through the same path as in the terminal. For example, `/mcp login linear` replies with a login link and `/mcp prompt notes standup team=core` runs the rendered prompt as the owner's input.

### Turn events

| Event | Fields | Meaning |
| --- | --- | --- |
| `turn_started` | `turn` | The queued message `turn` started a turn. `turn` is its `message_id`. |
| `interjected` | `turn`, `message_id` | The queued message `message_id` was read into the running turn. |
| `text` | `turn`, `delta` | Visible text from the model. |
| `reasoning` | `turn`, `delta` | Model reasoning. |
| `tool_started` | `turn`, `call_id`, `name`, `arguments` | A tool call. `arguments` is the compact JSON text, cut to 500 characters with `…`. |
| `tool_finished` | `turn`, `call_id`, `name`, `is_error`, `output` | Its result. `output` is cut to 500 characters with `…`. |
| `turn_finished` | `turn`, `text`, `error`, `cancelled` | The turn ended. `text` is the final reply or command reply, or `null`. `error` is a message or `null`. `cancelled` is `true` after `stop`. |

### `stop`

Params: none. Result: `{"stopped": true}` when a turn was running, else `{"stopped": false}`. The running turn is cancelled as the kernel defines cancellation, and its `turn_finished` has `cancelled: true`. Queued messages stay queued and run next.

### `message` event

Messages that reach the owner outside a turn's final reply.

```json
{"event": "message", "kind": "reply", "turn": "m-1", "text": "Still checking…", "at": 1700000000000}
```

- `reply`: the `reply` tool during a turn. It has `turn`.
- `task`: a task result delivered to this conversation. It may have `task` with the task ID.
- `notice`: an MCP notice for this conversation.

### `history`

Params: optional `before` (entry ID) and `limit` (default 50, maximum 200). Result: `{"items": [...], "more": bool}`. Items are in chronological order and end just before `before`, or at the latest entry. `more` says whether older items exist.

```json
{"id": 12, "at": 1700000000000, "role": "owner", "text": "hello"}
{"id": 15, "at": 1700000001000, "role": "cortana", "text": "Hi.", "tools": [{"name": "memory", "is_error": false}], "source": "reply"}
```

- `role` is `owner` or `cortana`. Only owner messages and Cortana's visible text appear. Tool messages, anchors, and events do not.
- An owner message read as an interjection appears without the app's interjection frame.
- `tools` lists the tool calls Cortana made before that text in the same run, in order. It is omitted when empty.
- `source` is `reply` for the `reply` tool, `task` for a delivered task result, and omitted for a normal reply.

## Owner prompts

Claude Code permissions and questions, shell and MCP approvals, and the arguments that `/mcp prompt` asks for appear as prompts when the run started in the desktop conversation, including from its background tasks. They work like Telegram's prompt messages: Telegram HTML, rows of buttons, and a free text reply. The owner can answer while a turn is running.

```json
{"event": "prompt", "prompt_id": "p-3", "html": "<b>Shell 命令请求</b>\n来源：后台任务\n…",
 "buttons": [[{"label": "允许", "data": "allow"}, {"label": "拒绝", "data": "deny"}]],
 "hint": "输入文字：拒绝，并告诉 Cortana 应该怎么做。"}
```

- `html` uses only Telegram's HTML subset: `b`, `strong`, `i`, `em`, `u`, `ins`, `s`, `strike`, `del`, `code`, `pre`, `a href`, `blockquote`, `tg-spoiler`, and `span class="tg-spoiler"`. Text is escaped. The app still sanitizes it and opens links in the browser.
- `buttons` can be empty. `hint` explains what a text reply does.
- `prompt_updated` has `prompt_id`, `html`, and `buttons`, for example after a multiple-choice toggle.
- `prompt_closed` has `prompt_id` and `html`. `html` is the final card with the outcome, or `null` when the asker gave up, for example after `stop` or a cancelled task. A closed prompt has no buttons and takes no answers.

### `answer`

Params: `prompt_id` and exactly one of `button` (a button's `data`) or `text`. Result: `{}`. Unknown or closed prompts are an error. An answer the asker does not accept, such as `submit` before any choice is selected, leaves the prompt open.

### `prompts`

Params: none. Result: `{"prompts": [...]}` with every open prompt in the same shape as the `prompt` event. The app uses it after a reload.

## State

### `activity` event and `state`

The backend emits `activity` whenever a field changes. `state` returns the same fields plus `turn`, the running turn's `message_id` or `null`.

```json
{"event": "activity", "busy": true, "queued": 1, "sleeping": false, "tasks_running": 0}
```

- `busy`: a turn is running.
- `queued`: messages waiting for their own turn.
- `sleeping`: this process is consolidating memory, automatically or after `/dream` or `sleep`.
- `tasks_running`: task runs in progress in this process.

### `status`

Params: none. Result: the `ready` fields without `event`.

### `sleep`

Params: none. Result: `{"summary": "..."}` after a manual sleep finishes, with the same text as `/dream`. It waits for active work first, like `/dream`.

## Tasks

### `tasks`

Params: none. Result: `{"tasks": [...]}` with every task in the shared task file, including tasks from Telegram and the terminal, sorted by next run.

```json
{"id": 4, "origin": "desktop", "prompt": "Check the backup", "start": "at", "every_minutes": null,
 "created": 1700000000000, "next": 1700003600000, "running": false, "cancellable": true}
```

- `start` is `now` (background), `at` (a local time), or `delay` (after some minutes).
- `running` says whether this process is running it now.
- `cancellable` is `true` only for tasks this process runs, which are the ones from the desktop conversation.

### `task_cancel`

Params: `id`. Result: `{"cancelled": bool}`. Cancelling a running task stops it. Tasks from other conversations are an error that says to ask Cortana there.

## Claude Code

### `claude_sessions`

Params: none. Result: `{"enabled": bool, "sessions": [...]}` with the most recently used first. With `[claude_code]` absent, `enabled` is `false` and `sessions` is empty.

```json
{"id": "8b0c…", "title": "Fix the flaky upload test", "cwd": "/Users/owner/src/app",
 "last_used": 1700000000000, "turns": 3, "context_tokens": 41000,
 "last_request": "…", "last_reply": "…", "running": false}
```

`context_tokens`, `last_request`, and `last_reply` can be `null`. The two texts are short summaries. `running` says whether a turn is in progress in this process.

## MCP

### `mcp_status`

Params: none. Result: `{"enabled": false}` without MCP. Otherwise:

```json
{"enabled": true, "configured": 1, "enabled_servers": 1,
 "servers": [{"name": "edge", "description": "My running Edge", "transport": "stdio", "state": "idle",
   "logged_in": null, "protocol": null, "tools": 18, "tools_total": 22, "dropped": 0, "prompts": 0,
   "has_resources": false, "always_loaded": 0, "cached_at": 1700000000000, "changed": false,
   "expired": false, "last_error": null, "denied": false, "retry_in_ms": null, "idle_ms": null}],
 "mounted": ["edge__browser_snapshot"], "approvals": ["github__add_issue_comment"], "sites": ["edge/x.com"]}
```

`mounted` is for the desktop conversation's current topic. `description` is the owner's one-line description or `null`.

### `mcp_revoke`

Params: `key` (a key from `approvals` or `sites`, or a resource key) or `all: true`. Result: `{"removed": [...]}`.

### `mcp_prompts`

Params: optional `server`. Result: `{"prompts": [{"server", "name", "title", "description", "arguments": [{"name", "description", "required"}]}]}`. Discovery may connect to servers. The app runs a prompt by sending `/mcp prompt <server> <name> key="value" …` with `send`, quoting values as the cortana README describes.

## Transcripts

These read the shared `transcripts.db` without writing.

### `tapes`

Params: none. Result: `{"tapes": [{"name", "entries", "first_at", "last_at"}]}` with the most recent activity first.

### `transcript_search`

Params: `query`, optional `tape`, optional `limit` (default 50, maximum 200). Result: `{"hits": [{"tape", "id", "at", "role", "name", "text"}]}`, newest first. An entry matches when it contains every whitespace-separated word, ignoring case. `text` is an excerpt of at most 300 characters around the first match.

### `transcript_read`

Params: `tape`, optional `from` (first entry ID, default the latest page), optional `limit` (default 50, maximum 200). Result:

```json
{"entries": [{"id": 3, "at": 1700000000000, "kind": "message", "role": "assistant", "name": null,
  "text": "…", "is_error": false}],
 "more_before": true, "more_after": false}
```

- `kind` is `message`, `anchor`, or `event`.
- `role` is `user`, `assistant`, or `tool` for messages, otherwise `null`.
- `name` is the tool name for tool calls and results, the anchor name, or the event name.
- `text` is the message text, or compact JSON for tool calls, anchor state, and event data, cut to 4,000 characters with `…`.
- Without `from`, the result is the latest `limit` entries.
