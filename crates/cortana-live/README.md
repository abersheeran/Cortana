# cortana-live

Open `Live` with a task file path, fixed UTC offset, idle duration, and an application-provided `Sleeper`. Register its tools and time hook on the agent. Run the scheduler with the built agent and an `Outbox` for the origin tapes this process can deliver to.

The model can create, list, and cancel tasks during conversation. A task starts at a local time, after a delay, or immediately in the background. Tasks can repeat at fixed minute intervals. Each new occurrence starts a fresh context on its task tape and sends its final reply to the original conversation. The JSON queue survives process restarts. Interrupted occurrences continue on their existing tapes, and finished replies awaiting delivery are sent on startup. Overdue tasks run once and recurring tasks resume their cadence.

Hold a `Turn` while using a conversation tape. Live runs the supplied sleep job once the owner has been idle for the configured time and no turn or task is running. Only conversation turns restart the idle timer; task runs keep Cortana awake without restarting it. New turns and due tasks interrupt automatic sleep. Manual `Live::sleep` waits for active turns and finishes before new ones can begin. An idle duration of zero disables automatic sleep.
