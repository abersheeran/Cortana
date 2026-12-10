CREATE TABLE IF NOT EXISTS chats (
    chat_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    mode TEXT NOT NULL,
    watermark INTEGER
);

CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL UNIQUE,
    chat_id TEXT NOT NULL,
    chat_name TEXT NOT NULL,
    chat_mode TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    sender_name TEXT NOT NULL,
    sender_type TEXT NOT NULL,
    msg_type TEXT NOT NULL,
    content TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    create_time TEXT NOT NULL,
    create_ts INTEGER NOT NULL,
    reply_to_id TEXT,
    thread_id TEXT,
    app_link TEXT NOT NULL,
    is_me INTEGER NOT NULL,
    is_bot INTEGER NOT NULL,
    at_me INTEGER NOT NULL,
    inserted_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_chat_time ON messages(chat_id, create_ts, id);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    content, sender_name, chat_name, tokenize = 'unicode61'
);

CREATE TABLE IF NOT EXISTS actions (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES messages(message_id),
    chat_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'replied', 'silent', 'failed', 'done')),
    category TEXT NOT NULL DEFAULT '',
    confidence REAL,
    reason TEXT NOT NULL DEFAULT '',
    reply_text TEXT,
    sent_message_id TEXT,
    retry_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at INTEGER NOT NULL,
    automatic INTEGER NOT NULL DEFAULT 0,
    retryable INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS actions_chat_status ON actions(chat_id, status, updated_at);
CREATE INDEX IF NOT EXISTS actions_sent_message ON actions(sent_message_id);

CREATE TABLE IF NOT EXISTS attachments (
    message_id TEXT NOT NULL REFERENCES messages(message_id),
    kind TEXT NOT NULL,
    resource_key TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    local_path TEXT,
    bytes INTEGER,
    error TEXT,
    PRIMARY KEY (message_id, kind, resource_key)
);

CREATE TABLE IF NOT EXISTS doc_cache (
    url TEXT PRIMARY KEY NOT NULL,
    doc_type TEXT NOT NULL,
    title TEXT NOT NULL,
    text TEXT NOT NULL,
    fetched_at INTEGER NOT NULL,
    fetch_order INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS doc_cache_order ON doc_cache(fetch_order);

CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
