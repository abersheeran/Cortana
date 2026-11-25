# cortana-channel-telegram

Create a `Client` with `Client::new(&config)` and pass a clone and an async `Handler` to `run`. It long-polls the Bot API and passes authorized, addressed text to `Handler::handle` as `Incoming` with a cloneable `Chat` handle. Return `Some(text)` with Markdown to reply. The transport handles typing, splits long replies, and preserves arrival order within each chat while handling different chats concurrently.

While handling a message, use `Chat::id()` to get the chat ID and `Chat::next_if` to take the first queued text message if it matches your predicate. A declined message or a non-text item stays at the front and blocks access to later items. Use `Chat::send(text)` to send an extra Markdown message to the chat without attaching it to a specific message.

Use `Client::send(chat_id, text)` to send Markdown to a chat. It renders and splits text the same way as replies.

Replies and sent messages are rendered as Telegram HTML. Bold, italic, strikethrough, inline code, code blocks with their language, links, and block quotes keep their formatting. Headings and table headers become bold, lists use bullets and numbers, and tables become one line per row with cells separated by `|`. Raw HTML stays literal text. Links other than `http`, `https`, `tg`, and `mailto` show their address in parentheses. Each message holds at most 4096 UTF-16 units of visible text and ends after its last newline when it has one. A split closes formatting that is still open and reopens it in the next message, so a code block keeps its language. If Telegram cannot parse a message, it is sent again as plain text.

Use `Client::ask(chat_id, &prompt)` to send a single HTML message with inline buttons. Call `escape_html` for literal text in the message. The returned `Asking` receives authorized button presses and direct text replies immediately, even while the chat handler is busy. Use `edit` to update an open prompt and `close` to set its final text and remove the buttons. Dropping `Asking` also removes the buttons on a best-effort basis. The polling and sending clients must share the same pending prompts through cloning.

`TelegramConfig::new` uses Telegram's public endpoint with a 30-second poll. The allowlist starts empty when you pass an empty set, which denies access. A shutdown future stops polling and may drop queued, unhandled messages. Active handlers and replies have up to ten seconds to finish.

The HTTP client supports HTTP and SOCKS5 proxies through the standard `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` environment variables and their lowercase forms. Loopback endpoints (`localhost`, `127.0.0.0/8`, and `::1`) always connect directly.

Group delivery depends on the bot's privacy settings. See the [Telegram Bot API](https://core.telegram.org/bots/api) and [Telegram bot FAQ](https://core.telegram.org/bots/faq#what-messages-will-my-bot-get).
