# Desktop protocol

`cortana [--config PATH] desktop` serves the Electron app's desktop conversation and hosts its enabled channels in the same process. The app starts it as a child process and talks to it over stdio.

- Every line on stdin and stdout is one JSON object in UTF-8. Lines never contain raw newlines. Nothing else is written to stdout.
- Logs go to stderr. They never contain API keys, tokens, or other credentials.
- The process exits when stdin closes, on SIGTERM, or on Ctrl-C. It removes channel routes, pauses their tasks, stops polling, closes pending approvals, and releases channel leases. Active Telegram message handlers have up to 10 seconds to finish. The backend also shuts down the scheduler and MCP connections within an approximately 12-second exit budget.
- The desktop conversation has its own topics and can run up to three topics at once. It shares the config file and data directory with `chat` and `telegram`. The backend holds the channel's lease while it polls Telegram.
- Only one `desktop` process can use a data directory at a time. A second one emits `fatal` and exits with a nonzero code.

Times are milliseconds since the Unix epoch. The app shows them in the owner's fixed offset from `ready.timezone`.

## Messages

The app sends requests. Each `id` is a positive integer that the app does not reuse.

```json
{"id": 7, "method": "send", "params": {"message_id": "m-1700000000000-1", "text": "hello", "topic": "auto"}}
```

The backend answers each request exactly once, possibly out of order. It handles `send`, `stop`, and `retopic` in receive order. Read requests and answers to prompts can proceed while these methods run.

```json
{"id": 7, "result": {}}
{"id": 8, "error": "Unknown method: foo"}
{"id": 9, "error": "配置文件已更改，请重新加载后再保存。", "code": "revision_conflict"}
```

The top-level `event` field identifies an event frame. The `id` on a `topic` event is a topic ID. Response frames use the request's `id` with `result` or `error`.

```json
{"event": "text", "turn": "m-1700000000000-1", "delta": "Hi"}
```

The app ignores unknown event names and unknown fields on event frames. Requests can omit `params` when the method accepts an empty object.

| Error | Meaning |
| --- | --- |
| `Invalid request: method must be a string` | An object with a usable ID had no string method. Invalid JSON and lines with no positive integer request ID are logged and dropped. |
| `Unknown method: …` | The requested method is unsupported. |
| `Invalid params: expected an object` | The supplied params value was not an object. |
| `Invalid params` | A required field was missing, a field had the wrong type, or an extra field was supplied. Some methods give more specific errors below. |
| `Desktop request interrupted` | The backend dropped the request during shutdown. |

Operation and storage failures also return an `error` string. Channel methods can additionally return the `code` values below.

## Startup

After the backend loads the config and builds the app, it emits `ready` once.

```json
{"event": "ready", "protocol": 3, "version": "0.1.0",
 "config_path": "/path/to/config.toml",
 "data_dir": "/path/to/data",
 "timezone": "+08:00",
 "model": "gpt-4.1",
 "tape": "desktop",
 "features": {"claude_code": true, "shell": "auto", "mcp": true, "sleep_idle_minutes": 30},
 "channels": [
   {"name": "desktop", "label": "桌面", "configured": true, "enabled": true, "state": "running"},
   {"name": "telegram", "label": "Telegram", "configured": true, "enabled": true, "state": "starting"}
 ]}
```

- `model` is the main model name only. No base URL, key, or header appears in any message.
- `features.shell` is `"auto"`, `"ask"`, `"allow"`, or `null` when `[shell]` is absent.
- `channels` summarizes each slot at startup. Query `channels` for settings and follow the `channel` events for state changes.
- `features.sleep_idle_minutes` is `0` when automatic sleep is off.
- `tape` is the stable desktop conversation key `desktop`. Topic identity comes from `topic` fields.

When startup fails, the backend emits `{"event": "fatal", "error": "..."}`, writes the same error to stderr, and exits with a nonzero code. The error follows the CLI's wording for config errors, which never quotes credentials.

## Conversation

### `send`

Supply nonblank strings `message_id` and `text`. Choose a fresh ID for each submission. Optional `topic` is `"auto"` (the default), `"new"`, or a numeric topic ID. A numeric ID explicitly selects an existing topic and can wake it. An unknown ID returns `Unknown topic N`. The result is `{}` when the backend accepts the submission. Resending a recorded message ID also returns `{}` without creating a second turn.

Each topic runs one turn at a time and handles its own queue in arrival order. A running turn can read same-topic messages as interjections before its next step. A different topic can start while that turn runs, subject to the conversation's three-turn limit. App commands such as `/dream`, `/mcp …` and OAuth callback addresses use their own turn. They use the latest topic unless an existing topic ID is supplied. The Electron composer handles `/new`, `/stop`, and `/topics` through the corresponding v3 methods.

### `topics`

Optional `include_dormant` defaults to `false`. The result is `{"topics": [...]}` in recency order. Each item has the same fields as the `topic` event.

```json
{"id": 2, "title": "Backup check", "state": "running", "last_at": 1700000000000, "queued": 0, "turn": "m-1"}
```

`state` is `running`, `queued`, `idle`, or `dormant`. `last_at` is the topic's latest activity time. `queued` counts waiting submissions in that topic. `turn` is its running message ID or `null`.

### `retopic`

Supply `message_id` and `topic` (a numeric topic ID or `"new"`). The result is `{"topic": 2, "title": "Backup check"}` for the destination. Moving to the same topic returns its current ID and title. Moving elsewhere cancels the originating turn if it is running and contains the message, then re-enqueues the input with the same ID and emits `routed` with `how: "moved"`. Prior history remains recorded. An unknown routed message or destination returns an error. `"auto"` returns `Invalid params: supply a topic ID or new`.

### Turn events

| Event | Fields | Meaning |
| --- | --- | --- |
| `routed` | `message_id`, `topic`, `title`, `how` | The chosen topic. `how` is `auto`, `explicit`, `fallback`, `moved`, or `command`. |
| `topic` | `id`, `title`, `state`, `last_at`, `queued`, `turn` | The topic state, including asynchronous title changes. |
| `turn_started` | `turn`, `topic` | The queued message started a turn. `turn` is its `message_id`. |
| `interjected` | `turn`, `message_id`, `topic` | The message was read into this topic's running turn. |
| `text` | `turn`, `delta` | Visible text from the model. |
| `reasoning` | `turn`, `delta` | Model reasoning. |
| `tool_started` | `turn`, `call_id`, `name`, `arguments` | A tool call. `arguments` is the compact JSON text, cut to 500 characters with `…`. |
| `tool_finished` | `turn`, `call_id`, `name`, `is_error`, `output` | Its result. `output` is cut to 500 characters with `…`. |
| `turn_finished` | `turn`, `topic`, `text`, `error`, `cancelled` | The turn ended. `text` is the final reply or command reply, or `null`. `error` is a message or `null`. `cancelled` marks a stopped or moved turn. |

Incremental events can interleave across topics. Associate them with the active turn for the supplied `turn` ID. A move reuses the ID, so keep the old and new turn records distinct by `(turn, topic)`.

### `stop`

Supply optional `turn` (a message ID) or `topic` (a numeric topic ID). Omit both to stop all topics in the desktop conversation. Specifying both returns `Invalid params: supply turn or topic`. Matching active and queued turns are cancelled, emit `turn_finished` with `cancelled: true`, and are returned as sorted IDs in `{"stopped": ["m-1", "m-2"]}`. With no matches, the list is empty. Work outside the selection can continue.

### `message` event

Messages that reach the owner outside a turn's final reply.

```json
{"event": "message", "kind": "reply", "turn": "m-1", "text": "Still checking…", "at": 1700000000000, "topic": 2}
```

- `reply`: the `reply` tool during a turn. It has `turn`.
- `task`: a task result delivered to this conversation. `task` contains the task ID or `null` when unavailable.
- `notice`: an MCP notice for this conversation.
- `topic` is a numeric topic ID or `null` when the message has no topic.

### `history`

Supply optional `topic` to read a single topic. Omit it for the mixed history. An unknown ID returns `Unknown topic N`. Optional `before` is a positive global SQLite sequence, exclusive across all topics. `limit` defaults to 50 and accepts 1 to 200. The result is `{"items": [...], "more": bool}` with items in ascending sequence order. `more` says whether older items exist for that scope.

```json
{"id": 12, "at": 1700000000000, "role": "owner", "text": "hello", "topic": 2}
{"id": 15, "at": 1700000001000, "role": "cortana", "text": "Hi.", "topic": 2, "tools": [{"name": "memory", "is_error": false}], "source": "reply"}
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
 "hint": "输入文字答复", "topic": 2, "topic_title": "Backup check", "source": {"task": 4}}
```

- `html` uses only Telegram's HTML subset: `b`, `strong`, `i`, `em`, `u`, `ins`, `s`, `strike`, `del`, `code`, `pre`, `a href`, `blockquote`, `tg-spoiler`, and `span class="tg-spoiler"`. Text is escaped. The app still sanitizes it and opens links in the browser.
- `buttons` can be empty. `hint` explains what a text reply does.
- `topic` and `topic_title` identify the topic, or are `null` when unavailable. `source` is `{"turn":"…"}`, `{"task":4}`, or `null`.
- `prompt_updated` has `prompt_id`, `html`, and `buttons`, for example after a multiple-choice toggle.
- `prompt_closed` has `prompt_id` and `html`. `html` is the final card with the outcome, or `null` when the asker gave up, for example after `stop` or a cancelled task. A closed prompt has no buttons and takes no answers.

### `answer`

Supply `prompt_id` and exactly one of `button` (a button's `data`) or `text`. The result is `{}`. An invalid prompt gives `Unknown or closed prompt` and an invalid button gives `Unknown button for this prompt`. An answer the asker does not accept, such as `submit` before any choice is selected, leaves the prompt open.

### `prompts`

Params: none. Result: `{"prompts": [...]}` with every open prompt in the same shape as the `prompt` event. The app uses it after a reload.

## State

### `activity` event and `state`

The backend emits `activity` with the current conversation and task state. The parameterless `state` method returns the same fields without `event`.

```json
{"event": "activity", "busy": true, "queued": 1, "sleeping": false, "tasks_running": 0,
 "turns": [{"turn": "m-1", "topic": 2}]}
```

- `busy`: a turn is running.
- `queued`: messages waiting for their own turn.
- `sleeping`: this process is consolidating memory, automatically or after `/dream` or `sleep`.
- `tasks_running`: task runs in progress in this process.
- `turns`: running desktop turns as pairs of message ID and numeric topic ID, ordered by topic ID. Empty when no turn is running.

### `status`

Params: none. Result: the `ready` fields without `event`, with current channel summaries.

### `sleep`

Params: none. Result: `{"summary": "..."}` after a manual sleep finishes, with the same text as `/dream`. It waits for active work first, like `/dream`.

## Channels

### `channels`

Params are empty. The result is `{"revision":"sha256:<hex>","channels":[...]}`. The revision hashes the current config file bytes and is `null` if the file cannot be read. When the disk config cannot be read or parsed, `config_error` contains a redacted message and the runtime keeps its applied settings.

The desktop slot is always read-only and has an empty `fields` array. The terminal is omitted. The example shows a running Telegram slot.

```json
{
  "name": "telegram",
  "label": "Telegram",
  "configured": true,
  "enabled": true,
  "state": "running",
  "detail": "Telegram 正在轮询。",
  "since": 1700000000000,
  "holder": {"pid": 42001, "host": "desktop", "started_at": 1700000000000},
  "identity": "@ExampleBot",
  "retry_at": null,
  "pending_reload": false,
  "settings": {"token_set": true, "allowed_users": [100000001], "api_base": null},
  "fields": [
    {"key": "token", "kind": "secret", "label": "Bot token", "required": true},
    {"key": "allowed_users", "kind": "integer_list", "label": "允许的用户"},
    {"key": "api_base", "kind": "url", "label": "Bot API 地址", "advanced": true}
  ],
  "recent": [{"at": 1700000000000, "level": "info", "text": "Telegram 正在轮询。"}]
}
```

| State | Meaning |
| --- | --- |
| `disabled` | The slot is stopped or has no enabled configuration. |
| `starting` | The host is acquiring the slot or identifying the bot. |
| `running` | The host holds the lease and can route messages, tasks, and approvals. |
| `retrying` | A temporary error caused a retry. `retry_at` is the next attempt. |
| `external` | Another local process owns the lease, or an older `cortana telegram` uses the same config file. The desktop rechecks every 2 seconds. |
| `conflict` | The Bot API repeatedly reported another poller. The desktop released the lease and awaits a retry. |
| `failed` | The slot encountered a terminal error, such as a rejected token or an active webhook. It awaits a retry. |
| `stopping` | Routes are closed while the host drains active work and releases the lease. |

`since` is the time the state began. `holder` is `null` or has a `pid`, `host` of `desktop`, `cli`, or `legacy`, and `started_at` when known. `identity` is the `@username` from `getMe`, or `null`. The applied settings stay visible when `pending_reload` is true. Use `channel_restart` to apply a changed disk section. An `api_base` of `null` means the official endpoint.

Each schema item has `key`, `kind` and `label`, and may have `required`, `advanced`, and `help`. Kinds are `secret`, `text`, `url`, `integer_list`, `string_list`, and `bool`. A token field only reports `token_set`. The full allowlist is available on this local protocol. Logs omit the allowlist and channel request parameters. The `recent` list contains up to 50 redacted records in chronological order, each with `at`, `level`, and `text`.

### `channel_update`

Params are `name`, `revision`, and optional `enabled`, `settings`, and `verify`. The result is `{"revision":"sha256:<hex>","channel":{...}}`, with the updated slot in the same shape as `channels`. Updates apply to Telegram. Each setting is replaced when supplied. Omitted keys retain their value. Set `settings.api_base` to `null` to remove the override. An enabled slot requires a nonempty token. Supplying a token can create the section. Disabling saves `enabled = false`. Enabling removes the key.

A changed token is verified with `getMe` at the effective API address before saving, unless `verify` is `false`. The allowlist takes effect immediately on the running client. Changing the token, API base, or enabled state starts or stops the slot as needed. Conflicts and terminal failures can be retried after a configuration change.

| Error code | Meaning |
| --- | --- |
| `revision_conflict` | The file changed. Fetch `channels` again before saving. |
| `token_rejected` | `getMe` returned 401 or 404. The edit was not saved. |
| `verify_unreachable` | The API could not verify the token. The app can offer to save again with `verify: false`. |
| `invalid` | Invalid parameters, a read-only or unknown channel, or a config validation error. |
| `io` | The backend could not read or write the config. |

### `channel_restart`

Params are `name`. The backend rereads the disk config and applies that channel's settings. The result has the same shape as `channel_update`. Use it to apply a pending reload, retry a failed slot, or restart a running slot. A read or validation failure leaves the running slot in place.

### `channel` event

Each state change emits `{"event":"channel",...}`, with the channel fields at the top level. The first frame remains `ready`.

## Tasks

### `tasks`

Params: none. Result: `{"tasks": [...]}` with every task in the shared task file, including tasks from Telegram and the terminal, sorted by next run.

```json
{"id": 4, "origin": "desktop", "prompt": "Check the backup", "start": "at", "every_minutes": null,
 "created": 1700000000000, "next": 1700003600000, "running": false, "cancellable": true,
 "pending_delivery": false, "thread": "desktop~t2", "topic": 2, "topic_title": "Backup check"}
```

- `start` is `now` (background), `at` (a local time), or `delay` (after some minutes).
- `running` says whether this process is running it now.
- `cancellable` is `true` when this backend can deliver to the origin, including Telegram while it runs under the desktop lease.
- `pending_delivery` marks a saved result awaiting delivery. Reconciliation can resend it without rerunning the task.
- `origin` is the source conversation. `thread` is the topic's storage key, or `null` for a legacy task. The nullable `topic` and `topic_title` identify the destination topic when it can be resolved.

### `task_cancel`

Params: `id`. Result: `{"cancelled": bool}`. Cancelling a running task stops it. A task whose origin is unavailable returns an error that says to ask Cortana there.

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

Optional `topic` selects the desktop topic whose mounts are returned. The backend defaults to the latest topic. An unknown topic ID returns `Unknown topic N`. The result is `{"enabled": false}` without MCP. Otherwise the result has this shape.

```json
{"enabled": true, "configured": 1, "enabled_servers": 1,
 "servers": [{"name": "edge", "description": "My running Edge", "transport": "stdio", "state": "idle",
   "logged_in": null, "protocol": null, "tools": 18, "tools_total": 22, "dropped": 0, "prompts": 0,
   "has_resources": false, "always_loaded": 0, "cached_at": 1700000000000, "changed": false,
   "expired": false, "last_error": null, "denied": false, "retry_in_ms": null, "idle_ms": null}],
 "mounted": ["edge__browser_snapshot"], "approvals": ["github__add_issue_comment"], "sites": ["edge/x.com"]}
```

`mounted` is scoped to the requested or latest topic. Server state and saved approvals are shared. `description` is the owner's one-line description or `null`.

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
