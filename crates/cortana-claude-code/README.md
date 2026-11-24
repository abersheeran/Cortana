# cortana-claude-code

Open `ClaudeCode` with the executable, its extra arguments, a registry path, and an application-provided `Approver`. Register the returned tools on the agent. Each `claude_code` call launches one local Claude Code turn using the owner's Claude Code login and settings.

Start a session with an absolute working directory, a short title, and a self-contained prompt. Continue related work with the session ID, and supply a title again to update its purpose. List recent sessions with `claude_code_sessions`. The JSON registry records recent prompts and replies, how many turns Cortana has sent, the last context size, and session metadata. Claude Code keeps the full history in its own storage.

The approver receives permission requests and questions with the kernel run context and Claude Code session. Always-allow decisions apply the proposed rules and directories. Answers use the original option labels joined by commas for multiple choices, or the owner's text. Dropping a turn ends its Claude Code process and makes the session available again.
