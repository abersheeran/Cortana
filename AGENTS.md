# Cortana contributor guide

Read [docs/PRD.md](docs/PRD.md) before planning or changing behavior. Update it when the product definition changes.

- `crates/cortana-core` owns the model, tool, hook, and tape loop. Keep networking and configuration out of the kernel.
- `crates/cortana-provider-openai` and `crates/cortana-provider-typesafe` provide model adapters, and `crates/cortana-memory` provides memory tools, hooks, and dreaming through the kernel's public API.
- `crates/cortana-topic` decides whether each message continues the current topic or starts a new one, and compacts long topics, through a hook on the kernel's public API.
- `crates/cortana-live` runs timed, delayed, and background tasks and decides when Cortana sleeps. It depends only on core; the app supplies delivery and the sleep job.
- `crates/cortana-claude-code` drives local Claude Code sessions through tools and asks the owner, through an approver the app supplies, to approve tool use and answer questions. It depends only on core.
- `crates/cortana-channel-telegram` is an agent-agnostic Bot API transport with no dependency on core.
- `crates/cortana` reads environment and configuration, sets up logging, and assembles the application. Extensions take explicit settings from their callers.
- Rebuild model context from the tape each step. Record tool failures as results. Callers serialize runs on the same tape.
- Use Rust 2024 with Rust 1.89 or newer. Prefer small types and direct control flow. Document every public item and keep tests offline.

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps
cargo run -p cortana-core --example scripted
cargo run -p cortana -- --help
```
