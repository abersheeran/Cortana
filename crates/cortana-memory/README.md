# cortana-memory

`Memory::open` creates a handle to your notes directory. Attach `tool`, `search_tool`, `transcript_tools`, and `hook` to an agent. The hook injects the `MEMORY.md` index on every step, up to 200 lines or 25,000 bytes.

- `memory` views and edits long-term notes under `/memories`. `memory_search` finds files containing all query terms, ignoring case, and returns paths and up to three matching lines per file. It defaults to ten results and skips hidden files and directories.
- `transcript_search` searches short-term memory across registered conversations and task runs, including topics outside the current context. Hits are newest first. Omit the query or pass a blank query to see recent activity. Use `transcript_read` to read the entries around a hit.

Clones serialize filesystem operations and publish edits atomically. Directory-relative handles keep note operations confined to the configured directory. The caller decides when to run `Memory::dream` between conversations. It consolidates notes and checkpoints transcript coverage after a successful run. A retry can build on note edits made before an interrupted or failed run.

The memory hierarchy and consolidation approach draw on [Anthropic's Components of agent memory](https://www.anthropic.com/research/components-of-agent-memory).
