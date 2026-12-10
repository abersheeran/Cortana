use std::{path::Path, time::Duration};

use cortana_core::BoxError;
use rusqlite::{
    Connection, TransactionBehavior, config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
};

pub(super) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = r#"
CREATE TABLE entries (
  seq     INTEGER PRIMARY KEY,  -- 全库追加顺序；稳定的 rowid（VACUUM 不变），留给以后可能加的 FTS
  tape    TEXT    NOT NULL,     -- 如 telegram:123456789、cortana:task:48、cortana:dream
  id      INTEGER NOT NULL,     -- tape 内序号，即 TapeEntry.id，从 1 开始
  at      INTEGER NOT NULL,     -- Unix 毫秒
  kind    TEXT    NOT NULL CHECK (kind IN ('message', 'anchor', 'event')),
  meta    TEXT    CHECK (meta IS NULL OR json_valid(meta)),  -- 目前只有 {"run_id": ...}
  payload TEXT    NOT NULL CHECK (json_valid(payload)),      -- 和 JSONL 里的 payload 相同的 JSON
  UNIQUE (tape, id)
) STRICT;
CREATE INDEX entries_at ON entries (at);

CREATE VIEW transcript AS
SELECT seq, tape, id, at,
  datetime(at / 1000, 'unixepoch', 'localtime') AS local_time,  -- 运行 sqlite3 那台机器的时区
  kind,
  CASE kind WHEN 'message' THEN json_extract(payload, '$.role') END AS role,
  CASE
    WHEN kind IN ('anchor', 'event') THEN json_extract(payload, '$.name')
    WHEN json_extract(payload, '$.role') = 'tool' THEN json_extract(payload, '$.data.name')
  END AS name,  -- 事件或 anchor 名（run、task_reply、topic、mcp_call…），或工具名
  json_extract(meta, '$.run_id') AS run_id,
  CASE
    WHEN kind = 'anchor' THEN json_extract(payload, '$.state')
    WHEN kind = 'event' THEN json_extract(payload, '$.data')
    WHEN json_extract(payload, '$.role') IN ('user', 'system') THEN json_extract(payload, '$.data')
    ELSE json_extract(payload, '$.data.content')
  END AS text,
  CASE WHEN json_extract(payload, '$.role') = 'assistant'
    THEN json_extract(payload, '$.data.tool_calls') END AS tool_calls,
  CASE WHEN json_extract(payload, '$.role') = 'tool'
    THEN json_extract(payload, '$.data.is_error') END AS is_error
FROM entries;

PRAGMA user_version = 1;
"#;

pub(super) fn open(path: &Path) -> Result<Connection, BoxError> {
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    // Closing a rejected WAL database must not checkpoint its contents.
    connection.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if needs_schema(&connection)? {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another opener can initialize the schema before this transaction starts.
        if needs_schema(&transaction)? {
            let has_schema: bool =
                transaction.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get(0)
                })?;
            if has_schema {
                return Err("non-empty SQLite tape database has schema version 0".into());
            }
            transaction.execute_batch(SCHEMA)?;
        }
        transaction.commit()?;
    }

    let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(format!("could not enable SQLite WAL mode (journal mode is {mode})").into());
    }
    connection.execute_batch("PRAGMA synchronous = NORMAL")?;
    connection.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok(connection)
}

fn needs_schema(connection: &Connection) -> Result<bool, BoxError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match version {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(format!("unsupported SQLite tape schema version {version}").into()),
    }
}
