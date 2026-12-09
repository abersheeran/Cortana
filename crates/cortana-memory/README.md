# cortana-memory

`Memory::open` creates a handle to your notes directory. Attach `tool`, `search_tool`, `transcript_tools`, and `hook` to an agent. The hook injects the `MEMORY.md` index on every step, up to 200 lines or 25,000 bytes. When `SHORT-TERM.md` has content, its unverified preview follows the index and is limited to 100 lines or 10,000 bytes.

- **Transcripts** are the original records of conversations, tasks, and dreaming. `transcript_search` searches registered conversation and task tapes by default, including earlier topics. Hits are newest first. Omit the query to see recent activity. Pass `tape="cortana:dream"` to search dreaming records.
- **Short-term memory** is `/memories/SHORT-TERM.md`, where conversations and tasks can write brief, entity-labeled unverified notes with `memory`.
- **Long-term memory** is the domain-organized notes and wiki checked, pruned, and consolidated during sleep (for example owner preferences, people and relationships, projects with key evolution/decisions, and reusable tool/workflow skills). `MEMORY.md` is its domain-sectioned index. Dreaming edits long-term notes and `MEMORY.md`, and cannot edit `/memories/SHORT-TERM.md`.

`memory` can view both kinds of notes and follow relative links from `MEMORY.md`. `memory_search` finds files containing all query terms, including content beyond the injected preview (best used with 1–3 distinct keywords). It ignores case and returns paths and up to three matching lines per file. It defaults to ten results and skips hidden files and directories.

`transcript_read` reads from an entry ID and defaults to 40 entries with 2,000 Unicode scalar characters per entry. Use `limit=1` to read up to 20,000 characters of one entry. Follow the returned `char_offset` to continue within that entry. A positive offset defaults to single-entry mode. Set `char_limit` to override the page size, up to 50,000 characters per entry and per call.

The caller decides when to run `Memory::dream`. A pass reviews new transcripts, successful note writes since the previous pass, and the full short-term notes present at the start. It checks those notes against the transcripts, keeps durable knowledge in concise single-home domain pages linked with Markdown relative links (maintaining current state for ordinary facts while preserving concise evolution and decision trade-offs for projects), and prunes transient details or raw work logs. With no new transcript entries, the pass skips consolidation.

`Memory::dream_with_hooks` adds hooks to the dreaming agent. `Memory::dream_with_context` also accepts a tape context. Cortana supplies `CompactContext` so longer passes can replay a structured checkpoint and recent verbatim steps. Both transcript tools can read or search the `cortana:dream` tape when `tape="cortana:dream"` is explicitly specified; default searches without `tape` cover only registered conversations and tasks. Consolidation gathers new entries and note writes only from registered conversations and tasks.

After a successful pass, Cortana checkpoints the transcript coverage and clears the short-term content it reviewed. Later additions are preserved. If the original content was edited during the pass, the current file is kept for review next time. An interruption or failure leaves the short-term notes and checkpoint available for retry, along with completed edits to long-term notes.

Clones serialize filesystem operations and publish edits atomically. Directory-relative handles keep note operations confined to the configured directory.

The memory hierarchy and consolidation approach draw on [Anthropic's Components of agent memory](https://www.anthropic.com/research/components-of-agent-memory).
