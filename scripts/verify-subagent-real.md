# Sub Agent acceptance on macOS

Run in the worktree with Rust 1.100+, Node, the macOS SDK, Microsoft Edge and the existing browser MCP dependencies. The fixture uses a scripted model and the application's test binary so it can call the production agent, authorization hooks, MCP transport and file tools without a model account. It does not read Cortana configuration.

```sh
cd /private/tmp/cortana-subagent-wt
export CARGO_TARGET_DIR=/private/tmp/cortana-subagent-target
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_NET_OFFLINE=true
(cd tools/browser-mcp && npm ci --offline --ignore-scripts --no-audit --no-fund && npm run build)
node scripts/verify-subagent-real.mjs --compile-only
node scripts/verify-subagent-real.mjs --edge
node scripts/verify-subagent-real.mjs --mac
node scripts/verify-peekaboo-probe.mjs --compile-only
node scripts/verify-peekaboo-probe.mjs
```

With no flag the main script attempts both lanes of each experiment independently. A failed assertion or unavailable prerequisite exits nonzero. Each experiment creates a private stage under the worktree and removes it on exit. The fixtures use a temporary home. No script enables permissions or changes macOS security settings.

## Interpreting the JSON lines

- Edge uses a loopback HTTP server and a fresh headless instance. A test-only Node preload observes actual Playwright context closure before the parent's final tab list. Rust checks both children for tab leakage and requires a rejection when they target the parent's tab. The report includes input markers, storage checks, overlap and lane switches.
- Native verification needs a usable WindowServer and an already trusted Accessibility client. Keep the physical pointing device idle. Two independent accessory processes place their synthetic windows at the back. Only their PIDs and window IDs are eligible for the in-memory test grants. The observer samples the frontmost PID, cursor position and pasteboard change counter every 25 ms. It never reads pasteboard contents. Both fixture processes have a shutdown deadline. Rust verifies contention during delegation and reacquisition by the parent.
- The comparison runs the supplied Peekaboo 4.9.10 experiment with one MCP process and with two isolated processes, then runs the native test. Compare the per-call intervals with actual synthetic event overlap. A single server may serialize desktop operations. Two processes can contend on the per-user desktop mutation watermark lock. A missing lock diagnostic alone does not establish parallelism. Peekaboo is invoked only after the synthetic targets are ready, using local MCP processes with remote control disabled.
