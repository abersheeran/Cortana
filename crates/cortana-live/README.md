# cortana-live

Open `Live` with a task file path, fixed UTC offset, idle duration, and an application-provided `Sleeper`. Register its tools and time hook on the agent. Run the scheduler with the built agent and an `Outbox` for the origin conversations this process can deliver to. `Outbox::send` receives the origin, topic thread, and result text.

The model can create, list, and cancel tasks during conversation. A task starts at a local time, after a delay, or immediately in the background. Tasks can repeat at fixed minute intervals. Each new occurrence starts a fresh context on its task tape. `origin(run)` and `thread(run)` identify the source conversation and topic tape, including when a task creates another task. Results are written to the thread and sent to the origin. Legacy tasks without a thread use their origin as the destination. The JSON queue survives process restarts. Call `Live::reconcile` when delivery routes change. It pauses workers whose origins the outbox stopped accepting and wakes the scheduler for newly accepted origins. Interrupted occurrences continue on their existing tapes, including the active occurrence of a recurring task. Overdue work runs once and recurring tasks resume their cadence.

A transport failure keeps the result pending. The scheduler retries it on startup or reconciliation and keeps a single copy on the destination tape. A one-shot task remains in the queue until delivery succeeds or the task is cancelled. `TaskSnapshot.pending_delivery` exposes a saved result that is still waiting.

`Live::running_tasks()` snapshots active task occurrences in this process without reading the task file.

Hold a `Turn` while using a topic tape. Distinct topic tapes can have concurrent turns. Live runs the supplied sleep job once the owner has been idle for the configured time and no turn or task is running. Conversation turns restart the idle timer. Task runs keep Cortana awake without restarting it. New turns and due tasks interrupt automatic sleep. Manual `Live::sleep` waits for active turns and finishes before new ones can begin. An idle duration of zero disables automatic sleep.
