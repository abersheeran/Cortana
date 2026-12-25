# Cortana contributor guide

Read [docs/PRD.md](docs/PRD.md) before planning or changing behavior. Update it when the product definition changes.

- `crates/cortana-core` owns the model, tool, hook, and tape loop. Keep networking and configuration out of the kernel.
- `crates/cortana-provider-openai` and `crates/cortana-provider-typesafe` provide model adapters, and `crates/cortana-memory` provides memory tools, hooks, and dreaming through the kernel's public API.
- `crates/cortana-topic` manages persistent topic routing, titles, and context compaction through the kernel's public API.
- `crates/cortana-live` runs timed, delayed, and background tasks, keeps their origin and topic, and decides when Cortana sleeps. It depends only on core. The app supplies delivery and the sleep job.
- `crates/cortana-claude-code` drives local Claude Code sessions through tools and asks the owner, through an approver the app supplies, to approve tool use and answer questions. It depends only on core.
- `crates/cortana-codex` drives local Codex app-server sessions in a read-only, offline base sandbox with single-use approvals and questions routed through the app. It depends only on core and Windows process cleanup.
- `crates/cortana-subagent` runs bounded same-turn concurrent subagent fan-out/join on isolated in-memory tapes with cancellation cleanup. It depends only on core; the app supplies the restricted runner, scoped file/browser/desktop target leases, and blocking owner approvals.
- `crates/cortana-files` reads local text, directories and images, and writes and edits UTF-8 files. The app supplies execution settings and an authorizer. The crate verifies paths before execution, keeps image copies private, and attaches recent ones through a hook. It depends only on core.
- `crates/cortana-shell` runs local shell commands through a tool. The app supplies execution settings and an authorizer. The crate starts `/bin/zsh -f -c` with the supplied environment and cleans up the command's process group. It depends only on core.
- `crates/cortana-mcp` puts the owner's MCP servers behind the on-demand meta-tools `mcp_search`, `mcp_call`, and `mcp_read`, a catalog hook, and a tool source for per-topic mounts, logs in to OAuth servers for `cortana mcp-login` and `/mcp login`, and renders server prompts for the owner's `/mcp prompt`. It stores tool-result images privately and attaches recent ones through the catalog hook. It reads no config or environment variables and depends only on core. The app supplies resolved settings and an `Owner` for approvals and notices.
- `crates/cortana-skills` stages and reviews owner installations and provides a catalog hook and a tool source for digest-verified reads. It takes explicit paths and a reviewer model from the app and depends only on core.
- `crates/cortana-channel-telegram` is an agent-agnostic Bot API transport with no dependency on core. It reports polling health, accepts a live allowlist, and exposes quotes, reactions, typing, and prompts to its host.
- `crates/cortana-channel-lark` is an agent-agnostic user-mode Lark (`lark-cli --as user`) transport and local SQLite archive with no dependency on core. It runs adaptive high-frequency polling, downloads attachments, caches read-only Lark docs, enforces pre-send checks, and exposes archive search and sleep-consolidation cursors to its host.
- `crates/cortana-store-sqlite` stores tapes in SQLite through core's `TapeStore`, imports legacy JSONL tapes, and reads entries across topic tapes in global sequence order. It depends only on core.
- `crates/cortana` reads configuration, assembles the application, and supervises channels. It runs topics concurrently per conversation and delivers tasks and approvals to their origin and topic. Desktop and standalone Telegram/Lark commands share per-channel leases. Extensions take explicit settings from their callers.
- `crates/cortana/src/policy` owns the shared authorization rules for file operations, Shell, and Telegram file delivery. The app also owns owner prompts, topic grants, and the Shell judge.
- `desktop/` is the Electron app. It uses Desktop Protocol v4 over stdio for one conversation timeline, concurrent turn updates, and hosted channel management.
- Rebuild model context from the tape each step. Record tool failures as results. Callers serialize runs on the same tape.
- Use Rust 2024 with Rust 1.100 or newer. Prefer small types and direct control flow. Document every public item and keep tests offline.

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps
cargo run -p cortana-core --example scripted
cargo run -p cortana -- --help
```
