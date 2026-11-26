# cortana-topic

Create `Topics::new(store, config)` with the agent's tape store and a `TopicsConfig` containing the routing judge, its `JudgeKind`, the title model, the summarizer, and a positive context budget. These model calls use no tools.

Call `route` or `route_with_activity` before running the agent. The latter also passes current prompts for running topics. `RouteHint` supports automatic routing, a new topic, an explicit topic ID, and context from an unrecognized quote. The judge sees up to five candidates. The default deadline is eight seconds, with uncertain fallback to the most recent topic. Topics go dormant after 24 hours. An explicit ID can wake a topic.

Each conversation's ledger records title and activity changes and recent associations for owner messages, Telegram replies, and tasks. The first topic uses the original conversation tape. Later topics use `{conv}~t{n}`. The host schedules turns, can generate titles with `generate_title`, and can add a summary of other active topics with `other_topics_prompt`.

Pass `TopicState` in the run state under `TOPIC_STATE_KEY` to make the topic available through `run_topic`. With exclusive access to the topic tape, call `compact_with_input` before a turn to account for the incoming text. Register `Compactor` to summarize context within longer runs. Full transcripts remain available through `transcript_search`. A failed or empty summary leaves the existing context in use. `Topic::hook` remains available for callers using the original single-tape routing hook with core's `LastAnchor` context.
