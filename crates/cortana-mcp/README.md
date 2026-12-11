# cortana-mcp

Connects a `cortana-core` agent to the owner's MCP servers. See the [MCP product definition](../../docs/PRD.md#mcp-模块) for discovery, approval, and conversation behavior.

## Embedding

The host supplies resolved `McpConfig` and an `Owner`. Build enabled servers in config order with `ServerConfig::new(name, transport)`, using `Transport::Stdio` or `Transport::Http` with `HttpAuth::None` or `HttpAuth::OAuth`. Use `ToolFilter` and `ServerPolicy` for visibility and approval. Set `catalog_path`, `approvals_path`, `credentials_path`, and `resources_dir` to the host's data paths.

`Mcp::open` loads the catalog and approvals without connecting. It returns a cloneable handle and can fail on duplicate server names, invalid HTTP settings, or filesystem errors.

```rust
use std::sync::Arc;

use cortana_core::{Agent, BoxError, Model};
use cortana_mcp::{Mcp, McpConfig, Owner};

async fn build_agent(
    model: Arc<dyn Model>,
    config: McpConfig,
    owner: Arc<dyn Owner>,
) -> Result<(Agent, Mcp), BoxError> {
    let mcp = Mcp::open(config, owner)?;
    mcp.preload().await;
    let mut builder = Agent::builder(model)
        .hook(mcp.hook())
        .tool_source(mcp.tool_source());
    for tool in mcp.tools() {
        builder = builder.tool(tool);
    }
    Ok((builder.build(), mcp))
}
```

- Call `Mcp::preload` before the first `Mcp::tools` or `Mcp::status`. It discovers uncached servers with `always_load`. The set of always-loaded tools is fixed on first access.
- `Mcp::tools` returns `mcp_search`, `mcp_call`, and `mcp_read`, followed by the always-loaded tools. Register them as static tools.
- Register `Mcp::hook` alongside `Mcp::tool_source`. The hook appends the catalog and releases the source's tool list when a run ends. The source reads the tape and catalog cache without connecting or returning errors. See the [kernel contract](../cortana-core/README.md) for step order and name collisions.
- After stopping agent runs, call `Mcp::shutdown` to close open connections and stop idle reaping.

## Owner callbacks and commands

`Owner::approve` receives the `RunContext` and an `ApprovalRequest` with a server and `Target`. Ask the originating conversation and return `Allow`, `AllowAlways`, `AllowSite`, or `Deny(Option<String>)`. A resource target includes its URI, matched template, and any size estimate. `Owner::notify` sends a message to the same origin. It is called in the background and delivery failures are logged.

| API | Host use |
| --- | --- |
| `ServerConfig::sites` | Enable browser defaults, site approvals, and serialized page tracking. Other calls can run during owner approval. A page change can invalidate an approved call. When `browser_tabs` is visible, Cortana reuses eligible tabs and cleans up tabs opened by a run. Playwright extension servers with a browser executable path open a separate window. Empty extension sessions disconnect. Defaults to `false`. |
| `Mcp::has_site_servers()` | Reports whether any configured server sets `sites = true`. |
| `site_matches(site, approved)` | Matches normalized sites by host and port, including subdomains at the same port. IP addresses match exactly. |
| `Owner::is_site_allowed` | Checks an in-memory site grant for the originating topic or task. The default returns false. |
| `ApprovalRequest::sites`, `ApprovalRequest::can_remember` | Use site-based options for site-enabled tool calls. When `can_remember` is false, show single-call allow and deny choices. |
| `Target::site`, `Target::page` | The normalized site and, for calls scoped to the current page, the URL reported by the server. |
| `Basis::TopicSite`, `Basis::BrowserTab` | A topic or task site grant (`site_topic`) or routine tab housekeeping (`browser_tab`). |
| `Basis::BrowserSafe` | A built-in browser observation or viewport tool (`browser_safe`). |
| `Approval::AllowSite` | Run the call and save a site approval for this server. If the target supplies no site, run the call once. |
| `Mcp::status()` | Read a local snapshot. `Status::sites` lists sorted site approval keys and `Status::render` formats Chinese plain text. |
| `Mcp::mounted(tape)` | Fill `Status::mounted` with the current topic's tools for the asking conversation. |
| `Mcp::revoke(key)` | Pass a tool ID (`server__tool`), resource key (`server@uri`), or site key (`server/site`) in `Some(key)`, or `None` to remove all approvals. Returns removed keys in sorted order. A tool or resource key gets a display suffix when a configured `allow` still matches. |
| `Mcp::prompts(server)` | Get `PromptInfo` for one server or all with `None`. Each entry includes its `PromptArg` values. Discovery may connect. |
| `Mcp::render_prompt(server, name, arguments)` | Pass the original prompt name and a `BTreeMap<String, String>`. The host validates and collects arguments, then submits the rendered text as one owner message. Interactive input requests are returned as errors for the command to display. |
| `Mcp::authorize(server)` | Start an OAuth login and obtain an `Authorization`. |

Site-enabled servers hide `browser_run_code_unsafe` and `browser_close`. Explicit `exclude` can hide more tools, `ask` can require confirmation for any visible tool, and `allow` overrides the default per-call prompt for `browser_file_upload` and `browser_drop`. The built-in policy allows routine tab management and `browser_snapshot`, `browser_take_screenshot`, `browser_find`, `browser_wait_for`, `browser_console_messages`, `browser_resize`, and `browser_emulate_media` before checking site grants. Saved tool-level approvals apply only with `sites = false`. Resource approvals work with either setting.

Show `Authorization::url` and use `expires_at` to bound the wait. Call `callback` if `listens` is true, or pass the owner's pasted address to `complete`. Use `is_callback` to route callback text before it reaches the model. `LoginError::can_retry` tells the host whether to continue the same login.

## Tool contracts

- `mcp_search` takes optional `query`, `server`, `kind`, `detail`, and `limit`. The default `kind` is `tool`, with `resource` also accepted. Tool detail is `names`, `summary` (default), or `full`. The default limit is 8, clamped to 1–20, and full detail returns at most 5 tools. An exact tool ID query requests full detail.
- `mcp_call` requires `name` and takes an optional `arguments` object. Omitting `arguments` or passing `null` selects `{}`. `mcp_read` requires separate `server` and `uri` strings.
- Native tools accept the MCP argument object directly. Their specs use the cached object-form `inputSchema` or `{"type":"object"}` as the fallback, with descriptions folded to one line and capped at 1,024 characters.

`ServerName` accepts 1–32 ASCII letters, digits, `_`, or `-` and rejects `__` and a trailing `_`. `tool_id` generates `server__tool`, replacing other characters in the original tool name with `_`. IDs that would exceed 64 characters keep the first 57, an underscore, and six hex digits of the original name's FNV-1a hash. Use the ID returned by discovery. Unchanged names take precedence and colliding names can gain a hash suffix.

`split_id` splits at the first `__`. Tool approval keys use the full tool ID. `resource_key` builds `server@uriTemplate` or `server@uri`. Tool names and globs match case-sensitively. Tool filter and approval globs use original MCP names, and resource approval globs use `resource:<uri>`.

## Protocol

Both transports try `server/discover` with MCP versions `2026-07-28` and `2025-11-25` in preference order. Recognized legacy servers or a 10-second discovery timeout fall back to `initialize` with `2025-11-25`, within the server's startup deadline. Cortana advertises no roots, sampling, elicitation, or task capabilities. List-change notifications arrive through a supported `subscriptions/listen` filter on the stateless protocol or through session notifications on the legacy protocol. Streamable HTTP limits each JSON response or SSE event to 16 MiB.
