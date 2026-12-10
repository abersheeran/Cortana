use std::{
    fmt,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rusqlite::{
    Connection, OptionalExtension, Params, Row, TransactionBehavior, params, params_from_iter,
};

use crate::{
    Action, ActionStatus, ActionableMessage, Assessment, Attachment, CachedDoc, Chat,
    DreamSnapshot, Message, MessageContext, Search, document_links, now,
    resources::{Resource, private_data_dir, private_mode},
};

const MESSAGE_CURSOR: &str = "dreamed_through_message_id";
const DOC_CURSOR: &str = "dreamed_through_doc_fetch";
const DOC_SEQUENCE: &str = "doc_fetch_sequence";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const RETRYABLE: &str =
    "a.status = 'failed' AND a.automatic = 1 AND a.retryable = 1 AND a.retry_count < 3";

/// Failure to open, read, or write the local Lark archive.
#[derive(Debug)]
pub struct ArchiveError(Box<dyn std::error::Error + Send + Sync>);

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "飞书归档：{}", self.0)
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn archive_error(error: impl std::error::Error + Send + Sync + 'static) -> ArchiveError {
    ArchiveError(Box::new(error))
}

type Result<T, E = ArchiveError> = std::result::Result<T, E>;

/// A cheap-to-clone SQLite archive handle. Database work runs on blocking workers.
#[derive(Clone)]
pub struct LarkArchive {
    connection: Arc<Mutex<Connection>>,
    operations: Arc<tokio::sync::Mutex<()>>,
}

impl LarkArchive {
    /// Open or create `archive.db` inside the supplied Lark data directory.
    pub async fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = data_dir.as_ref().to_owned();
        tokio::task::spawn_blocking(move || {
            private_data_dir(&dir).map_err(archive_error)?;
            let path = dir.join("archive.db");
            for name in [
                "archive.db",
                "archive.db-wal",
                "archive.db-shm",
                "archive.db-journal",
            ] {
                let candidate = dir.join(name);
                match fs::symlink_metadata(&candidate) {
                    Ok(info) if info.is_file() => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            if info.nlink() != 1 {
                                return Err(archive_error(io::Error::other(
                                    "archive files must not be hard links",
                                )));
                            }
                        }
                        match private_mode(&candidate, 0o600) {
                            Ok(()) => {}
                            // WAL sidecars may disappear when a different reader closes.
                            Err(error)
                                if name != "archive.db"
                                    && error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(archive_error(error)),
                        }
                    }
                    Ok(_) => {
                        return Err(archive_error(io::Error::other(
                            "archive files must be regular files",
                        )));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(archive_error(error)),
                }
            }
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&path).map_err(archive_error)?;
            let connection = Connection::open(path).map_err(archive_error)?;
            connection
                .busy_timeout(BUSY_TIMEOUT)
                .map_err(archive_error)?;
            connection
                .execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
                .map_err(archive_error)?;
            connection
                .execute_batch(include_str!("schema.sql"))
                .map_err(archive_error)?;
            Ok(Self {
                connection: Arc::new(Mutex::new(connection)),
                operations: Arc::default(),
            })
        })
        .await
        .map_err(archive_error)?
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        // Keep already submitted writes ahead of a checkpoint when polling is cancelled.
        let operation = self.operations.clone().lock_owned().await;
        let connection = self.connection.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            let mut conn = connection
                .lock()
                .map_err(|_| archive_error(io::Error::other("archive lock poisoned")))?;
            f(&mut conn).map_err(archive_error)
        })
        .await
        .map_err(archive_error)?
    }

    /// Flush committed WAL frames to the archive and truncate the WAL.
    ///
    /// Returns an error if another connection prevents the checkpoint.
    pub async fn checkpoint(&self) -> Result<()> {
        let busy: i64 = self
            .run(|conn| {
                conn.busy_timeout(Duration::from_millis(250))?;
                let busy = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0));
                conn.busy_timeout(BUSY_TIMEOUT)?;
                busy
            })
            .await?;
        if busy != 0 {
            return Err(archive_error(io::Error::other(
                "archive WAL checkpoint is busy",
            )));
        }
        Ok(())
    }

    pub(crate) async fn bind_owner(&self, open_id: &str) -> Result<bool> {
        let open_id = open_id.to_owned();
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR IGNORE INTO kv(key, value) VALUES('owner_open_id', ?)",
                [&open_id],
            )?;
            let matches = tx.query_row(
                "SELECT value = ? FROM kv WHERE key = 'owner_open_id'",
                [&open_id],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(matches)
        })
        .await
    }

    /// Insert new messages, update the chat watermark, and resolve actions after owner replies.
    ///
    /// A watermark is supplied only by regular polling. A pre-send refresh leaves it unchanged.
    pub async fn ingest(
        &self,
        chat: Chat,
        mut messages: Vec<Message>,
        watermark: Option<i64>,
    ) -> Result<Vec<Message>> {
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO chats(chat_id, name, mode, watermark) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(chat_id) DO UPDATE SET name=excluded.name, mode=excluded.mode,
                    watermark=COALESCE(MAX(chats.watermark, excluded.watermark), chats.watermark, excluded.watermark)",
                params![chat.chat_id, chat.name, chat.mode, watermark],
            )?;
            messages.sort_by_key(|message| message.create_ts);
            let mut inserted = Vec::new();
            let inserted_at = now();
            for mut item in messages {
                if item.chat_id != chat.chat_id {
                    continue;
                }
                if item.is_me && !item.is_bot {
                    item.is_bot = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM actions WHERE sent_message_id=? AND chat_id=?)",
                        params![item.message_id, item.chat_id], |row| row.get(0),
                    )?;
                }
                if tx.execute(
                    "INSERT INTO messages(message_id, chat_id, chat_name, chat_mode, sender_id, sender_name,
                     sender_type, msg_type, content, raw_json, create_time, create_ts, reply_to_id, thread_id,
                     app_link, is_me, is_bot, at_me, inserted_at)
                     VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(message_id) DO NOTHING",
                    params![item.message_id, item.chat_id, item.chat_name, item.chat_mode, item.sender_id,
                        item.sender_name, item.sender_type, item.msg_type, item.content, item.raw_json,
                        item.create_time, item.create_ts, item.reply_to_id, item.thread_id, item.app_link,
                        item.is_me, item.is_bot, item.at_me, inserted_at],
                )? == 0 {
                    continue;
                }
                item.id = tx.last_insert_rowid();
                item.inserted_at = inserted_at;
                tx.execute(
                    "INSERT INTO messages_fts(rowid, content, sender_name, chat_name) VALUES (?,?,?,?)",
                    params![item.id, item.content, item.sender_name, item.chat_name],
                )?;
                if item.is_actionable() {
                    tx.execute(
                        "INSERT INTO actions(message_id, chat_id, status, updated_at) VALUES (?,?,'pending',?)",
                        params![item.message_id, item.chat_id, inserted_at],
                    )?;
                }
                inserted.push(item);
            }
            if !inserted.is_empty() {
                // This also resolves an old peer message that was discovered after the owner's reply.
                tx.execute(
                    "UPDATE actions AS a SET status='done', reason='owner_replied', updated_at=?2
                     FROM messages AS target
                     WHERE a.chat_id=?1 AND a.status IN ('pending','silent','failed')
                       AND a.message_id=target.message_id AND EXISTS (
                        SELECT 1 FROM messages AS owner
                        WHERE owner.chat_id=a.chat_id AND owner.is_me=1 AND owner.is_bot=0
                          AND (owner.create_ts,owner.id) > (target.create_ts,target.id)
                     )",
                    params![chat.chat_id, inserted_at],
                )?;
            }
            tx.commit()?;
            Ok(inserted)
        }).await
    }

    pub(crate) async fn watermark(&self, chat_id: &str) -> Result<Option<i64>> {
        let chat_id = chat_id.to_owned();
        self.run(move |conn| {
            conn.query_row(
                "SELECT watermark FROM chats WHERE chat_id=?",
                [chat_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map(Option::flatten)
        })
        .await
    }

    pub(crate) async fn retry_chats(&self) -> Result<Vec<Chat>> {
        self.run(|conn| {
            rows(
                conn,
                &format!(
                    "SELECT chat_id, name, mode FROM chats WHERE EXISTS (
                SELECT 1 FROM actions a WHERE a.chat_id=chats.chat_id AND {RETRYABLE})"
                ),
                [],
                |row| {
                    Ok(Chat {
                        chat_id: row.get(0)?,
                        name: row.get(1)?,
                        mode: row.get(2)?,
                    })
                },
            )
        })
        .await
    }

    /// Whether the chat has work awaiting its first attempt, optionally excluding one message.
    pub(crate) async fn has_pending(
        &self,
        chat_id: &str,
        exclude_message_id: Option<&str>,
    ) -> Result<bool> {
        let chat_id = chat_id.to_owned();
        let exclude = exclude_message_id.map(str::to_owned);
        self.run(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM actions WHERE chat_id=?1 AND status='pending' AND (?2 IS NULL OR message_id<>?2))",
                params![chat_id, exclude],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn latest_actionable(
        &self,
        chat_id: &str,
    ) -> Result<Option<ActionableMessage>> {
        let chat_id = chat_id.to_owned();
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let target = tx.query_row(
                &format!("SELECT m.* FROM messages m JOIN actions a USING(message_id)
                         WHERE m.chat_id=? AND (a.status='pending' OR ({RETRYABLE}))
                         ORDER BY m.create_ts DESC, m.id DESC LIMIT 1"),
                [&chat_id], message,
            ).optional()?;
            let Some(target) = target else { return Ok(None) };
            tx.execute(
                &format!("UPDATE actions AS a SET status='done', reason='grouped', updated_at=?1
                         WHERE chat_id=?2 AND message_id<>?3 AND (a.status='pending' OR ({RETRYABLE}))"),
                params![now(), chat_id, target.message_id],
            )?;
            let mut context = context_side(&tx, &target, true, 12)?;
            context.reverse();
            tx.commit()?;
            Ok(Some(ActionableMessage { message: target, context }))
        }).await
    }

    /// Whether the owner spoke after the target in the same chat, excluding Cortana replies.
    pub async fn owner_spoke_after(&self, chat_id: &str, target_message_id: &str) -> Result<bool> {
        self.spoke_after(chat_id, target_message_id, "m.is_me=1 AND m.is_bot=0")
            .await
    }

    /// Whether a relevant human peer spoke after the target in the same chat.
    ///
    /// In groups, later messages from the same sender or with a new explicit mention count.
    pub async fn peer_spoke_after(&self, chat_id: &str, target_message_id: &str) -> Result<bool> {
        self.spoke_after(
            chat_id,
            target_message_id,
            "m.is_me=0 AND m.is_bot=0 AND m.sender_id<>'' AND m.sender_type IN ('','user')
             AND (target.chat_mode='p2p' OR m.sender_id=target.sender_id OR m.at_me=1)",
        )
        .await
    }

    async fn spoke_after(
        &self,
        chat_id: &str,
        target_message_id: &str,
        filter: &'static str,
    ) -> Result<bool> {
        let chat_id = chat_id.to_owned();
        let target = target_message_id.to_owned();
        self.run(move |conn| conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM messages target JOIN messages m ON m.chat_id=target.chat_id
              WHERE target.chat_id=? AND target.message_id=? AND m.create_ts > 0
                AND (m.create_ts,m.id) > (target.create_ts,target.id) AND {filter})"),
            params![chat_id,target], |row| row.get(0),
        )).await
    }

    /// Search ASCII terms with FTS5 and CJK terms as literal substrings.
    pub async fn search_messages(&self, search: Search, limit: usize) -> Result<Vec<Message>> {
        self.run(move |conn| {
            let terms: Vec<_> = search.query.split_whitespace().collect();
            let use_fts = !terms.is_empty() && !terms.iter().any(|term| term.chars().any(|c| c > '\u{2e7f}'));
            let mut sql = String::from("SELECT m.* FROM messages m");
            let mut clauses = Vec::new();
            let mut args = Vec::<rusqlite::types::Value>::new();
            if use_fts {
                sql.push_str(" JOIN messages_fts ON messages_fts.rowid=m.id");
                clauses.push("messages_fts MATCH ?");
                args.push(terms.iter().map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                    .collect::<Vec<_>>().join(" ").into());
            } else {
                for term in terms {
                    clauses.push("(m.content LIKE ? ESCAPE '!' OR m.sender_name LIKE ? ESCAPE '!' OR m.chat_name LIKE ? ESCAPE '!')");
                    args.extend(std::iter::repeat_n(like(term).into(), 3));
                }
            }
            if let Some(id) = search.chat_id {
                clauses.push("m.chat_id=?");
                args.push(id.into());
            }
            if let Some(name) = search.chat_name {
                clauses.push("m.chat_name LIKE ? ESCAPE '!'");
                args.push(like(&name).into());
            }
            if let Some(sender) = search.sender {
                clauses.push("(m.sender_id LIKE ? ESCAPE '!' OR m.sender_name LIKE ? ESCAPE '!')");
                args.extend(std::iter::repeat_n(like(&sender).into(), 2));
            }
            if !clauses.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&clauses.join(" AND "));
            }
            sql.push_str(" ORDER BY m.create_ts DESC, m.id DESC LIMIT ?");
            args.push(sql_limit(limit).into());
            rows(conn, &sql, params_from_iter(args), message)
        }).await
    }

    /// List unresolved pending, silent, and failed messages with their actions.
    pub async fn list_pending(&self, limit: usize) -> Result<Vec<(Message, Action)>> {
        self.run(move |conn| {
            let messages = rows(
                conn,
                "SELECT m.* FROM actions a JOIN messages m USING(message_id)
                 WHERE a.status IN ('pending','silent','failed')
                 ORDER BY m.create_ts DESC, m.id DESC LIMIT ?",
                [sql_limit(limit)],
                message,
            )?;
            messages
                .into_iter()
                .map(|item| {
                    let action = conn.query_row(
                        "SELECT * FROM actions WHERE message_id=?",
                        [&item.message_id],
                        action,
                    )?;
                    Ok((item, action))
                })
                .collect()
        })
        .await
    }

    /// Read the target, adjacent chat messages, its action, and related resources.
    pub async fn show_context(
        &self,
        message_id: &str,
        before: usize,
        after: usize,
    ) -> Result<Option<MessageContext>> {
        let message_id = message_id.to_owned();
        self.run(move |conn| {
            let tx = conn.transaction()?;
            let Some(target) = tx
                .query_row(
                    "SELECT * FROM messages WHERE message_id=?",
                    [&message_id],
                    message,
                )
                .optional()?
            else {
                return Ok(None);
            };
            let mut before = context_side(&tx, &target, true, before)?;
            before.reverse();
            let after = context_side(&tx, &target, false, after)?;
            let action = tx
                .query_row(
                    "SELECT * FROM actions WHERE message_id=?",
                    [&message_id],
                    action,
                )
                .optional()?;
            let attachments = rows(
                &tx,
                "SELECT message_id, kind, resource_key, name, local_path, bytes FROM attachments
                 WHERE message_id=? AND local_path IS NOT NULL ORDER BY kind, resource_key",
                [&message_id],
                |row| {
                    Ok(Attachment {
                        message_id: row.get(0)?,
                        kind: row.get(1)?,
                        key: row.get(2)?,
                        name: row.get(3)?,
                        path: PathBuf::from(row.get::<_, String>(4)?),
                        bytes: row.get::<_, i64>(5)?.max(0) as u64,
                    })
                },
            )?;
            let documents = document_links(&target.content);
            Ok(Some(MessageContext {
                message: target,
                before,
                after,
                action,
                attachments,
                documents,
            }))
        })
        .await
    }

    /// Read the latest action for a message.
    pub async fn action(&self, message_id: &str) -> Result<Option<Action>> {
        let message_id = message_id.to_owned();
        self.run(move |conn| {
            conn.query_row(
                "SELECT * FROM actions WHERE message_id=?",
                [message_id],
                action,
            )
            .optional()
        })
        .await
    }

    /// Mark a message done without overwriting a successful reply or prior resolution.
    pub async fn mark_done(&self, message_id: &str, reason: &str) -> Result<bool> {
        let (message_id, reason) = (message_id.to_owned(), reason.to_owned());
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO actions(message_id, chat_id, status, reason, updated_at)
               SELECT message_id, chat_id, 'done', ?2, ?3 FROM messages WHERE message_id=?1
             ON CONFLICT(message_id) DO UPDATE SET status='done', reason=?2, updated_at=?3
               WHERE actions.status NOT IN ('replied','done')",
                params![message_id, reason, now()],
            )
            .map(|count| count != 0)
        })
        .await
    }

    /// Save the decision to leave an actionable message for the owner.
    pub async fn mark_silent(&self, message_id: &str, assessment: Assessment) -> Result<()> {
        let message_id = message_id.to_owned();
        self.run(move |conn| {
            conn.execute(
                "UPDATE actions SET status='silent', category=?, confidence=?, reason=?, updated_at=?
                 WHERE message_id=? AND status IN ('pending','failed')",
                params![assessment.category, assessment.confidence, assessment.reason, now(), message_id],
            )?;
            Ok(())
        }).await
    }

    pub(crate) async fn record_failure(
        &self,
        message_id: &str,
        assessment: Assessment,
        text: String,
        error: String,
        automatic: bool,
        retryable: bool,
    ) -> Result<()> {
        let message_id = message_id.to_owned();
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO actions(message_id,chat_id,status,category,confidence,reason,reply_text,
                                     retry_count,last_error,updated_at,automatic,retryable)
                 SELECT message_id,chat_id,'failed',?2,?3,?4,?5,1,?6,?7,?8,?9 FROM messages WHERE message_id=?1
                 ON CONFLICT(message_id) DO UPDATE SET status='failed',category=?2,confidence=?3,
                    reason=?4,reply_text=?5,retry_count=actions.retry_count+1,last_error=?6,
                    updated_at=?7,automatic=?8,retryable=?9 WHERE actions.status NOT IN ('done','replied')",
                params![message_id, assessment.category, assessment.confidence, assessment.reason,
                        text, error, now(), automatic, retryable],
            )?;
            Ok(())
        }).await
    }

    pub(crate) async fn record_reply(
        &self,
        message_id: &str,
        assessment: Assessment,
        text: String,
        sent_id: String,
        automatic: bool,
    ) -> Result<()> {
        let message_id = message_id.to_owned();
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO actions(message_id,chat_id,status,category,confidence,reason,reply_text,
                                     sent_message_id,updated_at,automatic)
                 SELECT message_id,chat_id,'replied',?2,?3,?4,?5,?6,?7,?8 FROM messages WHERE message_id=?1
                 ON CONFLICT(message_id) DO UPDATE SET status='replied',category=?2,confidence=?3,reason=?4,
                    reply_text=?5,sent_message_id=?6,last_error=NULL,updated_at=?7,automatic=?8,retryable=0
                    WHERE actions.status <> 'replied'",
                params![message_id, assessment.category, assessment.confidence, assessment.reason, text, sent_id, now(), automatic],
            )?;
            tx.execute(
                "UPDATE messages SET is_bot=1 WHERE message_id=? AND is_me=1",
                [sent_id],
            )?;
            tx.commit()
        }).await
    }

    /// Count successful automatic replies in the given number of recent seconds.
    pub async fn recent_auto_reply_count(&self, chat_id: &str, window_secs: u64) -> Result<usize> {
        let chat_id = chat_id.to_owned();
        self.run(move |conn| conn.query_row(
            "SELECT COUNT(*) FROM actions WHERE chat_id=? AND status='replied' AND automatic=1 AND updated_at>=?",
            params![chat_id, now().saturating_sub(i64::try_from(window_secs).unwrap_or(i64::MAX))], |row| Ok(row.get::<_, i64>(0)? as usize),
        )).await
    }

    pub(crate) async fn attachment_known(
        &self,
        message_id: &str,
        resource: &Resource<'_>,
    ) -> Result<bool> {
        let (id, kind, key) = (
            message_id.to_owned(),
            resource.kind,
            resource.key.to_owned(),
        );
        self.run(move |conn| conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM attachments WHERE message_id=? AND kind=? AND resource_key=?)",
            params![id, kind, key], |row| row.get(0),
        )).await
    }

    pub(crate) async fn record_attachment(&self, attachment: Attachment) -> Result<()> {
        self.run(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO attachments(message_id,kind,resource_key,name,local_path,bytes) VALUES (?,?,?,?,?,?)",
                params![attachment.message_id, attachment.kind, attachment.key, attachment.name,
                        attachment.path.to_string_lossy(), i64::try_from(attachment.bytes).map_err(|_| rusqlite::Error::InvalidQuery)?],
            )?;
            Ok(())
        }).await
    }

    pub(crate) async fn record_attachment_error(
        &self,
        message_id: &str,
        resource: &Resource<'_>,
        error: String,
    ) -> Result<()> {
        let (id, kind, key, name) = (
            message_id.to_owned(),
            resource.kind,
            resource.key.to_owned(),
            resource.name.to_owned(),
        );
        self.run(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO attachments(message_id,kind,resource_key,name,error) VALUES (?,?,?,?,?)",
                params![id, kind, key, name, error],
            )?;
            Ok(())
        }).await
    }

    /// Read a cached document regardless of age.
    pub async fn cached_doc(&self, url: &str) -> Result<Option<CachedDoc>> {
        let url = url.to_owned();
        self.run(move |conn| {
            conn.query_row("SELECT * FROM doc_cache WHERE url=?", [url], cached_doc)
                .optional()
        })
        .await
    }

    pub(crate) async fn cache_doc(&self, doc: CachedDoc) -> Result<()> {
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let next = cursor(&tx, DOC_SEQUENCE)? + 1;
            advance(&tx, DOC_SEQUENCE, next)?;
            tx.execute(
                "INSERT INTO doc_cache(url,doc_type,title,text,fetched_at,fetch_order) VALUES (?,?,?,?,?,?)
                 ON CONFLICT(url) DO UPDATE SET doc_type=excluded.doc_type,title=excluded.title,
                    text=excluded.text,fetched_at=excluded.fetched_at,fetch_order=excluded.fetch_order",
                params![doc.url, doc.doc_type, doc.title, doc.text, doc.fetched_at, next],
            )?;
            tx.commit()
        }).await
    }

    /// Whether at least one message or document has yet to be consolidated.
    pub async fn has_undreamed(&self) -> Result<bool> {
        self.run(|conn| conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id>COALESCE((SELECT CAST(value AS INTEGER) FROM kv WHERE key=?1),0))
               OR EXISTS(SELECT 1 FROM doc_cache WHERE fetch_order>COALESCE((SELECT CAST(value AS INTEGER) FROM kv WHERE key=?2),0))",
            params![MESSAGE_CURSOR, DOC_CURSOR], |row| row.get(0),
        )).await
    }

    /// Read a bounded, consistent batch of new observations without advancing either cursor.
    pub async fn undreamed_snapshot(&self, max_messages: usize) -> Result<DreamSnapshot> {
        self.run(move |conn| {
            let tx = conn.transaction()?;
            let prior = cursor(&tx, MESSAGE_CURSOR)?;
            let messages = rows(&tx, "SELECT * FROM messages WHERE id>? ORDER BY id LIMIT ?",
                params![prior, sql_limit(max_messages)], message)?;
            let max_id = messages.last().map_or(prior, |item| item.id);
            let actions = rows(&tx,
                "SELECT a.* FROM actions a JOIN messages m USING(message_id) WHERE m.id>? AND m.id<=? ORDER BY m.id",
                params![prior, max_id], action)?;
            let prior_docs = cursor(&tx, DOC_CURSOR)?;
            let docs = rows(&tx, "SELECT * FROM doc_cache WHERE fetch_order>? ORDER BY fetch_order LIMIT 12",
                [prior_docs], |row| Ok((cached_doc(row)?, row.get::<_, i64>(5)?)))?;
            let docs_through = docs.last().map_or(prior_docs, |(_, sequence)| *sequence);
            Ok(DreamSnapshot { max_id, messages, actions, docs: docs.into_iter().map(|(doc, _)| doc).collect(), docs_through })
        }).await
    }

    /// Advance the message consolidation cursor through an included archive ID.
    pub async fn commit_dreamed_through(&self, max_id: i64) -> Result<()> {
        self.run(move |conn| advance(conn, MESSAGE_CURSOR, max_id))
            .await
    }

    /// Commit exactly the message and document ranges captured by a successful snapshot.
    pub fn commit_snapshot(&self, snapshot: DreamSnapshot) -> Result<()> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| archive_error(io::Error::other("archive lock poisoned")))?;
        let mut commit = || -> rusqlite::Result<()> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            advance(&tx, MESSAGE_CURSOR, snapshot.max_id)?;
            advance(&tx, DOC_CURSOR, snapshot.docs_through)?;
            tx.commit()
        };
        commit().map_err(archive_error)
    }
}

fn rows<T>(
    conn: &Connection,
    sql: &str,
    args: impl Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare_cached(sql)?.query_map(args, map)?.collect()
}

fn like(text: &str) -> String {
    format!(
        "%{}%",
        text.replace('!', "!!")
            .replace('%', "!%")
            .replace('_', "!_")
    )
}

fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn cursor(conn: &Connection, key: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM kv WHERE key=?",
            [key],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

fn advance(conn: &Connection, key: &str, through: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value
         WHERE CAST(kv.value AS INTEGER) < ?2",
        params![key, through.max(0)],
    )?;
    Ok(())
}

fn context_side(
    conn: &Connection,
    target: &Message,
    before: bool,
    limit: usize,
) -> rusqlite::Result<Vec<Message>> {
    let (operator, order) = if before { ("<", "DESC") } else { (">", "ASC") };
    rows(
        conn,
        &format!(
            "SELECT * FROM messages WHERE chat_id=? AND (create_ts,id) {operator} (?,?)
         ORDER BY create_ts {order}, id {order} LIMIT ?"
        ),
        params![
            target.chat_id,
            target.create_ts,
            target.id,
            sql_limit(limit)
        ],
        message,
    )
}

fn message(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get("id")?,
        message_id: row.get("message_id")?,
        chat_id: row.get("chat_id")?,
        chat_name: row.get("chat_name")?,
        chat_mode: row.get("chat_mode")?,
        sender_id: row.get("sender_id")?,
        sender_name: row.get("sender_name")?,
        sender_type: row.get("sender_type")?,
        msg_type: row.get("msg_type")?,
        content: row.get("content")?,
        raw_json: row.get("raw_json")?,
        create_time: row.get("create_time")?,
        create_ts: row.get("create_ts")?,
        reply_to_id: row.get("reply_to_id")?,
        thread_id: row.get("thread_id")?,
        app_link: row.get("app_link")?,
        is_me: row.get("is_me")?,
        is_bot: row.get("is_bot")?,
        at_me: row.get("at_me")?,
        inserted_at: row.get("inserted_at")?,
    })
}

fn action(row: &Row<'_>) -> rusqlite::Result<Action> {
    let status = match row.get_ref("status")?.as_str()? {
        "pending" => ActionStatus::Pending,
        "silent" => ActionStatus::Silent,
        "replied" => ActionStatus::Replied,
        "failed" => ActionStatus::Failed,
        "done" => ActionStatus::Done,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Action {
        message_id: row.get("message_id")?,
        chat_id: row.get("chat_id")?,
        status,
        assessment: Assessment {
            category: row.get("category")?,
            confidence: row.get("confidence")?,
            reason: row.get("reason")?,
        },
        reply_text: row.get("reply_text")?,
        sent_message_id: row.get("sent_message_id")?,
        retry_count: row.get::<_, i64>("retry_count")?.max(0) as usize,
        last_error: row.get("last_error")?,
        updated_at: row.get("updated_at")?,
    })
}

fn cached_doc(row: &Row<'_>) -> rusqlite::Result<CachedDoc> {
    Ok(CachedDoc {
        url: row.get("url")?,
        doc_type: row.get("doc_type")?,
        title: row.get("title")?,
        text: row.get("text")?,
        fetched_at: row.get("fetched_at")?,
    })
}
