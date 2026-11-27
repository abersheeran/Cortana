# cortana-memory

`Memory::open` creates a handle to your notes directory. Attach `tool`, `search_tool`, `transcript_tools`, and `hook` to an agent. The hook injects the `MEMORY.md` index on every step, up to 200 lines or 25,000 bytes. When `SHORT-TERM.md` has content, its unverified preview follows the index and is limited to 100 lines or 10,000 bytes.

- **Transcripts** are the original records of conversations and tasks and the ground truth for memory. `transcript_search` searches registered transcripts, including earlier topics. Hits are newest first. Omit the query or pass a blank query to see recent activity. `transcript_read` reads the entries around a hit.
- **Short-term memory** is `/memories/SHORT-TERM.md`, where conversations and tasks can write brief, unverified notes with `memory`.
- **Long-term memory** is the notes and wiki checked, pruned, and organized during sleep. `MEMORY.md` is its index. Dreaming edits long-term notes and `MEMORY.md`, and cannot edit `/memories/SHORT-TERM.md`.

`memory` can view both kinds of notes. `memory_search` finds files containing all query terms, including content beyond the injected preview. It ignores case and returns paths and up to three matching lines per file. It defaults to ten results and skips hidden files and directories.

The caller decides when to run `Memory::dream`. A pass reviews new transcripts, successful note writes since the previous pass, and the full short-term notes present at the start. It checks those notes against the transcripts, keeps durable current-state knowledge in concise single-home pages linked with Markdown relative links, and prunes transient details or obsolete history. With no new transcript entries, the pass skips consolidation.

After a successful pass, Cortana checkpoints the transcript coverage and clears the short-term content it reviewed. Later additions are preserved. If the original content was edited during the pass, the current file is kept for review next time. An interruption or failure leaves the short-term notes and checkpoint available for retry, along with completed edits to long-term notes.

Clones serialize filesystem operations and publish edits atomically. Directory-relative handles keep note operations confined to the configured directory.

The memory hierarchy and consolidation approach draw on [Anthropic's Components of agent memory](https://www.anthropic.com/research/components-of-agent-memory).
