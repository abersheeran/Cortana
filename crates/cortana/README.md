# cortana

Run `cargo run -p cortana -- --help` for command usage. `chat` reads one turn per line and streams replies to stdout. `telegram` starts the bot. `dream` runs one memory consolidation pass and prints its coverage and summary.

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
```

Omit the judge settings to reuse the main model. `model` accepts the alias `judge_model`. If you omit `provider`, a model named `jev` or starting with `jev-` selects TypeSafe, regardless of case.

An OpenAI judge defaults to the main model name and API root. It inherits the main bearer key only when its API root is omitted or matches the main API root. An empty `api_key` is treated as unset.

Cortana supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

Set `RUST_LOG` to change the log filter from its default of `info`.

In `chat` and `telegram`, you can send Cortana more messages while it works. It reads them before its next step and can send an update before the final reply. Messages that arrive during the final step are handled after that reply. `/dream` and `/start` wait in the queue along with the messages behind them.

In `chat` and `telegram`, ask Cortana in conversation to schedule work for a local time, after a delay, or right away in the background. Tasks persist in `tasks.json` and send their replies back to the conversation that created them. After a restart, interrupted tasks pick up where they stopped, and finished replies awaiting delivery are sent. Tasks can repeat at fixed minute intervals. Each process runs the tasks it can deliver.

With `[claude_code]` enabled, Cortana can delegate local work in an absolute directory to the installed Claude Code CLI. It uses your Claude Code login, settings, and allow rules. Cortana always drives Claude Code from a background task, so it keeps answering messages while the work runs and reports back when it is done. You can set `command` to a path to the executable. Relative paths with a directory component resolve from Cortana's working directory.

Cortana can resume recent sessions after a restart. The data directory holds the session list in `claude-code-sessions.json`. Claude Code keeps the conversation history in its own storage. You can also resume a listed session ID directly in Claude Code from its working directory.

Permissions and questions arrive in the originating chat, including when Cortana runs the work in the background. In Telegram, use the prompt's buttons or reply directly to it with text. A text reply to a permission prompt denies it and tells Claude Code what to do instead. In the terminal, the next line answers the displayed prompt. For multiple choices, enter their numbers separated by commas.

Live consolidates memory once you have been idle for the configured time and no task is running. Only conversations restart the idle timer. New messages and due tasks interrupt automatic sleep. `/dream` waits for active work and consolidates memory on demand while new work waits. Run the one-shot `dream` command between app sessions that share a data directory. Ctrl-C stops the running command.
