# Cortana

Cortana is a personal agent for one owner. Talk to it from a terminal, through Telegram, or in the desktop app. It follows topic changes, summarizes long topics automatically, and recalls earlier conversations and work. It can schedule tasks in conversation and consolidate its Markdown notes when idle.

| Crate | Role |
| --- | --- |
| [cortana-core](crates/cortana-core/README.md) | Model and tool loop with lifecycle hooks |
| [cortana-provider-openai](crates/cortana-provider-openai/README.md) | Streaming model adapter for OpenAI-compatible Chat Completions |
| [cortana-provider-typesafe](crates/cortana-provider-typesafe/README.md) | Choice model adapter for TypeSafe System One (Jev) |
| [cortana-channel-telegram](crates/cortana-channel-telegram/README.md) | Telegram Bot API transport |
| [cortana-memory](crates/cortana-memory/README.md) | Markdown notes, transcript search, and dreaming |
| [cortana-topic](crates/cortana-topic/README.md) | Automatic topic selection and summaries |
| [cortana-live](crates/cortana-live/README.md) | Local time, scheduled and background tasks, and idle sleep |
| [cortana-claude-code](crates/cortana-claude-code/README.md) | Resumable local Claude Code sessions and owner approvals |
| [cortana-shell](crates/cortana-shell/README.md) | Local shell commands with model-assisted or owner approval, bounded output, and process group cleanup |
| [cortana-mcp](crates/cortana-mcp/README.md) | Tools, resources, and prompts from owner-configured MCP servers, with owner approvals |
| [cortana-skills](crates/cortana-skills/README.md) | Owner-installed Agent Skills with review and digest-verified file reads |
| [cortana](crates/cortana/README.md) | Terminal, Telegram, and desktop backend |

## Quick start

Use Rust 1.100 or newer. Create `~/.cortana/config.toml` with a model supported by your endpoint and its bearer key if required.

```toml
[model]
name = "gpt-4.1"
api_key = "sk-..."
```

The default endpoint is `https://api.openai.com/v1`. Set `base_url` under `[model]` for a compatible endpoint.

By default, the main model also judges topic changes. To use TypeSafe Jev as the judge, add this section with your TypeSafe key.

```toml
[topic]
provider = "typesafe"
model = "jev-latest"
base_url = "https://api.typesafe.ai/v1"
api_key = "..."
context_tokens = 64000
```

Cortana supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

```sh
cargo run -p cortana -- chat
cargo run -p cortana -- dream
```

For Telegram, add a `[telegram]` section to the same file with your bot token and allowed user IDs. With an empty list, the bot replies to unauthorized private messages with the sender's ID so you can configure access.

```toml
[telegram]
token = "123456:ABC-def_ghi"
allowed_users = [123456789]
```

```sh
cargo run -p cortana -- telegram
```

The [Electron desktop app](desktop/README.md) starts `cortana desktop` and can run alongside the Telegram bot.

To connect personal services over MCP, follow the [MCP configuration](crates/cortana/README.md#mcp-configuration). Use `/mcp` in any channel to see their status. The [MCP commands](crates/cortana/README.md#mcp-commands) cover login, saved approvals, and server prompts.

Use `/dream` in any channel to consolidate memory on demand. Data lives in `~/.cortana` by default. See the [app configuration](crates/cortana/README.md) and [product definition](docs/PRD.md).
