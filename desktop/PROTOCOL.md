# Desktop Protocol v4

`cortana [--config PATH] desktop` serves the Electron app's desktop conversation and hosts its enabled channels in the same process. The app starts it as a child process and talks to it over stdio.

- Every line on stdin and stdout is one JSON object in UTF-8. Lines never contain raw newlines. Nothing else is written to stdout.
- Logs go to stderr. They never contain API keys, tokens, or other credentials.
- The process exits when stdin closes, on SIGTERM, or on Ctrl-C. It removes channel routes, pauses their tasks, stops polling, closes pending approvals, and releases channel leases. Active Telegram message handlers have up to 10 seconds to finish. The backend also shuts down the scheduler and MCP connections within an approximately 12-second exit budget.
- The desktop conversation automatically routes each submission to a topic and runs independent topics in parallel. It shares the config file and data directory with `chat`, `telegram`, and `lark`. The backend holds each enabled channel's lease while it polls.
- Only one `desktop` process can use a data directory at a time. A second one emits `fatal` and exits with a nonzero code.

Times are milliseconds since the Unix epoch. The app shows them in the owner's fixed offset from `ready.timezone`.

## Messages

The app sends requests. Each `id` is a positive integer that the app does not reuse.

```json
{"id": 7, "method": "send", "params": {"message_id": "m-1700000000000-1", "text": "hello"}}
```

The backend answers each request exactly once, possibly out of order. It handles `send` and `stop` in receive order. Read requests and answers to prompts can proceed while these methods run.

```json
{"id": 7, "result": {}}
{"id": 8, "error": "Unknown method: foo"}
{"id": 9, "error": "配置文件已更改，请重新加载后再保存。", "code": "revision_conflict"}
```

The top-level `event` field identifies an event frame. Response frames use the request's `id` with `result` or `error`.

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

After the backend loads the config and builds the app, it emits `ready` once. The desktop client requires version 4.

```json
{"event": "ready", "protocol": 4, "version": "0.1.0",
 "config_path": "/path/to/config.toml",
 "data_dir": "/path/to/data",
 "timezone": "+08:00",
 "model": "gpt-4.1",
 "tape": "desktop",
 "features": {"reply_to": true, "bypass": false, "claude_code": true, "codex": true, "dsh": true,
              "code_agent": {"configured_default": "codex", "default": "codex", "agents": [
                {"id": "claude_code", "label": "Claude Code", "enabled": true, "approval": "auto"},
                {"id": "codex", "label": "Codex", "enabled": true, "approval": "ask"},
                {"id": "dsh", "label": "DeepSeek Harness", "enabled": true, "approval": "ask"}
              ], "layerfs": {"enabled": false, "available": false, "platform_supported": true, "version": null, "reason": "未找到 layerfs 可执行文件，请安装 LayerFS 或在设置中指定正确命令。"}},
              "files": "auto", "shell": "auto", "mcp": true, "sleep_idle_minutes": 30},
 "channels": [
   {"name": "desktop", "label": "桌面", "configured": true, "enabled": true, "state": "running"},
   {"name": "telegram", "label": "Telegram", "configured": true, "enabled": true, "state": "starting"}
 ]}
```

- `model` is the main model name only. No base URL, key, or header appears in any message.
- `features.bypass` reports whether the running backend loaded top-level `bypass = true`. Both `ready` and `status` include it; clients treat an omitted flag as `false`. Changes to `bypass` in `config.toml` take effect after restarting the backend.
- `features.claude_code`, `features.codex` and `features.dsh` report whether the running backend loaded `[claude_code]`, `[codex]` and `[dsh]`, respectively. Both `ready` and `status` use these booleans. Clients treat an omitted flag as `false`.
- `features.code_agent` reports the running configuration. `configured_default` is the literal `[code_agent].default`, `"claude_code"`, `"codex"`, `"dsh"` or `null` when omitted. `default` is the effective ID or `null` when all agents are disabled. `agents` lists every registered agent in canonical order. Each entry contains `id`, `label`, `enabled` and `approval` (`"auto"` or `"ask"` when enabled, otherwise `null`). Optional `layerfs` reports the running `[code_agent.layerfs]` state (`enabled`, `available`, `platform_supported`, `version`, `reason`) without exposing raw command paths or secrets. No commands or arguments are exposed.
- An omitted preference starts with Claude Code. If the preferred agent is disabled, the first enabled agent in registry order is used. Existing sessions keep their owner. An explicitly requested disabled agent or a launch or authentication error is reported to the owner. Changes take effect on backend restart.
- `features.files` reports `"auto"` (default), `"ask"`, or `"allow"` for file tools, or `null` when disabled. Clients also treat an omitted field from an older backend as `null`.
- `features.shell` is `"auto"`, `"ask"`, `"allow"`, or `null` when `[shell]` is absent.
- `channels` summarizes each slot at startup. Query `channels` for settings and follow the `channel` events for state changes.
- `features.sleep_idle_minutes` is `0` when automatic sleep is off.
- Optional `features.peekaboo` identifies the first enabled direct Homebrew MCP launch as `{"server":"mac","command":"/opt/homebrew/bin/peekaboo"}`. Only this path and `/usr/local/bin/peekaboo` with the single argument `mcp`, no environment overrides and no custom working directory qualify. The desktop checks permissions on demand using the running configuration.
- `tape` is the stable desktop conversation key `desktop`.

When startup fails, the backend emits `{"event": "fatal", "error": "..."}`, writes the same error to stderr, and exits with a nonzero code. The error follows the CLI's wording for config errors, which never quotes credentials.

## Conversation

### `send`

Supply a nonblank `message_id` and either nonblank `text` or at least one attachment. Choose a fresh ID for each submission. The optional `text` defaults to an empty caption, and the optional `attachments` list defaults to empty. An attachment is either `{"path": "/absolute/path/to/file"}` for an existing regular file or `{"name": "screenshot.png", "mime_type": "image/png", "data_base64": "..."}` for inline bytes. Only `data_base64` is required in the inline form. A submission may contain up to 10 attachments, with up to 20 MiB of decoded bytes per inline file. The client and server cap a request line at 280,668,856 UTF-8 bytes, including its newline.

The backend routes the submission automatically. The result is `{}` for text alone or `{"attachments": [...]}` for a submission with files. Each attachment has `name`, `kind`, `mime_type`, and `is_image` fields, with `size` in bytes and `path` when available. An optional `note` describes an unavailable attachment or vision copy. A path for an inline file points to its saved local copy. Attachment results carry metadata only. Resending a recorded message ID does not create another turn.

When `features.reply_to` is true, an ordinary send may include `reply_to`, the positive global `history` ID of one visible desktop message. For example, the following request replies to history item 15.

```json
{"id": 8, "method": "send", "params": {"message_id": "m-2", "reply_to": 15, "text": "Please expand on this."}}
```

The backend resolves the original author, text, attachment names and conversation context itself. An unavailable or hidden target fails the request before attachment import. Text-only app commands cannot be sent with a reply target. Older v4 backends omit this feature, so clients must omit the parameter in that case.

A reply can absorb a related message as an interjection before the next step. Each topic runs one turn at a time, with no conversation-wide concurrency limit. Text-only app commands such as `/dream` and `/mcp …` use their own turns. The composer maps a text-only `/stop` to the parameterless `stop` method. An attachment caption is always conversation input.

Version 4 removed the `topics` and `retopic` methods, the `routed` and `topic` events, and topic fields on outgoing frames and incoming request parameters.

### Turn events

| Event | Fields | Meaning |
| --- | --- | --- |
| `turn_started` | `turn` | The queued message started a turn. `turn` is its `message_id`. |
| `message_saved` | `message_id`, `role`, `history_id` | Associates a live owner message or a completed Cortana answer with its global history ID. The key is the pair of `message_id` and `role` (`owner` or `cortana`). For a final answer, `message_id` identifies its desktop turn. |
| `interjected` | `turn`, `message_id` | The message was accepted as an interjection into a running turn. |
| `step_started` | `turn`, `step`, `at`, optional `compacted` | The next model step started. `step` counts from 1 within the turn. `compacted` is present with value `true` when this run just compacted context before this step. |
| `text` | `turn`, `delta`, optional `step` | Text from the model. When the step calls tools, text streamed before the first call becomes a note for that step. |
| `reasoning` | `turn`, `delta`, optional `step` | Model reasoning for the step. |
| `step_reset` | `turn`, optional `step` | Discard previously streamed text and reasoning for the current step before retrying the model call. |
| `step_updated` | `turn`, `step`, optional `llm_duration_ms`, `usage` | Model latency and token counts for a step with tool calls, available before the first tool starts. |
| `tool_started` | `turn`, `call_id`, `name`, `arguments`, optional `step`, `at`, `arguments_truncated` | A tool call. `arguments` is compact JSON text limited to 4,000 Unicode characters. |
| `subagent_progress` | `turn`, `call_id`, `id`, `phase`, `name`, `is_error` | One child of an active delegation started, invoked a tool or finished. Only allowlisted tool names and lifecycle state are emitted. |
| `tool_finished` | `turn`, `call_id`, `name`, `is_error`, `output`, optional `step`, `at`, `duration_ms`, `output_truncated` | Its result. `output` is limited to 8,000 Unicode characters. |
| `step_finished` | `turn`, `step`, `at`, `duration_ms`, `status`, optional `llm_duration_ms`, `usage`, `error` | The step ended with `done`, `error`, or `interrupted`. A failed tool is recorded on its own result. `usage` contains `input_tokens` and `output_tokens` when reported. |
| `turn_finished` | `turn`, `text`, `error`, `cancelled` | The turn ended. `text` is the final reply or command reply, or `null`. `error` is a message or `null`. `cancelled` marks a stopped turn. |

Incremental events can interleave across replies. Associate each event with its `turn` and, when present, its `step`. Older backends can omit step events and the additional stream fields. A step closes after its deltas and tool results and before the next step or `turn_finished`. Pending tools at an interrupted step have no result. The `at` values are Unix milliseconds. Durations are elapsed milliseconds. The truncation flags are present with value `true` when the text ends with an added `…` that fits within the corresponding limit.

### `stop`

Supply an optional `turn` (a message ID) to stop that turn, including if it has yet to start. Omit params or send `{}` to stop all running and queued replies in the desktop conversation. Each cancelled turn emits `turn_finished` with `cancelled: true`. The result is `{"stopped": ["m-1", "m-2"]}` with sorted IDs, or an empty list if nothing matched.

### `message` event

Messages that reach the owner outside a turn's final reply.

```json
{"event": "message", "kind": "reply", "turn": "m-1", "text": "Still checking…", "at": 1700000000000}
```

- `reply`: the `reply` tool during a turn. It has `turn`.
- `task`: a task result delivered to this conversation. `task` contains the task ID or `null` when unavailable, and optional `task_reply_id` binds the message to the exact task reply entry for `task_trace`.
- `notice`: an MCP notice for this conversation.

An optional `history_id` on `reply` and `task` events identifies the saved message. Use it for replies. A recurring task's `task` and `task_reply_id` identify a different record used for execution traces.

### `history`

The result is `{"items": [...], "more": bool}` with items from the entire desktop conversation in ascending global SQLite sequence order. Supply `before` as a positive exclusive sequence to fetch older items. `limit` defaults to 50 and accepts 1 to 200. `more` says whether older items exist.

```json
{"id": 12, "at": 1700000000000, "role": "owner", "text": "hello"}
{"id": 14, "at": 1700000000500, "role": "cortana", "text": "Still checking…", "source": "reply"}
{"id": 15, "at": 1700000001000, "role": "cortana", "text": "Hi.", "tools": [{"name": "memory", "is_error": false}]}
{"id": 19, "at": 1700000005000, "role": "owner", "text": "Please expand on this.", "reply_to": {"id": 15, "role": "cortana", "text": "Hi."}}
```

- `role` is `owner` or `cortana`. Each ordinary reply appears once. Text on a tool step followed by another model response is stored in the step's `note`. A final recorded text with no later model response can still appear when the run ends early.
- An owner message read as an interjection appears without the app's interjection frame.
- An owner's optional `reply_to` holds the original global `id`, `role` and a plain-text preview of up to 200 characters, even if the original is on an earlier page. The message's own `text` remains unchanged. Items without an addressable conversation record, such as clarification ledger entries, set `replyable` to false.
- An owner message with attachments has an `attachments` array in the same shape as the `send` result. Its `text` holds the original caption, which can be empty.
- `tools` lists the tool calls Cortana made before an ordinary reply in the same run, in order. It is omitted when empty and on `reply` / `task` items.
- `source` is `reply` for the `reply` tool, `task` for a delivered task result, and omitted for a normal reply. Task history items may also include `task` (task ID) and `task_reply_id` (reply entry ID on the task tape).

An ordinary reply may include an optional `trace` object. It appears for multiple recorded steps or when a step includes reasoning, tools, context compaction, a note, or an error.

```json
{
  "status": "ok", "started_at": 1700000000000, "finished_at": 1700000001400, "duration_ms": 1400,
  "usage": {"input_tokens": 1240, "output_tokens": 185},
  "steps": [
    {
      "step": 1, "status": "done", "started_at": 1700000000000, "finished_at": 1700000000800,
      "duration_ms": 800, "llm_duration_ms": 380, "reasoning": "Check the archive first.",
      "note": "I’ll look for the backup.",
      "tools": [
        {"call_id": "call-1", "name": "memory_search", "status": "done", "arguments": "{\"query\":\"backup\"}",
         "output": "Backup checked.", "started_at": 1700000000380, "finished_at": 1700000000800, "duration_ms": 420}
      ]
    },
    {"step": 2, "status": "done", "started_at": 1700000000900, "finished_at": 1700000001380,
     "duration_ms": 480, "llm_duration_ms": 480, "compacted": true, "tools": []}
  ]
}
```

- The turn `status` is `ok`, `error`, or `interrupted`. Step and tool statuses are `done`, `error`, or `interrupted`. A missing tool result has `is_error: true` and no `output`. A failed step can include an `error` message.
- History derives timing from the timestamps of the stored owner messages, model responses, tool results, compaction anchors, and run events. Missing timestamps and durations are omitted. Historical token usage is the nonzero total stored on the run event. Live step events can report per-step usage.
- Reasoning is limited to 16,000 Unicode characters. Tool arguments and output use the same limits and flags as the live events. Empty optional strings and false flags are omitted. Replies from the `reply` tool and delivered task results omit `tools` and `trace`.

## Owner prompts

Claude Code and Codex permissions and questions, DeepSeek Harness permission requests, file, shell, MCP, and Lark reply approvals, and the arguments that `/mcp prompt` asks for appear as prompts when the run started in the desktop conversation, including from its background tasks. They use Telegram HTML, rows of buttons, and a free text reply. The owner can answer while a turn is running. Codex and DeepSeek Harness approvals apply only to the current request.

```json
{"event": "prompt", "prompt_id": "p-3", "html": "<b>Shell 命令请求</b>\n来源：后台任务\n…",
 "buttons": [[{"label": "允许", "data": "allow"}, {"label": "拒绝", "data": "deny"}]],
 "hint": "输入文字答复", "source": {"task": 4}}
```

- `html` uses only Telegram's HTML subset: `b`, `strong`, `i`, `em`, `u`, `ins`, `s`, `strike`, `del`, `code`, `pre`, `a href`, `blockquote`, `tg-spoiler`, and `span class="tg-spoiler"`. Text is escaped. The app still sanitizes it and opens links in the browser.
- `buttons` can be empty. `hint` explains what a text reply does.
- `source` is `{"turn":"…"}`, `{"task":4}`, or `null`.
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
 "turns": ["m-1"]}
```

- `busy`: a turn is running.
- `queued`: messages waiting for their own turn.
- `sleeping`: this process is consolidating memory, automatically or after `/dream` or `sleep`.
- `tasks_running`: task runs in progress in this process.
- `turns` holds the sorted message IDs for running desktop turns. An idle conversation returns `[]`.

### `status`

Params: none. Result: the `ready` fields without `event`, with current channel summaries.

### `sleep`

Params: none. Result: `{"summary": "..."}` after a manual sleep finishes, with the same text as `/dream`. It waits for active work first, like `/dream`.

## Local configuration editor

The desktop main process runs the bundled or configured binary as `cortana --config PATH desktop-config` for one request at a time. This is independent of the v4 host so first-run setup is available before the host can load a configuration. Only the main process chooses the path, binary, working directory and environment. The JSON request goes to stdin. The helper never opens a conversation, calls a model, runs configured tools or claims channel leases.

- `{"action":"read"}` returns `{ok:true,snapshot:{revision,settings,default_prompt,issue}}`. A missing file has revision `missing`. The settings contain literal, unexpanded fields. A null value stands for a stored secret, including an entire `args` list that may contain credentials. Omit unchanged fields from edits to preserve their values. Telegram and Lark remain on the live channel protocol below.
- `{"action":"save","revision":"…","edits":[{"path":["model","name"],"value":"example"}]}` applies targeted edits in order. Path segments are literal keys. A null value removes an entry. An empty object can create a tool section. `{"rename_server":"old","to":"new"}` renames an existing server without round-tripping credentials. The result is a fresh redacted snapshot. Changes take effect the next time the host starts.
- Errors are `{ok:false,code,error}`. A `revision_conflict` requires reading the current document again. Writes share the channel editor's file lock, startup validation and private atomic file replacement. Neither the request nor parser excerpts belong in logs.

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

`since` is the time the state began. `holder` is `null` or has a `pid`, `host` of `desktop`, `cli`, or `legacy`, and `started_at` when known. `identity` is the Telegram `@username` from `getMe`, a Lark display name in `{ "username": ... }`, or `null`. The applied settings stay visible when `pending_reload` is true. Use `channel_restart` to apply a changed disk section. An `api_base` of `null` means the official endpoint.

Each schema item has `key`, `kind` and `label`, and may have `required`, `advanced`, `group` and `help`. Kinds are `secret`, `text`, `url`, `integer`, `decimal`, `integer_list`, `string_list` and `bool`. A token field only reports `token_set`. The local protocol includes the full allowlist and all editable Lark fields. Lark groups its advanced fields by polling, automatic replies, and attachments and documents. Its minimum confidence is a finite decimal from 0 to 1 inclusive. Logs omit the allowlist and channel request parameters. The `recent` list contains up to 50 redacted records in chronological order, each with `at`, `level`, and `text`.

### `channel_update`

Params are `name`, `revision`, and optional `enabled`, `settings`, and `verify`. The result is `{"revision":"sha256:<hex>","channel":{...}}`, with the updated slot in the same shape as `channels`. Updates apply to Telegram and Lark. Each setting is replaced when supplied. Omitted keys retain their value. Set `settings.api_base` to `null` to remove the override. An enabled Telegram slot requires a nonempty token. Supplying a token can create its section. Lark can be created with the default settings. Disabling saves `enabled = false`. Enabling removes the key.

A changed token is verified with `getMe` at the effective API address before saving, unless `verify` is `false`. The allowlist takes effect immediately on the running client. Changing the token, API base, or enabled state starts or stops the slot as needed. Conflicts and terminal failures can be retried after a configuration change.

Saving Lark settings or enabling Lark checks the resolved executable with `whoami --as user` unless `verify` is `false`. The Lark status includes the applied automatic reply setting and polling intervals.

| Error code | Meaning |
| --- | --- |
| `revision_conflict` | The file changed. Fetch `channels` again before saving. |
| `token_rejected` | `getMe` returned 401 or 404. The edit was not saved. |
| `verify_unreachable` | Token or local Lark user verification was temporarily unavailable. The app can offer to save again with `verify: false`. |
| `lark_cli_missing` | The Lark executable could not be found. |
| `lark_unauthorized` | The CLI user needs to log in or restore access. |
| `invalid` | Invalid parameters, a read-only or unknown channel, or a config validation error. |
| `io` | The backend could not read or write the config. |

### `channel_restart`

Params are `name`. The backend rereads the disk config and applies that channel's settings. The result has the same shape as `channel_update`. Use it to apply a pending reload, retry a failed slot, or restart a running slot. A read or validation failure leaves the running slot in place.

### `channel` event

Each state change emits `{"event":"channel",...}`, with the channel fields at the top level. The first frame remains `ready`.

## Tasks

### `tasks`

Params: none. Result: `{"seq": 12, "tasks": [...]}` with every task in the shared task file, including tasks from Telegram and the terminal, sorted by next run. `seq` is the monotonic task-progress sequence captured atomically with the response frame under the same ordering lock as `task_*` events; clients buffer `task_*` events until the first `tasks` snapshot resolves and apply only events with `event.seq > snapshot.seq`.

```json
{"id": 4, "origin": "desktop", "prompt": "Check the backup", "start": "at", "every_minutes": null,
 "created": 1700000000000, "next": 1700003600000, "running": false, "cancellable": true,
 "pending_delivery": false, "has_history": true}
```

- `start` is `now` (background), `at` (a local time), or `delay` (after some minutes).
- `running` says whether this process is running it now.
- `cancellable` is `true` when this backend can deliver to the origin, including Telegram while it runs under the desktop lease.
- `pending_delivery` marks a saved result awaiting delivery. Reconciliation can resend it without rerunning the task.
- `has_history` is `true` when the task's tape (`cortana:task:{id}`) already has persisted entries.
- `active_run` is present when `running` is `true` and live progress is tracked in memory. It contains `run_id`, `started_at`, optional `resumed`, optional `delivering` (true once model execution finished and result delivery is in progress), `waiting_approval` (true only when the task is genuinely blocked awaiting synchronous owner approval or a question from Claude Code or Codex), `pending_approvals` (count of open non-blocking deferred approvals for this task), optional `usage`, and `steps`. Task tools expose only `call_id`, `name`, optional allowlist-extracted `summary`, `status`, timings, and optional in-memory redacted `activities`, `session_id`, and `context_tokens` on `claude_code`, `codex` and `dsh` calls. Raw tool `arguments`, `output`, `reasoning`, and `note` are omitted.
- `origin` is the source conversation. Internal topic/thread identifiers are never included.

### Task progress events

Every task progress event carries a monotonic `seq`, `task` (task ID), and optional `run_id`, serialized in wire order under a single tracker lock. They are emitted only to Desktop (never forwarded to Telegram) and never include internal topic/thread fields.

| Event | Key fields | Meaning |
| --- | --- | --- |
| `task_started` | `seq`, `task`, `run_id`, `origin`, `prompt`, `start`, `every_minutes`, `created`, `next`, `cancellable`, `resumed`, `started_at`, `pending_approvals` | A task occurrence began running in this process. |
| `task_step_started` | `seq`, `task`, `run_id`, `step`, `at`, optional `compacted` | A model step started within the task run. |
| `task_step_updated` | `seq`, `task`, `run_id`, `step`, optional `llm_duration_ms`, `usage` | Model response latency and token usage for the current step (omits raw reasoning and free-text notes). |
| `task_step_finished` | `seq`, `task`, `run_id`, `step`, `at`, `duration_ms`, `status`, optional `llm_duration_ms`, `usage`, `error` | The step ended (`done`, `error`, or `interrupted`), with sanitized short `error` if failed. |
| `task_tool_started` | `seq`, `task`, `run_id`, `step`, `call_id`, `name`, optional `summary`, `at` | A tool call started inside the task step (`summary` uses structural allowlist fields only; raw `arguments` are omitted). |
| `task_tool_finished` | `seq`, `task`, `run_id`, `step`, `call_id`, `name`, `is_error`, `at`, optional `duration_ms`, optional `activities` | The tool call finished (raw `output` is omitted; `activities` is included when ending the parent tool closed still-open sub-activities). |
| `task_tool_activity` | `seq`, `task`, `run_id`, `step`, `call_id`, `waiting_approval`, optional `activities`, optional `session_id`, optional `context_tokens` | A running `claude_code`, `codex` or `dsh` call can report up to 40 redacted sub-steps, kept in memory only. Updates to just `session_id` or `context_tokens` omit `activities`. Item statuses include `running`, `done`, `error`, `waiting_approval`, `denied`, and `interrupted`. |
| `task_phase` | `seq`, `task`, `run_id`, `phase`, `at` | Run-level phase transition such as `"delivering"` after model steps complete. |
| `task_approval` | `seq`, `task`, `run_id`, `waiting_approval`, `pending_approvals` | The task's blocking approval wait flag or non-blocking deferred approval count changed. |
| `task_finished` | `seq`, `task`, `run_id`, `outcome`, `at`, optional `error` | The task run ended (`completed`, `failed`, `cancelled`, or `interrupted`) after clearing its active flight. |

### `task_trace`

Params: `id`, optional `reply_id`, optional `only_if_single` (default `false`). Result: `{"trace": ...}` or `{"trace": null}`.

Reconstructs persisted execution steps from `cortana:task:{id}` using `Anchor("task")` occurrence boundaries, stitching resumed multi-`run_id` occurrences under the same anchor sequentially (`resumed: true`). Returned steps and tools follow the same minimal-disclosure contract as live task progress (allowlist tool `summary`, sanitized short `error`, no raw `arguments`, `output`, `reasoning`, or `note`). When `reply_id` is supplied, returns the occurrence containing that `task_reply` event. When `reply_id` is omitted and `only_if_single` is `true` (used for legacy task messages without `task_reply_id`), returns `{"status": "ok", "ambiguous": true, "runs": N, "steps": []}` if multiple occurrences exist rather than guessing.

### `task_cancel`

Params: `id`. Result: `{"cancelled": bool}`. Cancelling a running task stops it. A task whose origin is unavailable returns an error that says to ask Cortana there.

## Code Agent

### `code_sessions`

This method accepts no parameters. It lists all registered agents and merges sessions from enabled agents by descending `last_used` in Unix milliseconds. The session key is the pair `(agent, id)`. `enabled` is true when any agent is enabled. `default_agent` matches `features.code_agent.default`. Each session extends the compatibility response below with `agent` and `agent_label`.

```json
{"enabled": true, "default_agent": "codex",
 "agents": [{"id": "claude_code", "label": "Claude Code", "enabled": false},
            {"id": "codex", "label": "Codex", "enabled": true},
            {"id": "dsh", "label": "DeepSeek Harness", "enabled": true}],
 "sessions": [{"agent": "codex", "agent_label": "Codex", "id": "thread-1",
               "title": "Review changes", "cwd": "/work/app", "last_used": 1700000000000,
               "turns": 2, "context_tokens": null, "last_request": "Review", "last_reply": "Done",
               "running": false}]}
```

The desktop uses the owning agent for resume commands and directory lookup. DeepSeek Harness uses a continuation prompt with the ACP session ID. LayerFS resolves source directories to managed workspaces for all three agents. Legacy v4 hosts can still resolve Claude Code sessions through `claude_sessions`.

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

This method accepts no parameters. The result is `{"enabled": false}` without MCP. Otherwise the result has this shape.

```json
{"enabled": true, "configured": 1, "enabled_servers": 1,
 "servers": [{"name": "edge", "description": "My running Edge", "transport": "stdio", "state": "idle",
   "logged_in": null, "protocol": null, "tools": 18, "tools_total": 22, "dropped": 0, "prompts": 0,
   "has_resources": false, "always_loaded": 0, "cached_at": 1700000000000, "changed": false,
   "expired": false, "last_error": null, "denied": false, "retry_in_ms": null, "idle_ms": null}],
 "mounted": ["edge__browser_snapshot"], "approvals": ["github__add_issue_comment"], "sites": ["edge/x.com"]}
```

`mounted` combines the tools loaded in recent desktop contexts and any contexts with a running or queued reply. Names are unique and sorted. Server state and saved approvals are shared. `description` is the owner's one-line description or `null`.

### `mcp_revoke`

Params: `key` (a key from `approvals` or `sites`, or a resource key) or `all: true`. Result: `{"removed": [...]}`.

### `mcp_prompts`

Params: optional `server`. Result: `{"prompts": [{"server", "name", "title", "description", "arguments": [{"name", "description", "required"}]}]}`. Discovery may connect to servers. The app runs a prompt by sending `/mcp prompt <server> <name> key="value" …` with `send`, quoting values as the cortana README describes.

## Transcripts

These methods read the shared `transcripts.db`. A logical conversation such as `desktop`, `cli`, or `telegram:<chat-id>` combines the base tape and its numeric shards. Each task and memory consolidation tape is its own source. Internal ledgers and legacy move frames are hidden. Pass a logical source name to `transcript_search` or `transcript_read`. Internal ledger and shard names are rejected as filters.

### `tapes`

This method accepts no parameters. It returns logical sources in descending order of `last_at`. For each source, `entries` sums the underlying counts, `first_at` is the earliest timestamp, and `last_at` is the latest timestamp.

```json
{"tapes": [{"name": "desktop", "entries": 42, "first_at": 1700000000000, "last_at": 1700003600000}]}
```

### `transcript_search`

Supply `query`, an optional `tape` to select one logical source, and optional `limit` (default 50, 1 to 200). Omitting `tape` searches all visible sources. Hits are ordered by descending timestamp and sequence. A record matches when its text contains every whitespace-separated term, ignoring case. `text` is an excerpt of at most 300 characters near the first match. Each hit returns a logical `tape` and a global sequence `id`. Pass them to `transcript_read` as `tape` and `from` to jump to the match.

```json
{"hits": [{"tape": "desktop", "id": 137, "at": 1700000000000, "role": "assistant", "name": null,
  "text": "The backup is complete."}]}
```

### `transcript_read`

Supply `tape` and optional `from`, `before`, and `limit` (default 50, 1 to 200). Both cursors accept positive global sequence numbers. The result uses those sequence numbers as entry IDs, in ascending order.

```json
{"entries": [{"id": 137, "at": 1700000000000, "kind": "message", "role": "assistant", "name": null,
  "text": "…", "is_error": false}],
 "more_before": true, "more_after": false}
```

- `before` returns up to `limit` entries with smaller IDs, picking the newest first before putting them in ascending order. It takes precedence over `from`.
- With `from`, read forward from that ID inclusive. With neither cursor, return the latest page.
- `more_before` and `more_after` indicate earlier and later visible records in the requested source. An empty page reports whether records exist on either side of the cursor.
- `kind` is `message`, `anchor`, or `event`. `role` is `user`, `assistant`, or `tool` for the corresponding messages, otherwise `null`.
- `name` is a tool, event, or anchor name. Legacy context boundaries are named `context`, and consolidation anchors are named `compact`. `text` is message text or compact JSON up to 4,000 characters, ending in `…` if cut.
