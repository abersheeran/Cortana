# cortana-channel-telegram

Provide `TelegramConfig` and an async `Handler` to `run`. It long-polls the Bot API and delivers authorized, addressed text as `Incoming`. Return `Some(text)` for a plain-text reply. The transport handles typing, splits long replies, and preserves arrival order within each chat while handling different chats concurrently.

Use `Client::new(&config)` and `Client::send(chat_id, text)` to send plain text without polling. The client uses the same 4096 UTF-16 unit chunking as replies.

`TelegramConfig::new` uses Telegram's public endpoint with a 30-second poll. The allowlist starts empty when you pass an empty set, which denies access. A shutdown future stops polling and may drop queued, unhandled messages. Active handlers and replies have up to ten seconds to finish.

The HTTP client supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

Group delivery depends on the bot's privacy settings. See the [Telegram Bot API](https://core.telegram.org/bots/api) and [Telegram bot FAQ](https://core.telegram.org/bots/faq#what-messages-will-my-bot-get).
