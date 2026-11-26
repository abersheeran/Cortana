# cortana-topic

Register `Topic::hook()` on an agent using core's default `LastAnchor` context. Supply the judge and summarizer as `Arc<dyn Model>` plus a positive `context_tokens` budget. Both model calls are tool-free.

Before Cortana records an incoming message, the hook looks at the current topic. For a nonempty topic, the judge sees up to six recent user and assistant texts, a short preview of any prior summary, the elapsed time, and the incoming text. A new topic starts with a short note pointing to the original transcripts. A continuing topic is summarized when its text and tool payloads, including the incoming message, exceed the budget at roughly one token per three UTF-8 bytes.

The original transcripts stay available through `transcript_search`. A failed judge call defaults to continuing the topic. A failed or empty summary leaves the existing context in place. Fresh histories and task runs that start with an empty boundary skip the judge.

Register `Compactor` on the same `LastAnchor` context to summarize context within longer conversation, task, and dreaming runs when tape size or reported input token usage exceeds the budget.
